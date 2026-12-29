//! Persistent off-thread loader and renderer worker for the 1-Click Delivery Reader.
//!
//! Keeps a single warm `SQLITE_OPEN_READ_ONLY` connection on a dedicated
//! background thread with modest page-cache and mmap limits, zero worker-owned
//! temp-file writes, prioritized `Interactive` vs `Prefetch` scheduling with
//! latest-generation cancellation, one-pass SHA-256 verification, and full
//! off-thread `RendererRegistry::standard().render_with_fallback(...)` preparation.

use crate::desktop::neural::data;
use crate::desktop::renderers::{
    decode_text_bytes, plugins, probe_bytes, FileProbe, RenderInput, RenderOutcome, RenderProfile,
    RendererRegistry,
};
use ai_personas::neural::store;
use eframe::egui;
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Maximum retained object size loaded inline by the Delivery Reader (32 MiB).
pub(super) const MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum byte length decoded into `raw_text` for the Raw monospace toggle (4 MiB).
const MAX_RAW_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum queued background prefetch requests before oldest entries are dropped.
const MAX_PREFETCH_QUEUE: usize = 8;
/// Delay after finishing DB work before releasing idle SQLite page-cache memory.
const SHRINK_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Periodic interval for `PRAGMA shrink_memory;` during sustained worker activity.
const SHRINK_PERIODIC_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadPriority {
    Interactive,
    Prefetch,
}

pub(super) struct LoadRequest {
    pub root: PathBuf,
    pub delivery_ref: String,
    pub artifact_ref: String,
    pub name: String,
    pub path: String,
    pub media: String,
    pub blob: Option<String>,
    pub known_size: Option<u64>,
    pub priority: LoadPriority,
    pub generation: u64,
    pub ctx: egui::Context,
}

pub(super) struct PreparedAttachment {
    #[allow(dead_code)]
    pub delivery_ref: String,
    pub artifact_ref: String,
    pub name: String,
    #[allow(dead_code)]
    pub path: String,
    #[allow(dead_code)]
    pub media: String,
    pub priority: LoadPriority,
    pub byte_len: u64,
    pub sha256: Option<String>,
    pub verified: bool,
    pub probe: Option<FileProbe>,
    pub raw_text: Option<Arc<str>>,
    pub raw_text_lines: Vec<(usize, usize)>,
    pub outcome: Option<RenderOutcome>,
    pub error: Option<String>,
    pub oversize: bool,
}

/// Precompute `(start_byte, end_byte)` ranges for each line in `text` (stripping
/// trailing `\r` on CRLF lines) so the UI thread can virtualize large raw text
/// payloads via `ScrollArea::show_rows` in O(visible_rows) per frame.
pub(super) fn index_raw_text_lines(text: &str) -> Vec<(usize, usize)> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'\n' {
            end += 1;
        }
        let next_start = if end < bytes.len() { end + 1 } else { end };
        let content_end = if end > start && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        ranges.push((start, content_end));
        start = next_start;
    }
    ranges
}

impl PreparedAttachment {
    pub(super) fn worker_error(
        delivery_ref: &str,
        artifact_ref: &str,
        name: &str,
        path: &str,
        media: &str,
        byte_len: u64,
        error: impl Into<String>,
    ) -> Self {
        Self {
            delivery_ref: delivery_ref.to_owned(),
            artifact_ref: artifact_ref.to_owned(),
            name: name.to_owned(),
            path: path.to_owned(),
            media: media.to_owned(),
            priority: LoadPriority::Interactive,
            byte_len,
            sha256: None,
            verified: false,
            probe: None,
            raw_text: None,
            raw_text_lines: Vec::new(),
            outcome: None,
            error: Some(error.into()),
            oversize: false,
        }
    }
}

enum WorkerMsg {
    Load(Box<LoadRequest>),
    Shutdown,
}

struct WorkerState {
    db: Option<Connection>,
    db_root: Option<PathBuf>,
    needs_shrink: bool,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            db: None,
            db_root: None,
            needs_shrink: false,
        }
    }

    fn reset(&mut self) {
        self.db = None;
        self.needs_shrink = false;
    }

    fn mark_dirty(&mut self) {
        if self.db.is_some() {
            self.needs_shrink = true;
        }
    }

    fn needs_shrink(&self) -> bool {
        self.needs_shrink && self.db.is_some()
    }

    fn shrink_memory(&mut self) {
        if let Some(db) = self.db.as_ref() {
            let _ = db.execute_batch("PRAGMA shrink_memory;");
        }
        self.needs_shrink = false;
    }

    fn ensure_db(&mut self, root: &Path) -> Result<&Connection, String> {
        if self.db_root.as_deref() != Some(root) {
            self.db = None;
            self.needs_shrink = false;
            self.db_root = Some(root.to_path_buf());
        }
        if self.db.is_some() {
            return self
                .db
                .as_ref()
                .ok_or_else(|| "Workspace database connection unavailable.".to_owned());
        }
        if root.as_os_str().is_empty() {
            return Err("Workspace path is not configured.".to_owned());
        }
        let db = data::open(root)
            .map_err(|e| format!("Could not open workspace database: {e}"))?;
        // `data::open` begins a deferred read transaction for consistent snapshot reads;
        // roll it back immediately so this long-lived worker stays in autocommit mode,
        // observes newly committed deliveries, and never pins WAL checkpoints.
        let _ = db.execute_batch("ROLLBACK;");
        let _ = db.execute_batch("PRAGMA cache_size = -2048; PRAGMA mmap_size = 0;");
        let conn: &Connection = self.db.insert(db);
        Ok(conn)
    }
}

