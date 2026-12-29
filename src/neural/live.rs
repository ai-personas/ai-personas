//! Optional, ephemeral observations for local Studio windows.
//! A progress file is never part of an archive, decision, prompt or wake event.
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use crate::provider::LivePreviewKind;

fn deserialize_opt_live_kind<'de, D>(
    deserializer: D,
) -> Result<Option<LivePreviewKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.as_deref().and_then(LivePreviewKind::from_wire_str))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReplyDraft {
    pub text: String,
    pub truncated: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Progress {
    pub stream_bytes: u64,
    pub observed_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invocation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_draft: Option<ReplyDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_peer_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_peer_text: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_live_kind"
    )]
    pub live_kind: Option<LivePreviewKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workcell_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workcell_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workcell_execution_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workcell_execution_transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workcell_failover_reason: Option<String>,
}

impl Progress {
    pub fn has_live_preview_fields(&self) -> bool {
        self.live_preview.is_some()
            || self.live_reasoning.is_some()
            || self.live_peer_target.is_some()
            || self.live_peer_text.is_some()
            || self.live_kind.is_some()
    }

    pub fn has_live_text(&self) -> bool {
        self.reply_draft.is_some() || self.has_live_preview_fields()
    }

    pub fn clear_live_preview_fields(&mut self) {
        self.live_preview = None;
        self.live_reasoning = None;
        self.live_peer_target = None;
        self.live_peer_text = None;
        self.live_kind = None;
    }

    pub fn invocation_tag(&self) -> Option<&str> {
        self.invocation.as_deref()
    }

    pub fn with_workcell_created(mut self, task_id: &str, surface: &str, created: i64) -> Self {
        self.invocation = Some(format!("workcell:{task_id}:{surface}:{created}"));
        self
    }

    pub fn with_workcell_model(
        mut self,
        model: Option<String>,
        model_name: Option<String>,
    ) -> Self {
        if model.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            self.workcell_model = model;
        }
        if model_name.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            self.workcell_model_name = model_name;
        }
        self
    }

    pub fn workcell_placeholder(
        task_id: &str,
        surface: &str,
        observed_at: i64,
        preview: String,
    ) -> Self {
        Self {
            stream_bytes: 0,
            observed_at,
            invocation: Some(format!("workcell:{task_id}:{surface}")),
            reply_draft: None,
            live_preview: Some(preview),
            live_reasoning: None,
            live_peer_target: None,
            live_peer_text: None,
            live_kind: Some(LivePreviewKind::Decision),
            workcell_model: None,
            workcell_model_name: None,
            workcell_execution_surface: None,
            workcell_execution_transport: None,
            workcell_failover_reason: None,
        }
    }
}

fn address(root: &Path, call: &str) -> PathBuf {
    root.join(format!(
        ".stream-{}",
        crate::store::sha256_bytes(call.as_bytes())
    ))
}

#[cfg(not(unix))]
fn lock_address(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

pub fn read(root: &Path, call: &str) -> Option<Progress> {
    let path = address(root, call);
    let file = File::open(&path).ok()?;
    let mut progress: Progress = serde_json::from_reader(BufReader::new(&file)).ok()?;
    #[cfg(unix)]
    let owned = session::locked_by_owner(&file).unwrap_or(false);
    #[cfg(not(unix))]
    let owned = File::open(lock_address(&path))
        .ok()
        .and_then(|lock| session::locked_by_owner(&lock).ok())
        .unwrap_or(false);
    if progress.has_live_text()
        && (progress.invocation.as_deref() != Some(call) || !owned)
    {
        progress.reply_draft = None;
        progress.clear_live_preview_fields();
    }
    Some(progress)
}

pub(super) fn remove(root: &Path, call: &str) {
    remove_progress_files(&address(root, call));
}

fn workcell_address(root: &Path, task_id: &str) -> PathBuf {
    root.join(format!(
        ".stream-wc-{}",
        crate::store::sha256_bytes(task_id.as_bytes())
    ))
}

static WORKCELL_PROGRESS_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn workcell_progress_lock() -> &'static std::sync::Mutex<()> {
    WORKCELL_PROGRESS_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

type StudioWakeupCallback = std::sync::Arc<dyn Fn() + Send + Sync>;

static STUDIO_WAKEUPS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<PathBuf, StudioWakeupCallback>>,
> = std::sync::OnceLock::new();

fn canonical_wakeup_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub fn register_studio_wakeup(root: &Path, cb: std::sync::Arc<dyn Fn() + Send + Sync>) {
    let key = canonical_wakeup_key(root);
    let map = STUDIO_WAKEUPS.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(key, cb);
    }
}