pub(super) struct DeliveryReaderWorker {
    root: PathBuf,
    tx: Option<mpsc::Sender<WorkerMsg>>,
    rx: Option<mpsc::Receiver<PreparedAttachment>>,
    interactive_gen: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    thread: Option<JoinHandle<()>>,
}

impl DeliveryReaderWorker {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            tx: None,
            rx: None,
            interactive_gen: Arc::new(AtomicU64::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
            active_cancel: Arc::new(Mutex::new(None)),
            thread: None,
        }
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    #[allow(dead_code)]
    pub(super) fn set_root(&mut self, root: PathBuf) {
        if self.root != root {
            self.shutdown();
            self.root = root;
        }
    }

    fn ensure_started(&mut self) {
        if self.tx.is_some()
            && self.rx.is_some()
            && !self.thread.as_ref().is_some_and(JoinHandle::is_finished)
        {
            return;
        }
        self.tx = None;
        self.rx = None;
        self.thread = None;
        self.shutdown = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::new(Mutex::new(None));
        let (req_tx, req_rx) = mpsc::channel::<WorkerMsg>();
        let (res_tx, res_rx) = mpsc::channel::<PreparedAttachment>();
        let interactive_gen = Arc::clone(&self.interactive_gen);
        let shutdown = Arc::clone(&self.shutdown);
        let active_cancel = Arc::clone(&self.active_cancel);

        let handle = std::thread::Builder::new()
            .name("delivery-reader-worker".into())
            .spawn(move || {
                worker_loop(req_rx, res_tx, interactive_gen, shutdown, active_cancel);
            })
            .ok();

        if handle.is_some() {
            self.tx = Some(req_tx);
            self.rx = Some(res_rx);
            self.thread = handle;
        }
    }

    fn cancel_active(&self) {
        if let Ok(guard) = self.active_cancel.lock() {
            if let Some(flag) = guard.as_ref() {
                flag.store(true, Ordering::Release);
            }
        }
    }

    /// Supersede any queued interactive request and signal cancellation to any
    /// currently executing off-thread load/render without shutting down the warm worker.
    pub(super) fn cancel_pending(&self) {
        self.interactive_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_active();
    }

    pub(super) fn has_receiver(&self) -> bool {
        self.rx.is_some()
    }

    fn send_with_recovery(&mut self, req: LoadRequest) -> bool {
        let mut boxed = Box::new(req);
        if let Some(tx) = &self.tx {
            match tx.send(WorkerMsg::Load(boxed)) {
                Ok(()) => return true,
                Err(mpsc::SendError(WorkerMsg::Load(returned))) => {
                    boxed = returned;
                }
                Err(mpsc::SendError(WorkerMsg::Shutdown)) => return false,
            }
            // Worker thread died unexpectedly; clear handles and attempt one clean restart
            // when a live thread handle had been spawned.
            let had_thread = self.thread.take().is_some();
            self.tx = None;
            self.rx = None;
            if had_thread {
                self.ensure_started();
                if let Some(tx) = &self.tx {
                    if tx.send(WorkerMsg::Load(boxed)).is_ok() {
                        return true;
                    }
                    self.tx = None;
                    self.rx = None;
                    self.thread = None;
                }
            }
        }
        false
    }

    pub(super) fn request_interactive(&mut self, mut req: LoadRequest) -> bool {
        if req.root.as_os_str().is_empty() {
            return false;
        }
        self.ensure_started();
        let gen = self
            .interactive_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        req.priority = LoadPriority::Interactive;
        req.generation = gen;
        // Cancel any currently running prefetch or stale interactive render right away.
        self.cancel_active();
        self.send_with_recovery(req)
    }

    pub(super) fn request_prefetch(&mut self, mut req: LoadRequest) -> bool {
        if req.root.as_os_str().is_empty() {
            return false;
        }
        self.ensure_started();
        req.priority = LoadPriority::Prefetch;
        req.generation = self.interactive_gen.load(Ordering::Acquire);
        self.send_with_recovery(req)
    }

    /// Drain any completed attachments from the worker channel.
    /// Returns `true` if the worker channel disconnected unexpectedly so the caller
    /// can transition in-flight loads cleanly into a recoverable error state.
    pub(super) fn drain_into(&mut self, mut f: impl FnMut(PreparedAttachment)) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(item) => f(item),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.tx = None;
            self.rx = None;
            self.thread = None;
        }
        disconnected
    }

    #[cfg(test)]
    pub(super) fn inject_disconnected_for_test(&mut self) {
        self.shutdown();
        let (dead_tx, req_rx) = mpsc::channel::<WorkerMsg>();
        drop(req_rx);
        let (res_tx, dead_rx) = mpsc::channel::<PreparedAttachment>();
        drop(res_tx);
        self.tx = Some(dead_tx);
        self.rx = Some(dead_rx);
        self.thread = None;
    }

    #[cfg(test)]
    pub(super) fn inject_channel_for_test(&mut self) -> mpsc::Sender<PreparedAttachment> {
        self.shutdown();
        let (res_tx, res_rx) = mpsc::channel::<PreparedAttachment>();
        self.rx = Some(res_rx);
        self.thread = None;
        res_tx
    }

    #[cfg(test)]
    pub(super) fn arm_active_cancel_for_test(&self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&flag));
        }
        flag
    }

    #[cfg(test)]
    pub(super) fn interactive_gen_for_test(&self) -> u64 {
        self.interactive_gen.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn inject_finished_thread_for_test(&mut self) {
        self.shutdown();
        let (dead_tx, req_rx) = mpsc::channel::<WorkerMsg>();
        drop(req_rx);
        let (res_tx, dead_rx) = mpsc::channel::<PreparedAttachment>();
        drop(res_tx);
        let handle = std::thread::spawn(|| {});
        while !handle.is_finished() {
            std::thread::yield_now();
        }
        self.tx = Some(dead_tx);
        self.rx = Some(dead_rx);
        self.thread = Some(handle);
    }

    pub(super) fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel_active();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerMsg::Shutdown);
        }
        self.rx = None;
        // Detach without blocking the UI thread indefinitely.
        let _ = self.thread.take();
    }
}

impl Drop for DeliveryReaderWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(
    req_rx: mpsc::Receiver<WorkerMsg>,
    res_tx: mpsc::Sender<PreparedAttachment>,
    interactive_gen: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
) {
    let mut state = WorkerState::new();
    let mut pending_interactive: Option<LoadRequest> = None;
    let mut pending_prefetch: VecDeque<LoadRequest> = VecDeque::with_capacity(MAX_PREFETCH_QUEUE);
    let mut last_shrink = Instant::now();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        if pending_interactive.is_none() && pending_prefetch.is_empty() {
            if state.needs_shrink() && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
                state.shrink_memory();
                last_shrink = Instant::now();
            }
            if state.needs_shrink() {
                match req_rx.recv_timeout(SHRINK_IDLE_TIMEOUT) {
                    Ok(WorkerMsg::Load(req)) => {
                        enqueue_request(*req, &mut pending_interactive, &mut pending_prefetch);
                    }
                    Ok(WorkerMsg::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !shutdown.load(Ordering::Acquire) {
                            state.shrink_memory();
                            last_shrink = Instant::now();
                        }
                        continue;
                    }
                }
            } else {
                match req_rx.recv() {
                    Ok(WorkerMsg::Load(req)) => {
                        enqueue_request(*req, &mut pending_interactive, &mut pending_prefetch);
                    }
                    Ok(WorkerMsg::Shutdown) | Err(_) => break,
                }
            }
        }

        // Coalesce all queued messages so rapid clicks never backlog.
        let mut should_exit = false;
        while let Ok(msg) = req_rx.try_recv() {
            match msg {
                WorkerMsg::Load(req) => {
                    enqueue_request(*req, &mut pending_interactive, &mut pending_prefetch);
                }
                WorkerMsg::Shutdown => {
                    should_exit = true;
                    break;
                }
            }
        }
        if should_exit || shutdown.load(Ordering::Acquire) {
            break;
        }

        let Some(job) = pending_interactive
            .take()
            .or_else(|| pending_prefetch.pop_front())
        else {
            continue;
        };

        if job.priority == LoadPriority::Interactive
            && job.generation != interactive_gen.load(Ordering::Acquire)
        {
            continue;
        }

        let job_cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = active_cancel.lock() {
            *guard = Some(Arc::clone(&job_cancel));
        }

        // Re-check after arming `active_cancel` to eliminate check-then-arm races.
        let superseded = shutdown.load(Ordering::Acquire)
            || (job.priority == LoadPriority::Interactive
                && job.generation != interactive_gen.load(Ordering::Acquire));
        if superseded {
            clear_active_cancel(&active_cancel);
            continue;
        }

        let prepared = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            load_and_prepare(&mut state, &job, &job_cancel, &shutdown)
        })) {
            Ok(res) => res,
            Err(_) => {
                state.reset();
                Some(error_attachment(
                    &job,
                    job.path.clone(),
                    job.media.clone(),
                    job.known_size.unwrap_or(0),
                    job.blob.clone(),
                    false,
                    "Attachment loader recovered from an unexpected error while preparing this file. Click Retry to reload."
                        .to_owned(),
                ))
            }
        };
        clear_active_cancel(&active_cancel);

        if state.needs_shrink() && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
            state.shrink_memory();
            last_shrink = Instant::now();
        }

        if shutdown.load(Ordering::Acquire) || job_cancel.load(Ordering::Acquire) {
            continue;
        }
        if job.priority == LoadPriority::Interactive
            && job.generation != interactive_gen.load(Ordering::Acquire)
        {
            continue;
        }

        if let Some(prepared) = prepared {
            let ctx = job.ctx;
            if res_tx.send(prepared).is_err() {
                break;
            }
            // Wake the UI thread ONLY when a prepared result actually arrives.
            ctx.request_repaint();
        }
    }
}