pub fn notify_studio_wakeup(root: &Path) {
    let key = canonical_wakeup_key(root);
    let cb = STUDIO_WAKEUPS
        .get()
        .and_then(|map| map.lock().ok())
        .and_then(|guard| guard.get(&key).cloned());
    if let Some(cb) = cb {
        cb();
    }
}

fn read_workcell_at(path: &Path) -> Option<Progress> {
    let file = File::open(path).ok()?;
    serde_json::from_reader(BufReader::new(file)).ok()
}

fn write_workcell_atomic(path: &Path, progress: &Progress) {
    let Ok(encoded) = serde_json::to_vec(progress) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent) {
        if tmp.write_all(&encoded).is_ok() {
            let _ = tmp.persist(path);
        }
    }
}

/// Best-effort ephemeral live progress file for an active delegated workcell
/// (ACP session chunks or MCP / Gemini browser milestones). Preserves any previously
/// recorded `workcell_model` / `workcell_model_name`, execution provenance metadata,
/// and monotonic `stream_bytes` when callers do not pass explicit values.
pub fn write_workcell_progress(
    root: &Path,
    task_id: &str,
    surface: &str,
    stream_bytes: u64,
    live_preview: Option<String>,
    live_reasoning: Option<String>,
    live_kind: Option<LivePreviewKind>,
) {
    write_workcell_progress_with_model(
        root,
        task_id,
        surface,
        stream_bytes,
        live_preview,
        live_reasoning,
        live_kind,
        None,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn write_workcell_progress_with_model(
    root: &Path,
    task_id: &str,
    surface: &str,
    stream_bytes: u64,
    live_preview: Option<String>,
    live_reasoning: Option<String>,
    live_kind: Option<LivePreviewKind>,
    workcell_model: Option<String>,
    workcell_model_name: Option<String>,
) {
    {
        let _guard = workcell_progress_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = workcell_address(root, task_id);
        let prev = read_workcell_at(&path);
        let merged_bytes = prev
            .as_ref()
            .map_or(stream_bytes, |p| p.stream_bytes.max(stream_bytes));
        let merged_model = workcell_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.as_ref().and_then(|p| p.workcell_model.clone()));
        let merged_model_name = workcell_model_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.as_ref().and_then(|p| p.workcell_model_name.clone()));
        let merged_exec_surface = prev
            .as_ref()
            .and_then(|p| p.workcell_execution_surface.clone());
        let merged_exec_transport = prev
            .as_ref()
            .and_then(|p| p.workcell_execution_transport.clone());
        let merged_failover_reason = prev
            .as_ref()
            .and_then(|p| p.workcell_failover_reason.clone());
        let progress = Progress {
            stream_bytes: merged_bytes,
            observed_at: super::now(),
            invocation: Some(format!("workcell:{task_id}:{surface}")),
            reply_draft: None,
            live_preview,
            live_reasoning,
            live_peer_target: None,
            live_peer_text: None,
            live_kind,
            workcell_model: merged_model,
            workcell_model_name: merged_model_name,
            workcell_execution_surface: merged_exec_surface,
            workcell_execution_transport: merged_exec_transport,
            workcell_failover_reason: merged_failover_reason,
        };
        write_workcell_atomic(&path, &progress);
    }
    notify_studio_wakeup(root);
}