fn enqueue_request(
    req: LoadRequest,
    pending_interactive: &mut Option<LoadRequest>,
    pending_prefetch: &mut VecDeque<LoadRequest>,
) {
    match req.priority {
        LoadPriority::Interactive => {
            pending_prefetch.retain(|p| p.artifact_ref != req.artifact_ref);
            *pending_interactive = Some(req);
        }
        LoadPriority::Prefetch => {
            if pending_interactive
                .as_ref()
                .is_some_and(|cur| cur.artifact_ref == req.artifact_ref)
            {
                return;
            }
            if let Some(pos) = pending_prefetch
                .iter()
                .position(|p| p.artifact_ref == req.artifact_ref)
            {
                pending_prefetch.remove(pos);
            }
            while pending_prefetch.len() >= MAX_PREFETCH_QUEUE {
                pending_prefetch.pop_front();
            }
            pending_prefetch.push_back(req);
        }
    }
}

fn clear_active_cancel(active_cancel: &Mutex<Option<Arc<AtomicBool>>>) {
    if let Ok(mut guard) = active_cancel.lock() {
        *guard = None;
    }
}

fn is_cancelled(cancel: &AtomicBool, shutdown: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire)
}

fn is_text_like_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown"
            | "mdx"
            | "mdown"
            | "mkd"
            | "mkdn"
            | "txt"
            | "text"
            | "rst"
            | "adoc"
            | "json"
            | "jsonl"
            | "geojson"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "html"
            | "htm"
            | "svg"
            | "csv"
            | "tsv"
            | "css"
            | "scss"
            | "sql"
            | "py"
            | "rs"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "zig"
            | "rb"
            | "sh"
            | "bash"
            | "zsh"
            | "lean"
            | "diff"
            | "patch"
            | "mmd"
            | "mermaid"
            | "dot"
            | "gv"
            | "ini"
            | "cfg"
            | "conf"
            | "log"
            | "tex"
            | "typ"
    )
}

fn error_attachment(
    job: &LoadRequest,
    path: String,
    media: String,
    byte_len: u64,
    sha256: Option<String>,
    oversize: bool,
    error: String,
) -> PreparedAttachment {
    PreparedAttachment {
        delivery_ref: job.delivery_ref.clone(),
        artifact_ref: job.artifact_ref.clone(),
        name: job.name.clone(),
        path,
        media,
        priority: job.priority,
        byte_len,
        sha256,
        verified: false,
        probe: None,
        raw_text: None,
        raw_text_lines: Vec::new(),
        outcome: None,
        error: Some(error),
        oversize,
    }
}

enum DbBlobRead {
    Bytes {
        blob_digest: String,
        raw: Vec<u8>,
        resolved_path: String,
        resolved_media: String,
    },
    Oversize {
        blob_digest: String,
        byte_len: u64,
        resolved_path: String,
        resolved_media: String,
        error: String,
    },
    Error {
        blob_digest: Option<String>,
        byte_len: u64,
        resolved_path: String,
        resolved_media: String,
        error: String,
        reset_db: bool,
    },
    Cancelled,
}