pub fn write_workcell_execution_meta(
    root: &Path,
    task_id: &str,
    surface: &str,
    execution_surface: Option<String>,
    execution_transport: Option<String>,
    failover_reason: Option<String>,
) {
    {
        let _guard = workcell_progress_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = workcell_address(root, task_id);
        let prev = read_workcell_at(&path);
        let merged_exec_surface = execution_surface
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.as_ref().and_then(|p| p.workcell_execution_surface.clone()));
        let merged_exec_transport = execution_transport
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.as_ref().and_then(|p| p.workcell_execution_transport.clone()));
        let merged_failover_reason = failover_reason
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.as_ref().and_then(|p| p.workcell_failover_reason.clone()));
        let mut progress = prev.unwrap_or_default();
        progress.observed_at = super::now();
        if progress.invocation.is_none() {
            progress.invocation = Some(format!("workcell:{task_id}:{surface}"));
        }
        progress.workcell_execution_surface = merged_exec_surface;
        progress.workcell_execution_transport = merged_exec_transport;
        progress.workcell_failover_reason = merged_failover_reason;
        write_workcell_atomic(&path, &progress);
    }
    notify_studio_wakeup(root);
}

pub fn read_workcell(root: &Path, task_id: &str) -> Option<Progress> {
    read_workcell_at(&workcell_address(root, task_id))
}

pub fn remove_workcell(root: &Path, task_id: &str) {
    {
        let _guard = workcell_progress_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = std::fs::remove_file(workcell_address(root, task_id));
    }
    notify_studio_wakeup(root);
}

mod message_receipt;
pub use message_receipt::{inspect as message_receipt, participation_terms, rejected_decision};
pub(super) use message_receipt::{operator_answer, roster_publication};
mod session;
pub(crate) use session::{finish_requested, request_finish, SessionOwner};
pub use session::{observe_runner, RunScope, RunnerObservation, RunnerSession};

const PUBLISH_MIN_INTERVAL: Duration = Duration::from_millis(200);

struct PublishIoState {
    path: PathBuf,
    // A reader may display a draft or live preview only while this process holds its exact inode.
    owner: Option<File>,
}

struct PublishedAck {
    progress: Progress,
    revision: u64,
    preview_revision: u64,
}

fn remove_progress_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(lock_address(path));
}

fn write_progress_blocking(
    io: &mut PublishIoState,
    progress: Progress,
    revision: u64,
    preview_revision: u64,
    has_live_text: bool,
) -> Option<PublishedAck> {
    if !has_live_text {
        // Withdraw even if a replacement file cannot be written.
        io.owner = None;
    }
    let encoded = serde_json::to_vec(&progress).ok()?;
    let parent = io.path.parent()?;
    // An unavailable display must never interrupt an authorized call.
    #[cfg(unix)]
    {
        let mut file = tempfile::NamedTempFile::new_in(parent).ok()?;
        use std::os::fd::AsRawFd;
        if has_live_text
            && unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
        {
            return None;
        }
        file.write_all(&encoded).ok()?;
        let published = file.persist(&io.path).ok()?;
        io.owner = has_live_text.then_some(published);
        Some(PublishedAck {
            progress,
            revision,
            preview_revision,
        })
    }
    #[cfg(not(unix))]
    {
        let mut acquired_lock = None;
        if has_live_text && io.owner.is_none() {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_address(&io.path))
                .ok()?;
            if !crate::platform::try_lock_exclusive(&f).unwrap_or(false) {
                return None;
            }
            acquired_lock = Some(f);
        }
        let mut file = tempfile::NamedTempFile::new_in(parent).ok()?;
        file.write_all(&encoded).ok()?;
        file.persist(&io.path).ok()?;
        if has_live_text {
            if let Some(f) = acquired_lock {
                io.owner = Some(f);
            }
        } else {
            io.owner = None;
        }
        Some(PublishedAck {
            progress,
            revision,
            preview_revision,
        })
    }
}

pub(super) struct Publisher {
    invocation: String,
    published: Progress,
    revision: u64,
    preview_revision: u64,
    last: Option<Instant>,
    io: Option<PublishIoState>,
    in_flight: Option<tokio::sync::oneshot::Receiver<(PublishIoState, Option<PublishedAck>)>>,
    abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cleaned_up: bool,
}

impl Publisher {
    pub fn new(root: &Path, call: &str) -> Self {
        let path = address(root, call);
        Self {
            io: Some(PublishIoState { path, owner: None }),
            invocation: call.to_owned(),
            published: Progress::default(),
            revision: 0,
            preview_revision: 0,
            last: None,
            in_flight: None,
            abandoned: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cleaned_up: false,
        }
    }