fn read_blob_from_db(
    db: &Connection,
    job: &LoadRequest,
    cancel: &AtomicBool,
    shutdown: &AtomicBool,
) -> DbBlobRead {
    let mut resolved_path = job.path.clone();
    let mut resolved_media = job.media.clone();

    // 1. Resolve blob digest directly or fall back to `store::exact(&db, &asset_ref)`.
    let blob_digest = match job
        .blob
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            job.artifact_ref
                .strip_prefix("object:")
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .map(str::to_owned)
        }) {
        Some(d) => d,
        None => match store::exact(db, &job.artifact_ref) {
            Ok(record) => {
                if record.reference.kind == "asset" {
                    if let Some(p) = record.body["path"]
                        .as_str()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                    {
                        if resolved_path.is_empty() || resolved_path.starts_with("asset:") {
                            resolved_path = p.to_owned();
                        }
                    }
                    match record.body["blob"]
                        .as_str()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                    {
                        Some(b) => b.to_owned(),
                        None => {
                            return DbBlobRead::Error {
                                blob_digest: None,
                                byte_len: job.known_size.unwrap_or(0),
                                resolved_path,
                                resolved_media,
                                error: format!(
                                    "Artifact {} has no retained content digest.",
                                    job.artifact_ref
                                ),
                                reset_db: false,
                            };
                        }
                    }
                } else {
                    if resolved_media.is_empty() {
                        resolved_media = "application/json".to_owned();
                    }
                    record.reference.digest
                }
            }
            Err(err) => {
                return DbBlobRead::Error {
                    blob_digest: None,
                    byte_len: job.known_size.unwrap_or(0),
                    resolved_path,
                    resolved_media,
                    error: format!("Could not resolve {}: {err}", job.artifact_ref),
                    reset_db: true,
                };
            }
        },
    };

    if is_cancelled(cancel, shutdown) {
        return DbBlobRead::Cancelled;
    }

    // 2. Check object byte length & media before allocating the payload buffer.
    let meta_row: Result<Option<(i64, Option<String>)>, rusqlite::Error> = db
        .prepare_cached("SELECT length(bytes), media FROM objects WHERE digest = ?1")
        .and_then(|mut stmt| {
            stmt.query_row([blob_digest.as_str()], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()
        });
    let (byte_len, db_media) = match meta_row {
        Ok(Some((len, med))) => (u64::try_from(len).unwrap_or(0), med),
        Ok(None) => {
            return DbBlobRead::Error {
                blob_digest: Some(blob_digest.clone()),
                byte_len: job.known_size.unwrap_or(0),
                resolved_path,
                resolved_media,
                error: format!("Missing retained object bytes (object:{blob_digest})."),
                reset_db: false,
            };
        }
        Err(err) => {
            return DbBlobRead::Error {
                blob_digest: Some(blob_digest),
                byte_len: job.known_size.unwrap_or(0),
                resolved_path,
                resolved_media,
                error: format!("Failed to inspect retained artifact: {err}"),
                reset_db: true,
            };
        }
    };
    if resolved_media.is_empty() {
        if let Some(med) = db_media.filter(|m| !m.trim().is_empty()) {
            resolved_media = med;
        }
    }
    if byte_len > MAX_ATTACHMENT_BYTES {
        return DbBlobRead::Oversize {
            blob_digest,
            byte_len,
            resolved_path,
            resolved_media,
            error: format!(
                "Attachment ({}) exceeds the {} inline reader limit.",
                crate::desktop::fmt::format_bytes(byte_len),
                crate::desktop::fmt::format_bytes(MAX_ATTACHMENT_BYTES)
            ),
        };
    }

    if is_cancelled(cancel, shutdown) {
        return DbBlobRead::Cancelled;
    }

    // 3. Read retained bytes directly from SQLite.
    let raw_row: Result<Option<Vec<u8>>, rusqlite::Error> = db
        .prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")
        .and_then(|mut stmt| {
            stmt.query_row([blob_digest.as_str()], |r| r.get::<_, Vec<u8>>(0))
                .optional()
        });
    match raw_row {
        Ok(Some(raw)) => DbBlobRead::Bytes {
            blob_digest,
            raw,
            resolved_path,
            resolved_media,
        },
        Ok(None) => DbBlobRead::Error {
            blob_digest: Some(blob_digest.clone()),
            byte_len,
            resolved_path,
            resolved_media,
            error: format!("Missing retained object bytes (object:{blob_digest})."),
            reset_db: false,
        },
        Err(err) => DbBlobRead::Error {
            blob_digest: Some(blob_digest),
            byte_len,
            resolved_path,
            resolved_media,
            error: format!("Failed to read retained artifact bytes: {err}"),
            reset_db: true,
        },
    }
}