    pub fn observe(&mut self, cancellation: &crate::provider::Cancellation) {
        if let Some(rx) = self.in_flight.as_mut() {
            match rx.try_recv() {
                Ok((io, ack)) => {
                    self.in_flight = None;
                    self.io = Some(io);
                    if let Some(ack) = ack {
                        self.published = ack.progress;
                        self.revision = ack.revision;
                        self.preview_revision = ack.preview_revision;
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    // Previous blocking disk rewrite still in flight; coalesce.
                    return;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    self.in_flight = None;
                    return;
                }
            }
        }
        let had_live_text = self.published.has_live_text();
        let forced_withdraw = cancellation.is_cancelled() && had_live_text;
        // Rate-limit ALL disk rewrites (including draft/preview changes) to >= 200ms
        // BEFORE polling `public_reply_since` / `live_telemetry_since` (avoiding mutex
        // traffic and multi-KB string clones on suppressed ticks), except forced
        // withdrawal when a live draft/preview must be cleared immediately on cancel.
        if !forced_withdraw
            && self
                .last
                .is_some_and(|at| at.elapsed() < PUBLISH_MIN_INTERVAL)
        {
            return;
        }
        let Some(mut io) = self.io.take() else {
            return;
        };

        let bytes = cancellation.stream_bytes();
        let reply_change = cancellation.public_reply_since(self.revision);
        let telemetry_change = cancellation.live_telemetry_since(self.preview_revision);
        let bytes_changed = bytes > self.published.stream_bytes;
        let draft_changed = match &reply_change {
            Some((_, next)) => {
                next.as_ref().map(|(text, truncated)| (text.as_str(), *truncated))
                    != self
                        .published
                        .reply_draft
                        .as_ref()
                        .map(|d| (d.text.as_str(), d.truncated))
            }
            None => false,
        };
        let preview_changed = match &telemetry_change {
            Some((_, next)) => {
                next.preview.as_deref() != self.published.live_preview.as_deref()
                    || next.reasoning.as_deref() != self.published.live_reasoning.as_deref()
                    || next.peer_target.as_deref() != self.published.live_peer_target.as_deref()
                    || next.peer_text.as_deref() != self.published.live_peer_text.as_deref()
                    || next.kind != self.published.live_kind
            }
            None => false,
        };

        if !draft_changed && !preview_changed {
            if let Some((rev, _)) = reply_change {
                self.revision = rev;
            }
            if let Some((prev_rev, _)) = telemetry_change {
                self.preview_revision = prev_rev;
            }
            if !bytes_changed {
                self.io = Some(io);
                return;
            }
        }

        let (revision, draft) = match reply_change {
            Some((revision, draft)) => (
                revision,
                draft.map(|(text, truncated)| ReplyDraft { text, truncated }),
            ),
            None => (self.revision, self.published.reply_draft.clone()),
        };
        let (
            preview_revision,
            live_preview,
            live_reasoning,
            live_peer_target,
            live_peer_text,
            live_kind,
        ) = match telemetry_change {
            Some((preview_revision, snap)) => (
                preview_revision,
                snap.preview,
                snap.reasoning,
                snap.peer_target,
                snap.peer_text,
                snap.kind,
            ),
            None => (
                self.preview_revision,
                self.published.live_preview.clone(),
                self.published.live_reasoning.clone(),
                self.published.live_peer_target.clone(),
                self.published.live_peer_text.clone(),
                self.published.live_kind,
            ),
        };
        let has_live_text = draft.is_some()
            || live_preview.is_some()
            || live_reasoning.is_some()
            || live_peer_target.is_some()
            || live_peer_text.is_some()
            || live_kind.is_some();

        self.last = Some(Instant::now());
        let progress = Progress {
            stream_bytes: bytes,
            observed_at: if bytes_changed || draft_changed || preview_changed {
                super::now()
            } else {
                self.published.observed_at
            },
            invocation: has_live_text.then(|| self.invocation.clone()),
            reply_draft: draft,
            live_preview,
            live_reasoning,
            live_peer_target,
            live_peer_text,
            live_kind,
            workcell_model: None,
            workcell_model_name: None,
            workcell_execution_surface: None,
            workcell_execution_transport: None,
            workcell_failover_reason: None,
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.in_flight = Some(rx);
            let abandoned = std::sync::Arc::clone(&self.abandoned);
            handle.spawn_blocking(move || {
                if abandoned.load(std::sync::atomic::Ordering::Acquire) {
                    let path = io.path;
                    drop(io.owner);
                    remove_progress_files(&path);
                    return;
                }
                let ack = write_progress_blocking(
                    &mut io,
                    progress,
                    revision,
                    preview_revision,
                    has_live_text,
                );
                if abandoned.load(std::sync::atomic::Ordering::Acquire) {
                    let path = io.path;
                    drop(io.owner);
                    remove_progress_files(&path);
                    return;
                }
                if let Err((io, _)) = tx.send((io, ack)) {
                    let path = io.path;
                    drop(io.owner);
                    remove_progress_files(&path);
                }
            });
        } else {
            if let Some(ack) = write_progress_blocking(
                &mut io,
                progress,
                revision,
                preview_revision,
                has_live_text,
            ) {
                self.published = ack.progress;
                self.revision = ack.revision;
                self.preview_revision = ack.preview_revision;
            }
            self.io = Some(io);
        }
    }

    pub async fn finish(mut self) {
        self.cleaned_up = true;
        if self.last.is_none() && self.in_flight.is_none() {
            return;
        }
        self.abandoned
            .store(true, std::sync::atomic::Ordering::Release);
        let io = if let Some(rx) = self.in_flight.take() {
            rx.await.ok().map(|(io, _)| io)
        } else {
            self.io.take()
        };
        if let Some(io) = io {
            let _ = tokio::task::spawn_blocking(move || {
                let path = io.path;
                drop(io.owner);
                remove_progress_files(&path);
            })
            .await;
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        if self.last.is_none() && self.in_flight.is_none() {
            return;
        }
        self.abandoned
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(rx) = self.in_flight.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Ok((io, _)) = rx.await {
                        let _ = tokio::task::spawn_blocking(move || {
                            let path = io.path;
                            drop(io.owner);
                            remove_progress_files(&path);
                        })
                        .await;
                    }
                });
            } else if let Ok((io, _)) = rx.blocking_recv() {
                let path = io.path;
                drop(io.owner);
                remove_progress_files(&path);
            }
        } else if let Some(io) = self.io.take() {
            let path = io.path;
            drop(io.owner); // Release flock immediately on drop.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || remove_progress_files(&path));
            } else {
                remove_progress_files(&path);
            }
        }
    }
}