fn load_and_prepare(
    state: &mut WorkerState,
    job: &LoadRequest,
    cancel: &Arc<AtomicBool>,
    shutdown: &AtomicBool,
) -> Option<PreparedAttachment> {
    if is_cancelled(cancel, shutdown) {
        return None;
    }

    if let Some(known) = job.known_size {
        if known > MAX_ATTACHMENT_BYTES {
            return Some(error_attachment(
                job,
                job.path.clone(),
                job.media.clone(),
                known,
                job.blob.clone(),
                true,
                format!(
                    "Attachment exceeds the {} inline reader limit.",
                    crate::desktop::fmt::format_bytes(MAX_ATTACHMENT_BYTES)
                ),
            ));
        }
    }

    let read_result = {
        let db = match state.ensure_db(&job.root) {
            Ok(db) => db,
            Err(err) => {
                return Some(error_attachment(
                    job,
                    job.path.clone(),
                    job.media.clone(),
                    job.known_size.unwrap_or(0),
                    job.blob.clone(),
                    false,
                    err,
                ));
            }
        };
        read_blob_from_db(db, job, cancel, shutdown)
    };
    state.mark_dirty();

    let (blob_digest, raw, resolved_path, resolved_media) = match read_result {
        DbBlobRead::Bytes {
            blob_digest,
            raw,
            resolved_path,
            resolved_media,
        } => (blob_digest, raw, resolved_path, resolved_media),
        DbBlobRead::Oversize {
            blob_digest,
            byte_len,
            resolved_path,
            resolved_media,
            error,
        } => {
            return Some(error_attachment(
                job,
                resolved_path,
                resolved_media,
                byte_len,
                Some(blob_digest),
                true,
                error,
            ));
        }
        DbBlobRead::Error {
            blob_digest,
            byte_len,
            resolved_path,
            resolved_media,
            error,
            reset_db,
        } => {
            if reset_db {
                state.reset();
            }
            return Some(error_attachment(
                job,
                resolved_path,
                resolved_media,
                byte_len,
                blob_digest,
                false,
                error,
            ));
        }
        DbBlobRead::Cancelled => return None,
    };

    if is_cancelled(cancel, shutdown) {
        return None;
    }

    let computed = ai_personas::store::sha256_bytes(&raw);
    if !computed.eq_ignore_ascii_case(&blob_digest) {
        return Some(error_attachment(
            job,
            resolved_path,
            resolved_media,
            raw.len() as u64,
            Some(blob_digest),
            false,
            "Retained artifact SHA-256 digest mismatch.".to_owned(),
        ));
    }

    if is_cancelled(cancel, shutdown) {
        return None;
    }

    // 4. Probe bytes and extract optional raw UTF-8/UTF-16 text + line offsets for text/markdown files.
    let probe_name = if !resolved_path.is_empty() && !resolved_path.starts_with("asset:") {
        resolved_path.as_str()
    } else {
        job.name.as_str()
    };
    let declared_mime = resolved_media
        .split(';')
        .next()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let probe = probe_bytes(probe_name, &raw, declared_mime);

    let (raw_text, raw_text_lines): (Option<Arc<str>>, Vec<(usize, usize)>) =
        if raw.len() <= MAX_RAW_TEXT_BYTES && (probe.is_text || is_text_like_ext(&probe.ext)) {
            match decode_text_bytes(&raw) {
                Some(text) => {
                    let lines = index_raw_text_lines(&text);
                    (Some(Arc::<str>::from(text)), lines)
                }
                None => (None, Vec::new()),
            }
        } else {
            (None, Vec::new())
        };

    if is_cancelled(cancel, shutdown) {
        return None;
    }

    // 5. Build `RenderOutcome` strictly off the UI thread via `RendererRegistry::standard()`.
    let actual_len = raw.len() as u64;
    let display_name = resolved_path
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty() && !s.starts_with("asset:"))
        .unwrap_or(&job.name)
        .to_owned();
    let input = RenderInput {
        path: None,
        display_name: display_name.clone(),
        probe: probe.clone(),
        bytes: Some(Arc::from(raw)),
        allow_adjacent_resources: false,
    };
    let registry = RendererRegistry::standard();
    let profile = RenderProfile::InlineBounded {
        max_bytes: MAX_ATTACHMENT_BYTES,
    };
    let rendered = plugins::with_active_cancel(Arc::clone(cancel), || {
        registry.render_with_fallback(&input, None, profile)
    });

    if is_cancelled(cancel, shutdown) {
        return None;
    }

    let (outcome, error) = match rendered {
        Ok(outcome) => (Some(outcome), None),
        Err(err) => (None, Some(err)),
    };

    Some(PreparedAttachment {
        delivery_ref: job.delivery_ref.clone(),
        artifact_ref: job.artifact_ref.clone(),
        name: display_name,
        path: resolved_path,
        media: resolved_media,
        priority: job.priority,
        byte_len: actual_len,
        sha256: Some(blob_digest),
        verified: true,
        probe: Some(probe),
        raw_text,
        raw_text_lines,
        outcome,
        error,
        oversize: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn create_test_workspace(objects: &[(&str, &str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create temp workspace");
        let conn = Connection::open(dir.path().join("neural.sqlite")).expect("create sqlite db");
        conn.execute_batch(
            "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO metadata(key, value) VALUES ('format', 'neural-runtime-v3');
             CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);",
        )
        .expect("init schema");
        for &(digest, media, bytes) in objects {
            conn.execute(
                "INSERT INTO objects(digest, media, bytes) VALUES (?1, ?2, ?3)",
                params![digest, media, bytes],
            )
            .expect("insert object");
        }
        dir
    }

    fn make_request(
        root: &Path,
        artifact_ref: &str,
        name: &str,
        media: &str,
        blob: Option<&str>,
        known_size: Option<u64>,
    ) -> LoadRequest {
        LoadRequest {
            root: root.to_path_buf(),
            delivery_ref: "delivery:d1@1".to_owned(),
            artifact_ref: artifact_ref.to_owned(),
            name: name.to_owned(),
            path: format!("reports/{name}"),
            media: media.to_owned(),
            blob: blob.map(str::to_owned),
            known_size,
            priority: LoadPriority::Interactive,
            generation: 1,
            ctx: egui::Context::default(),
        }
    }

    fn repeated_lines(target_len: usize, fill: u8) -> Vec<u8> {
        let mut buf = Vec::with_capacity(target_len);
        let mut line = [fill; 64];
        line[63] = b'\n';
        while buf.len() + line.len() <= target_len {
            buf.extend_from_slice(&line);
        }
        while buf.len() < target_len {
            buf.push(fill);
        }
        buf
    }

    #[test]
    fn sha256_verification_accepts_valid_and_rejects_mismatch() {
        let valid_bytes = b"# Verified Report\nAll checks pass.\n";
        let valid_digest = ai_personas::store::sha256_bytes(valid_bytes);
        let bad_digest = "0".repeat(64);
        let bad_bytes = b"corrupted payload bytes";

        let dir = create_test_workspace(&[
            (&valid_digest, "text/markdown", valid_bytes),
            (&bad_digest, "text/plain", bad_bytes),
        ]);

        let mut state = WorkerState::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = AtomicBool::new(false);

        let valid_req = make_request(
            dir.path(),
            "asset:valid@1",
            "report.md",
            "text/markdown",
            Some(&valid_digest),
            Some(valid_bytes.len() as u64),
        );
        let prepared = load_and_prepare(&mut state, &valid_req, &cancel, &shutdown)
            .expect("valid attachment prepared");
        assert!(prepared.verified);
        assert!(!prepared.oversize);
        assert!(prepared.error.is_none());
        assert_eq!(prepared.sha256.as_deref(), Some(valid_digest.as_str()));
        assert_eq!(prepared.byte_len, valid_bytes.len() as u64);
        assert_eq!(
            prepared.raw_text.as_deref(),
            Some("# Verified Report\nAll checks pass.\n")
        );
        assert!(prepared.outcome.is_some());

        let bad_req = make_request(
            dir.path(),
            "asset:bad@1",
            "tampered.txt",
            "text/plain",
            Some(&bad_digest),
            Some(bad_bytes.len() as u64),
        );
        let rejected = load_and_prepare(&mut state, &bad_req, &cancel, &shutdown)
            .expect("mismatched attachment returns error card");
        assert!(!rejected.verified);
        assert!(!rejected.oversize);
        assert!(rejected.raw_text.is_none());
        assert!(rejected.outcome.is_none());
        assert!(
            rejected
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("SHA-256")),
            "expected SHA-256 mismatch error, got: {:?}",
            rejected.error
        );
    }

    #[test]
    fn raw_text_respects_four_mib_cap() {
        let at_cap_bytes = repeated_lines(MAX_RAW_TEXT_BYTES, b'a');
        let at_cap_digest = ai_personas::store::sha256_bytes(&at_cap_bytes);
        let over_cap_bytes = repeated_lines(MAX_RAW_TEXT_BYTES + 1, b'b');
        let over_cap_digest = ai_personas::store::sha256_bytes(&over_cap_bytes);

        let dir = create_test_workspace(&[
            (&at_cap_digest, "text/plain", &at_cap_bytes),
            (&over_cap_digest, "text/plain", &over_cap_bytes),
        ]);

        let mut state = WorkerState::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = AtomicBool::new(false);

        let at_cap_req = make_request(
            dir.path(),
            "asset:at-cap@1",
            "at_cap.txt",
            "text/plain",
            Some(&at_cap_digest),
            Some(at_cap_bytes.len() as u64),
        );
        let at_cap = load_and_prepare(&mut state, &at_cap_req, &cancel, &shutdown)
            .expect("at-cap text prepared");
        assert!(at_cap.verified);
        assert!(!at_cap.oversize);
        assert_eq!(at_cap.byte_len, MAX_RAW_TEXT_BYTES as u64);
        assert_eq!(
            at_cap.raw_text.as_ref().map(|s| s.len()),
            Some(MAX_RAW_TEXT_BYTES)
        );
        assert!(at_cap.outcome.is_some());

        let over_cap_req = make_request(
            dir.path(),
            "asset:over-cap@1",
            "over_cap.txt",
            "text/plain",
            Some(&over_cap_digest),
            Some(over_cap_bytes.len() as u64),
        );
        let over_cap = load_and_prepare(&mut state, &over_cap_req, &cancel, &shutdown)
            .expect("over-cap text prepared");
        assert!(over_cap.verified);
        assert!(!over_cap.oversize);
        assert_eq!(over_cap.byte_len, (MAX_RAW_TEXT_BYTES + 1) as u64);
        assert!(
            over_cap.raw_text.is_none(),
            "raw_text must be omitted above 4 MiB cap"
        );
        assert!(over_cap.outcome.is_some());
    }

    #[test]
    fn oversize_attachment_rejected_by_known_size_and_db_length() {
        let mut state = WorkerState::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = AtomicBool::new(false);

        // 1. Fast path: known_size > 32 MiB returns oversize without touching SQLite.
        let fast_req = make_request(
            Path::new("/nonexistent/delivery-reader-oversize-fast"),
            "asset:huge-known@1",
            "archive.bin",
            "application/octet-stream",
            Some("deadbeef"),
            Some(MAX_ATTACHMENT_BYTES + 1),
        );
        let fast_res = load_and_prepare(&mut state, &fast_req, &cancel, &shutdown)
            .expect("fast-path oversize prepared");
        assert!(fast_res.oversize);
        assert!(!fast_res.verified);
        assert_eq!(fast_res.byte_len, MAX_ATTACHMENT_BYTES + 1);
        assert!(fast_res.raw_text.is_none());
        assert!(fast_res.outcome.is_none());
        assert!(fast_res.error.is_some());

        // 2. DB-level path: known_size is None, SQLite `length(bytes) > 32 MiB` rejects before reading blob.
        let dir = create_test_workspace(&[]);
        let huge_digest = "f".repeat(64);
        {
            let conn = Connection::open(dir.path().join("neural.sqlite")).expect("open db");
            conn.execute(
                "INSERT INTO objects(digest, media, bytes) VALUES (?1, 'application/octet-stream', zeroblob(?2))",
                params![huge_digest, (MAX_ATTACHMENT_BYTES + 1) as i64],
            )
            .expect("insert oversize zeroblob");
        }

        let db_req = make_request(
            dir.path(),
            "asset:huge-db@1",
            "huge.bin",
            "application/octet-stream",
            Some(&huge_digest),
            None,
        );
        let db_res = load_and_prepare(&mut state, &db_req, &cancel, &shutdown)
            .expect("db-level oversize prepared");
        assert!(db_res.oversize);
        assert!(!db_res.verified);
        assert_eq!(db_res.byte_len, MAX_ATTACHMENT_BYTES + 1);
        assert!(db_res.raw_text.is_none());
        assert!(db_res.outcome.is_none());
        assert!(
            db_res
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("exceeds")),
            "expected oversize error message, got: {:?}",
            db_res.error
        );
    }

    #[test]
    fn sqlite_pragmas_disable_mmap_and_cap_cache_size() {
        let dir = create_test_workspace(&[]);
        let mut state = WorkerState::new();
        {
            let db = state.ensure_db(dir.path()).expect("open worker db");
            let cache_size: i64 = db
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .expect("read cache_size");
            assert_eq!(cache_size, -2048);
            let mmap_size: Option<i64> = db
                .query_row("PRAGMA mmap_size;", [], |r| r.get(0))
                .optional()
                .expect("read mmap_size");
            if let Some(mmap) = mmap_size {
                assert_eq!(mmap, 0);
            }
        }
        state.mark_dirty();
        assert!(state.needs_shrink());
        state.shrink_memory();
        assert!(!state.needs_shrink());
    }

    #[test]
    fn index_raw_text_lines_handles_lf_crlf_blanks_and_utf8() {
        assert!(index_raw_text_lines("").is_empty());

        let single = "hello world";
        let single_idx = index_raw_text_lines(single);
        assert_eq!(single_idx, vec![(0, single.len())]);
        assert_eq!(&single[single_idx[0].0..single_idx[0].1], "hello world");

        let sample = "alpha\r\nbeta\n\nγδε — 🦀\r\n";
        let ranges = index_raw_text_lines(sample);
        let lines: Vec<&str> = ranges.iter().map(|&(s, e)| &sample[s..e]).collect();
        assert_eq!(lines, vec!["alpha", "beta", "", "γδε — 🦀"]);

        // End-to-end verification via `load_and_prepare`.
        let payload = b"first line\r\nsecond line\nthird line\n";
        let digest = ai_personas::store::sha256_bytes(payload);
        let dir = create_test_workspace(&[(&digest, "text/plain", payload)]);
        let mut state = WorkerState::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = AtomicBool::new(false);
        let req = make_request(
            dir.path(),
            "asset:lines@1",
            "notes.txt",
            "text/plain",
            Some(&digest),
            Some(payload.len() as u64),
        );
        let prepared = load_and_prepare(&mut state, &req, &cancel, &shutdown)
            .expect("line-indexed text prepared");
        let raw = prepared.raw_text.as_deref().expect("raw_text decoded");
        let prepared_lines: Vec<&str> = prepared
            .raw_text_lines
            .iter()
            .map(|&(s, e)| &raw[s..e])
            .collect();
        assert_eq!(prepared_lines, vec!["first line", "second line", "third line"]);
    }

    #[test]
    fn worker_recovers_after_dead_thread_and_cancels_pending() {
        let payload = b"recovered payload\nline two\n";
        let digest = ai_personas::store::sha256_bytes(payload);
        let dir = create_test_workspace(&[(&digest, "text/plain", payload)]);
        let mut worker = DeliveryReaderWorker::new(dir.path().to_path_buf());

        // 1. `cancel_pending` bumps generation and arms active cancel flag cleanly.
        let before_gen = worker.interactive_gen_for_test();
        let cancel_flag = worker.arm_active_cancel_for_test();
        worker.cancel_pending();
        assert!(cancel_flag.load(Ordering::Acquire));
        assert_eq!(worker.interactive_gen_for_test(), before_gen.wrapping_add(1));

        // 2. Dead worker thread is detected and automatically restarted on `request_interactive`.
        worker.inject_finished_thread_for_test();
        let req = make_request(
            dir.path(),
            "asset:recover@1",
            "recover.txt",
            "text/plain",
            Some(&digest),
            Some(payload.len() as u64),
        );
        assert!(
            worker.request_interactive(req),
            "request_interactive must restart finished worker thread cleanly"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received: Option<PreparedAttachment> = None;
        while Instant::now() < deadline && received.is_none() {
            let _ = worker.drain_into(|item| {
                received = Some(item);
            });
            if received.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let item = received.expect("restarted worker should deliver prepared attachment");
        assert!(item.verified);
        assert_eq!(item.raw_text.as_deref(), Some("recovered payload\nline two\n"));
        assert_eq!(item.raw_text_lines.len(), 2);
        worker.shutdown();
    }
}