#[cfg(test)]
mod workcell_live_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn workcell_progress_preserves_metadata_monotonic_bytes_and_triggers_wakeup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        register_studio_wakeup(
            root,
            Arc::new(move || {
                hits_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        write_workcell_progress_with_model(
            root,
            "wc_test1",
            "gemini_web_tasks",
            120,
            None,
            Some("Thinking...".to_owned()),
            Some(LivePreviewKind::Thinking),
            Some("gemini-3.1-pro".to_owned()),
            Some("Gemini 3.1 Pro".to_owned()),
        );
        write_workcell_execution_meta(
            root,
            "wc_test1",
            "gemini_web_tasks",
            Some("antigravity".to_owned()),
            Some("stdio_acp_failover".to_owned()),
            Some("browser unclaimed after 20s".to_owned()),
        );
        write_workcell_progress_with_model(
            root,
            "wc_test1",
            "gemini_web_tasks",
            42,
            Some("Answer text".to_owned()),
            Some("Thinking...".to_owned()),
            Some(LivePreviewKind::Decision),
            None,
            None,
        );

        let cur = read_workcell(root, "wc_test1").expect("progress exists");
        assert_eq!(cur.stream_bytes, 120, "stream_bytes must be monotonic");
        assert_eq!(cur.workcell_model.as_deref(), Some("gemini-3.1-pro"));
        assert_eq!(cur.workcell_model_name.as_deref(), Some("Gemini 3.1 Pro"));
        assert_eq!(cur.workcell_execution_surface.as_deref(), Some("antigravity"));
        assert_eq!(
            cur.workcell_execution_transport.as_deref(),
            Some("stdio_acp_failover")
        );
        assert_eq!(
            cur.workcell_failover_reason.as_deref(),
            Some("browser unclaimed after 20s")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        remove_workcell(root, "wc_test1");
        assert!(read_workcell(root, "wc_test1").is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 4);
    }
}
