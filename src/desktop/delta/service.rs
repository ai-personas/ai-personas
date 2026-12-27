//! Persistent background worker pool and bounded CPU/GPU LRU caches for visual deltas.
//!
//! A dedicated worker thread owns a persistent read-only SQLite connection
//! (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, `PRAGMA query_only = ON`,
//! `PRAGMA temp_store = MEMORY`, `PRAGMA cache_size = -2048`,
//! `PRAGMA mmap_size = 0`)
//! and never hold locks across UI frames. All CPU result caching and budgeted
//! GPU texture uploads live strictly on the UI thread.

use super::engines::compute_delta_checked;
use super::{DeltaKey, DeltaResult, DeltaVisual, FileRevision};
use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions};
use rusqlite::{Connection, InterruptHandle, OpenFlags, OptionalExtension};
use std::borrow::{Borrow, Cow};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WORKER_COUNT: usize = 1;
const CPU_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const CPU_CACHE_MAX_ENTRIES: usize = 128;
const GPU_POOL_MAX_BYTES: usize = 6 * 1024 * 1024;
const GPU_POOL_MAX_TEXTURES: usize = 24;
const MAX_POLL_RESULTS_PER_FRAME: usize = 8;
const RESULT_CHANNEL_CAP: usize = 64;
const MAX_TEXTURE_UPLOADS_PER_FRAME: usize = 2;
const MAX_QUEUE_LEN: usize = 1024;
const TRANSIENT_ERROR_TTL: Duration = Duration::from_secs(2);
const TRANSIENT_ERROR_CAP: usize = 64;
const BLOB_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const BLOB_CACHE_MAX_ENTRIES: usize = 8;
const MAX_BLOB_QUEUE_LEN: usize = 64;
const BLOB_ERROR_TTL: Duration = Duration::from_secs(3);
const BLOB_ERROR_CAP: usize = 32;
const MAX_CONSECUTIVE_ERROR_FAILURES: u8 = 3;
const REV_KEY_CACHE_MAX: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Interactive = 0,
    Visible = 1,
    Prefetch = 2,
}

#[derive(Clone, Debug)]
struct QueuedJob {
    key: DeltaKey,
    priority: Priority,
    enqueued_epoch: u64,
    seq: u64,
}

impl PartialEq for QueuedJob {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}

impl Eq for QueuedJob {}

impl PartialOrd for QueuedJob {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedJob {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Lower Priority discriminant is higher urgency (Interactive < Visible < Prefetch).
        // Within equal priority, process the most recent request first (LIFO).
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

#[derive(Clone, Copy, Debug)]
struct QueuedMeta {
    priority: Priority,
    epoch: u64,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobFetchState {
    Ready(Arc<[u8]>),
    Loading,
    Failed,
    TooLarge,
}

#[derive(Clone, Debug)]
struct BlobFetchJob {
    digest: String,
    max_bytes: u64,
    enqueued_epoch: u64,
}

enum WorkerJob {
    Delta(QueuedJob),
    Blob(BlobFetchJob),
}

#[derive(Default)]
struct QueueState {
    heap: BinaryHeap<QueuedJob>,
    in_flight: HashSet<DeltaKey>,
    queued: HashMap<DeltaKey, QueuedMeta>,
    next_seq: u64,
    blob_queue: VecDeque<BlobFetchJob>,
    blob_in_flight: HashSet<String>,
}

struct SharedQueue {
    state: Mutex<QueueState>,
    cvar: Condvar,
    viewport_epoch: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    interrupts: Mutex<Vec<Option<InterruptHandle>>>,
}

enum BlobReadOutcome {
    Ready(Arc<[u8]>),
    TooLarge { byte_len: u64 },
    Failed,
}

enum WorkerOutcome {
    Delta {
        result: Arc<DeltaResult>,
        cacheable: bool,
    },
    Blob {
        digest: String,
        outcome: BlobReadOutcome,
    },
}

struct LruNode<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// O(1) slab-backed intrusive doubly-linked LRU bounded by entry count and byte footprint.
pub(crate) struct ByteLru<K, V> {
    index: HashMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
}

impl<K: Eq + Hash + Clone, V> ByteLru<K, V> {
    pub(crate) fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            total_bytes: 0,
            max_bytes,
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.index.contains_key(key)
    }

    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some(&idx) = self.index.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(node.bytes)
                    .saturating_add(bytes);
                node.value = value;
                node.bytes = bytes;
            }
            self.move_to_front(idx);
            self.evict_if_needed();
            return;
        }

        let node = LruNode {
            key: key.clone(),
            value,
            bytes,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };

        self.push_front(idx);
        self.index.insert(key, idx);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.evict_if_needed();
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match self.nodes[idx].as_mut() {
            Some(node) => {
                let p = node.prev.take();
                let n = node.next.take();
                (p, n)
            }
            None => return,
        };

        if let Some(p) = prev {
            if let Some(pnode) = self.nodes[p].as_mut() {
                pnode.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(nnode) = self.nodes[n].as_mut() {
                nnode.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(hnode) = self.nodes[h].as_mut() {
                hnode.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn pop_back(&mut self) -> bool {
        let Some(idx) = self.tail else {
            return false;
        };
        self.unlink(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.index.remove(&node.key);
            self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
            self.free.push(idx);
            true
        } else {
            false
        }
    }

    fn evict_if_needed(&mut self) {
        while self.index.len() > 1
            && (self.index.len() > self.max_entries || self.total_bytes > self.max_bytes)
        {
            if !self.pop_back() {
                break;
            }
        }
    }
}

struct TexturePool {
    lru: ByteLru<String, TextureHandle>,
    uploads_this_frame: usize,
}

impl TexturePool {
    fn new() -> Self {
        Self {
            lru: ByteLru::new(GPU_POOL_MAX_BYTES, GPU_POOL_MAX_TEXTURES),
            uploads_this_frame: 0,
        }
    }

    fn begin_frame(&mut self) {
        self.uploads_this_frame = 0;
    }

    fn get_or_upload(
        &mut self,
        ctx: &egui::Context,
        cache_id: &str,
        image: &Arc<ColorImage>,
        deferred_repaint: &mut bool,
    ) -> Option<TextureHandle> {
        if let Some(handle) = self.lru.get(cache_id) {
            return Some(handle.clone());
        }
        if self.uploads_this_frame >= MAX_TEXTURE_UPLOADS_PER_FRAME {
            if !*deferred_repaint {
                *deferred_repaint = true;
                crate::desktop::design::request_data_repaint(ctx);
            }
            return None;
        }
        self.uploads_this_frame += 1;
        let tex_bytes = image.size[0]
            .saturating_mul(image.size[1])
            .saturating_mul(4)
            .max(4);
        let handle = ctx.load_texture(
            cache_id.to_owned(),
            egui::ImageData::Color(Arc::clone(image)),
            TextureOptions::LINEAR,
        );
        self.lru.insert(cache_id.to_owned(), handle.clone(), tex_bytes);
        Some(handle)
    }
}

struct TransientDeltaError {
    retry_after: Instant,
    result: Arc<DeltaResult>,
    failures: u8,
}

#[derive(Clone, Copy)]
struct BlobFailureEntry {
    retry_after: Instant,
    failures: u8,
}

/// High-performance off-thread visual delta computation service with bounded
/// UI-thread CPU result LRU (8 MiB / 128 entries) and budgeted GPU texture pool
/// (6 MiB / 24 textures, max 2 uploads/frame).
pub struct DeltaService {
    ctx: egui::Context,
    shared: Arc<SharedQueue>,
    result_rx: Option<mpsc::Receiver<WorkerOutcome>>,
    cache: ByteLru<DeltaKey, Arc<DeltaResult>>,
    rev_keys: HashMap<u64, DeltaKey>,
    transient_errors: HashMap<DeltaKey, TransientDeltaError>,
    blob_cache: ByteLru<String, Arc<[u8]>>,
    blob_failed: HashMap<String, BlobFailureEntry>,
    blob_too_large: HashMap<String, u64>,
    textures: TexturePool,
    deferred_repaint_requested: bool,
    workers: Vec<JoinHandle<()>>,
}

impl DeltaService {
    pub fn new(root: PathBuf, ctx: egui::Context) -> Self {
        let shared = Arc::new(SharedQueue {
            state: Mutex::new(QueueState::default()),
            cvar: Condvar::new(),
            viewport_epoch: Arc::new(AtomicU64::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
            interrupts: Mutex::new((0..WORKER_COUNT).map(|_| None).collect()),
        });
        let (result_tx, result_rx) = mpsc::sync_channel::<WorkerOutcome>(RESULT_CHANNEL_CAP);

        let mut workers = Vec::with_capacity(WORKER_COUNT);
        for worker_idx in 0..WORKER_COUNT {
            let shared_ref = Arc::clone(&shared);
            let root_ref = root.clone();
            let ctx_ref = ctx.clone();
            let tx_ref = result_tx.clone();
            let spawned = thread::Builder::new()
                .name(format!("delta-worker-{worker_idx}"))
                .spawn(move || worker_loop(worker_idx, shared_ref, root_ref, ctx_ref, tx_ref));
            if let Ok(handle) = spawned {
                workers.push(handle);
            }
        }

        Self {
            ctx,
            shared,
            result_rx: Some(result_rx),
            cache: ByteLru::new(CPU_CACHE_MAX_BYTES, CPU_CACHE_MAX_ENTRIES),
            rev_keys: HashMap::new(),
            transient_errors: HashMap::new(),
            blob_cache: ByteLru::new(BLOB_CACHE_MAX_BYTES, BLOB_CACHE_MAX_ENTRIES),
            blob_failed: HashMap::new(),
            blob_too_large: HashMap::new(),
            textures: TexturePool::new(),
            deferred_repaint_requested: false,
            workers,
        }
    }

    /// Resets per-frame GPU texture upload and repaint-deferral counters.
    pub fn begin_frame(&mut self) {
        self.textures.begin_frame();
        self.deferred_repaint_requested = false;
    }

    /// Drains up to 8 ready results per frame into the UI-thread CPU LRU caches.
    pub fn poll_results(&mut self) {
        let mut drained_keys: Vec<DeltaKey> = Vec::new();
        let mut drained_blobs: Vec<String> = Vec::new();
        let mut drained_count = 0usize;
        let now = Instant::now();

        while drained_count < MAX_POLL_RESULTS_PER_FRAME {
            let outcome = match self.result_rx.as_ref() {
                Some(rx) => match rx.try_recv() {
                    Ok(item) => item,
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
                },
                None => break,
            };
            match outcome {
                WorkerOutcome::Delta { result, cacheable } => {
                    drained_count += 1;
                    let key = result.key.clone();
                    if cacheable {
                        let heap_bytes = result.heap_bytes.max(64);
                        self.transient_errors.remove(&key);
                        self.cache.insert(key.clone(), result, heap_bytes);
                    } else {
                        // Do NOT permanently cache transient I/O / "Store unavailable" errors in LRU.
                        // Retain a tiny bounded short-TTL cooldown entry to avoid 60Hz retry spin loops,
                        // and stop automatic retries once consecutive failures hit the cap.
                        let next_failures = self
                            .transient_errors
                            .get(&key)
                            .map_or(1, |e| e.failures.saturating_add(1));
                        if !self.transient_errors.contains_key(&key)
                            && self.transient_errors.len() >= TRANSIENT_ERROR_CAP
                        {
                            let victim = self
                                .transient_errors
                                .iter()
                                .filter(|(_, e)| {
                                    e.failures < MAX_CONSECUTIVE_ERROR_FAILURES
                                        && e.retry_after <= now
                                })
                                .min_by_key(|(_, e)| e.retry_after)
                                .or_else(|| {
                                    self.transient_errors
                                        .iter()
                                        .min_by_key(|(_, e)| e.retry_after)
                                })
                                .map(|(k, _)| k.clone());
                            if let Some(oldest) = victim {
                                self.transient_errors.remove(&oldest);
                            }
                        }
                        self.transient_errors.insert(
                            key.clone(),
                            TransientDeltaError {
                                retry_after: now + TRANSIENT_ERROR_TTL,
                                result,
                                failures: next_failures,
                            },
                        );
                    }
                    drained_keys.push(key);
                }
                WorkerOutcome::Blob { digest, outcome } => {
                    drained_count += 1;
                    match outcome {
                        BlobReadOutcome::Ready(arc) => {
                            let byte_len = arc.len().max(64);
                            self.blob_failed.remove(&digest);
                            self.blob_too_large.remove(&digest);
                            self.blob_cache.insert(digest.clone(), arc, byte_len);
                        }
                        BlobReadOutcome::TooLarge { byte_len } => {
                            self.blob_failed.remove(&digest);
                            if self.blob_too_large.len() >= BLOB_ERROR_CAP
                                && !self.blob_too_large.contains_key(&digest)
                            {
                                if let Some(victim) = self.blob_too_large.keys().next().cloned() {
                                    self.blob_too_large.remove(&victim);
                                }
                            }
                            self.blob_too_large.insert(digest.clone(), byte_len);
                        }
                        BlobReadOutcome::Failed => {
                            let next_failures = self
                                .blob_failed
                                .get(&digest)
                                .map_or(1, |e| e.failures.saturating_add(1));
                            if !self.blob_failed.contains_key(&digest)
                                && self.blob_failed.len() >= BLOB_ERROR_CAP
                            {
                                let victim = self
                                    .blob_failed
                                    .iter()
                                    .filter(|(_, e)| {
                                        e.failures < MAX_CONSECUTIVE_ERROR_FAILURES
                                            && e.retry_after <= now
                                    })
                                    .min_by_key(|(_, e)| e.retry_after)
                                    .or_else(|| {
                                        self.blob_failed
                                            .iter()
                                            .min_by_key(|(_, e)| e.retry_after)
                                    })
                                    .map(|(k, _)| k.clone());
                                if let Some(oldest) = victim {
                                    self.blob_failed.remove(&oldest);
                                }
                            }
                            self.blob_failed.insert(
                                digest.clone(),
                                BlobFailureEntry {
                                    retry_after: now + BLOB_ERROR_TTL,
                                    failures: next_failures,
                                },
                            );
                        }
                    }
                    drained_blobs.push(digest);
                }
            }
        }

        if !drained_keys.is_empty() || !drained_blobs.is_empty() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for key in drained_keys {
                state.in_flight.remove(&key);
            }
            for digest in drained_blobs {
                state.blob_in_flight.remove(&digest);
            }
        }

        // If we saturated the per-frame drain cap, request one more frame to drain the remainder.
        if drained_count >= MAX_POLL_RESULTS_PER_FRAME && !self.deferred_repaint_requested {
            self.deferred_repaint_requested = true;
            crate::desktop::design::request_data_repaint(&self.ctx);
        }
    }

    /// O(1) UI-thread cache lookup with zero lock contention. Bumps LRU recency on hit.
    pub fn get(&mut self, key: &DeltaKey) -> Option<Arc<DeltaResult>> {
        lookup_cached_delta(&mut self.cache, &self.transient_errors, &self.ctx, key)
    }

    /// Zero-allocation O(1) UI-thread cache lookup keyed by `FileRevision` (reuses an
    /// internal `rev.id -> DeltaKey` cache and verifies path/digests without heap churn).
    pub fn get_for_rev(&mut self, rev: &FileRevision) -> Option<Arc<DeltaResult>> {
        let key = cached_rev_key(&mut self.rev_keys, rev);
        lookup_cached_delta(&mut self.cache, &self.transient_errors, &self.ctx, key)
    }

    /// Enqueues a delta computation at `priority` unless already cached or in-flight.
    pub fn request(&mut self, key: DeltaKey, priority: Priority) {
        enqueue_delta_request(
            &self.shared,
            &self.cache,
            &self.transient_errors,
            &self.ctx,
            Cow::Owned(key),
            priority,
        );
    }

    /// Zero-allocation `request` variant keyed by `FileRevision` when already cached or in-flight.
    pub fn request_for_rev(&mut self, rev: &FileRevision, priority: Priority) {
        let key = cached_rev_key(&mut self.rev_keys, rev);
        enqueue_delta_request(
            &self.shared,
            &self.cache,
            &self.transient_errors,
            &self.ctx,
            Cow::Borrowed(key),
            priority,
        );
    }

    /// Returns a cached `DeltaResult` in O(1), or schedules computation at `priority`.
    pub fn get_or_request(
        &mut self,
        key: DeltaKey,
        priority: Priority,
    ) -> Option<Arc<DeltaResult>> {
        if let Some(hit) = self.get(&key) {
            return Some(hit);
        }
        self.request(key, priority);
        None
    }

    /// Zero-allocation cache lookup (on hit and while in-flight) for `rev`, scheduling
    /// computation at `priority` on miss.
    pub fn get_or_request_for_rev(
        &mut self,
        rev: &FileRevision,
        priority: Priority,
    ) -> Option<Arc<DeltaResult>> {
        let key = cached_rev_key(&mut self.rev_keys, rev);
        if let Some(hit) =
            lookup_cached_delta(&mut self.cache, &self.transient_errors, &self.ctx, key)
        {
            return Some(hit);
        }
        enqueue_delta_request(
            &self.shared,
            &self.cache,
            &self.transient_errors,
            &self.ctx,
            Cow::Borrowed(key),
            priority,
        );
        None
    }

    /// Returns the current fetch state for a `PreviewBytes::Deferred` digest in O(1),
    /// or schedules a non-blocking off-thread SQLite read (bounded by `max_bytes`).
    pub fn get_or_request_blob_state(
        &mut self,
        digest: &str,
        max_bytes: usize,
        ctx: &egui::Context,
    ) -> BlobFetchState {
        if digest.is_empty() {
            return BlobFetchState::Failed;
        }
        if max_bytes == 0 {
            return BlobFetchState::TooLarge;
        }
        if let Some(hit) = self.blob_cache.get(digest) {
            if hit.len() <= max_bytes {
                return BlobFetchState::Ready(Arc::clone(hit));
            }
            return BlobFetchState::TooLarge;
        }
        let max_bytes_u64 = max_bytes as u64;
        if let Some(&actual_len) = self.blob_too_large.get(digest) {
            if actual_len > max_bytes_u64 {
                return BlobFetchState::TooLarge;
            }
        }
        if let Some(&entry) = self.blob_failed.get(digest) {
            if entry.failures >= MAX_CONSECUTIVE_ERROR_FAILURES {
                return BlobFetchState::Failed;
            }
            let now = Instant::now();
            if now < entry.retry_after {
                ctx.request_repaint_after(entry.retry_after.saturating_duration_since(now));
                return BlobFetchState::Failed;
            }
        }
        if self.shared.shutdown.load(Ordering::Acquire) {
            return BlobFetchState::Failed;
        }

        let epoch = self.shared.viewport_epoch.load(Ordering::Acquire);
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.blob_in_flight.contains(digest) {
            if let Some(job) = state.blob_queue.iter_mut().find(|j| j.digest == digest) {
                job.enqueued_epoch = epoch;
                job.max_bytes = job.max_bytes.max(max_bytes_u64);
            }
            return BlobFetchState::Loading;
        }
        if state.blob_queue.len() >= MAX_BLOB_QUEUE_LEN {
            if let Some(evicted) = state.blob_queue.pop_front() {
                state.blob_in_flight.remove(&evicted.digest);
            }
        }
        let owned = digest.to_owned();
        state.blob_in_flight.insert(owned.clone());
        state.blob_queue.push_back(BlobFetchJob {
            digest: owned,
            max_bytes: max_bytes_u64,
            enqueued_epoch: epoch,
        });
        self.shared.cvar.notify_one();
        BlobFetchState::Loading
    }

    /// Clears a cached transient/persistent failure entry and resets its consecutive failure
    /// count for `digest` so the next lookup retries immediately.
    pub fn retry_blob(&mut self, digest: &str) {
        self.blob_failed.remove(digest);
        self.ctx.request_repaint();
    }

    /// Clears a cached transient/persistent error entry and resets its consecutive failure
    /// count for `key` so the next lookup retries immediately.
    #[allow(dead_code)]
    pub fn retry_delta(&mut self, key: &DeltaKey) {
        self.transient_errors.remove(key);
        self.ctx.request_repaint();
    }

    /// Advances the viewport epoch so stale scrolled-past `Visible`, `Prefetch`, and queued
    /// blob jobs are skipped before touching SQLite.
    pub fn bump_viewport_epoch(&self) {
        self.shared.viewport_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Returns a cached GPU texture or uploads it (budgeted at max 2 uploads per frame).
    /// Accepts `&Arc<ColorImage>` to upload with zero pixel-buffer cloning.
    pub fn get_or_upload_texture(
        &mut self,
        ctx: &egui::Context,
        cache_id: &str,
        image: &Arc<ColorImage>,
    ) -> Option<TextureHandle> {
        self.textures.get_or_upload(
            ctx,
            cache_id,
            image,
            &mut self.deferred_repaint_requested,
        )
    }

    /// Signals all workers to stop, drops the bounded result receiver to unblock any
    /// backpressured sends, interrupts active SQLite queries, wakes workers,
    /// and detaches any in-progress worker without blocking the UI thread.
    pub fn shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        // Drop the receiver before waking/joining workers so any worker blocked on
        // bounded `SyncSender::send` receives `SendError` immediately and exits cleanly.
        drop(self.result_rx.take());
        {
            let slots = self
                .shared
                .interrupts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for handle in slots.iter().flatten() {
                handle.interrupt();
            }
        }
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.heap.clear();
            state.queued.clear();
            state.in_flight.clear();
            state.blob_queue.clear();
            state.blob_in_flight.clear();
            self.shared.cvar.notify_all();
        }
        self.rev_keys.clear();
        for handle in self.workers.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            }
            // Otherwise detach cleanly so workspace switches / shutdown never freeze the UI thread;
            // dropping `result_rx` + shutdown flag + SQLite InterruptHandle abort workers immediately.
        }
    }
}

impl Drop for DeltaService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn cached_rev_key<'a>(
    rev_keys: &'a mut HashMap<u64, DeltaKey>,
    rev: &FileRevision,
) -> &'a DeltaKey {
    if rev_keys.len() >= REV_KEY_CACHE_MAX && !rev_keys.contains_key(&rev.id) {
        rev_keys.clear();
    }
    let entry = rev_keys.entry(rev.id).or_insert_with(|| rev.delta_key());
    if !entry.matches_rev(rev) {
        *entry = rev.delta_key();
    }
    entry
}

fn lookup_cached_delta(
    cache: &mut ByteLru<DeltaKey, Arc<DeltaResult>>,
    transient_errors: &HashMap<DeltaKey, TransientDeltaError>,
    ctx: &egui::Context,
    key: &DeltaKey,
) -> Option<Arc<DeltaResult>> {
    if let Some(hit) = cache.get(key) {
        return Some(Arc::clone(hit));
    }
    if let Some(entry) = transient_errors.get(key) {
        if entry.failures >= MAX_CONSECUTIVE_ERROR_FAILURES {
            return Some(Arc::clone(&entry.result));
        }
        let now = Instant::now();
        if now < entry.retry_after {
            ctx.request_repaint_after(entry.retry_after.saturating_duration_since(now));
            return Some(Arc::clone(&entry.result));
        }
    }
    None
}

fn enqueue_delta_request(
    shared: &SharedQueue,
    cache: &ByteLru<DeltaKey, Arc<DeltaResult>>,
    transient_errors: &HashMap<DeltaKey, TransientDeltaError>,
    ctx: &egui::Context,
    key: Cow<'_, DeltaKey>,
    priority: Priority,
) {
    let key_ref: &DeltaKey = &key;
    if cache.contains_key(key_ref) {
        return;
    }
    if let Some(entry) = transient_errors.get(key_ref) {
        if entry.failures >= MAX_CONSECUTIVE_ERROR_FAILURES {
            return;
        }
        let now = Instant::now();
        if now < entry.retry_after {
            ctx.request_repaint_after(entry.retry_after.saturating_duration_since(now));
            return;
        }
    }
    if shared.shutdown.load(Ordering::Acquire) {
        return;
    }

    let epoch = shared.viewport_epoch.load(Ordering::Acquire);
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if state.in_flight.contains(key_ref) {
        // Promote priority or refresh viewport epoch if still sitting in the queue.
        let promote_to = state.queued.get(key_ref).and_then(|meta| {
            let better_priority = priority < meta.priority;
            let refresh_epoch = priority <= meta.priority
                && matches!(priority, Priority::Visible | Priority::Prefetch)
                && epoch > meta.epoch;
            (better_priority || refresh_epoch).then_some(priority.min(meta.priority))
        });
        if let Some(effective_priority) = promote_to {
            let seq = state.next_seq;
            state.next_seq = state.next_seq.wrapping_add(1);
            let owned = key.into_owned();
            state.queued.insert(
                owned.clone(),
                QueuedMeta {
                    priority: effective_priority,
                    epoch,
                    seq,
                },
            );
            // Enforce MAX_QUEUE_LEN even on priority promotion by compacting superseded entries.
            if state.heap.len() >= MAX_QUEUE_LEN {
                compact_queue_heap(&mut state);
            }
            if state.heap.len() < MAX_QUEUE_LEN {
                state.heap.push(QueuedJob {
                    key: owned,
                    priority: effective_priority,
                    enqueued_epoch: epoch,
                    seq,
                });
                shared.cvar.notify_one();
            }
        }
        return;
    }

    if state.heap.len() >= MAX_QUEUE_LEN {
        compact_queue_heap(&mut state);
    }
    if state.heap.len() >= MAX_QUEUE_LEN {
        if priority == Priority::Prefetch || !evict_lower_priority(&mut state, priority) {
            return;
        }
    }

    let seq = state.next_seq;
    state.next_seq = state.next_seq.wrapping_add(1);
    let owned = key.into_owned();
    state.in_flight.insert(owned.clone());
    state.queued.insert(
        owned.clone(),
        QueuedMeta {
            priority,
            epoch,
            seq,
        },
    );
    state.heap.push(QueuedJob {
        key: owned,
        priority,
        enqueued_epoch: epoch,
        seq,
    });
    shared.cvar.notify_one();
}

/// Drops obsolete superseded entries from `state.heap` so heap size matches live `queued` entries.
fn compact_queue_heap(state: &mut QueueState) {
    let mut live = Vec::with_capacity(state.queued.len().min(MAX_QUEUE_LEN));
    for job in state.heap.drain() {
        if state
            .queued
            .get(&job.key)
            .is_some_and(|meta| meta.seq == job.seq)
        {
            live.push(job);
        }
    }
    state.heap = BinaryHeap::from(live);
}

/// Evicts one strictly lower-priority queued job so higher-priority work can enter without
/// exceeding `MAX_QUEUE_LEN`. Returns `true` if a slot was freed.
fn evict_lower_priority(state: &mut QueueState, incoming: Priority) -> bool {
    let victim = state
        .queued
        .iter()
        .filter(|(_, meta)| meta.priority > incoming)
        .max_by(|(_, a), (_, b)| a.priority.cmp(&b.priority).then_with(|| b.seq.cmp(&a.seq)))
        .map(|(k, _)| k.clone());
    let Some(victim_key) = victim else {
        return false;
    };
    state.queued.remove(&victim_key);
    state.in_flight.remove(&victim_key);
    compact_queue_heap(state);
    state.heap.len() < MAX_QUEUE_LEN
}

fn open_readonly_db(root: &Path) -> Result<Connection, rusqlite::Error> {
    let db_path = if root.is_file() {
        root.to_path_buf()
    } else {
        root.join("neural.sqlite")
    };
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(Duration::from_millis(2500));
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON;\n\
         PRAGMA trusted_schema = OFF;\n\
         PRAGMA temp_store = MEMORY;\n\
         PRAGMA cache_size = -2048;\n\
         PRAGMA mmap_size = 0;",
    );
    Ok(conn)
}

/// RAII guard ensuring `key` is always removed from `in_flight` on panic, shutdown,
/// or send failure unless explicitly disarmed after handing off to the UI channel.
struct InFlightGuard {
    shared: Arc<SharedQueue>,
    key: Option<DeltaKey>,
}

impl InFlightGuard {
    fn new(shared: Arc<SharedQueue>, key: DeltaKey) -> Self {
        Self {
            shared,
            key: Some(key),
        }
    }

    fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.in_flight.remove(&key);
            state.queued.remove(&key);
        }
    }
}

/// RAII guard ensuring `digest` is always removed from `blob_in_flight` on panic,
/// shutdown, or send failure unless explicitly disarmed after handing off to the UI channel.
struct BlobInFlightGuard {
    shared: Arc<SharedQueue>,
    digest: Option<String>,
}

impl BlobInFlightGuard {
    fn new(shared: Arc<SharedQueue>, digest: String) -> Self {
        Self {
            shared,
            digest: Some(digest),
        }
    }

    fn disarm(&mut self) {
        self.digest = None;
    }
}

impl Drop for BlobInFlightGuard {
    fn drop(&mut self) {
        if let Some(digest) = self.digest.take() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.blob_in_flight.remove(&digest);
        }
    }
}

fn read_object_bytes_bounded(
    conn: &Connection,
    digest: &str,
    max_bytes: u64,
) -> Result<BlobReadOutcome, rusqlite::Error> {
    let mut stat_stmt = conn.prepare_cached("SELECT length(bytes) FROM objects WHERE digest = ?1")?;
    let len_opt: Option<i64> = stat_stmt.query_row([digest], |r| r.get(0)).optional()?;
    let Some(len_i64) = len_opt else {
        return Ok(BlobReadOutcome::Failed);
    };
    let len = u64::try_from(len_i64).unwrap_or(0);
    if len > max_bytes {
        return Ok(BlobReadOutcome::TooLarge { byte_len: len });
    }
    let mut data_stmt = conn.prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")?;
    let bytes: Option<Vec<u8>> = data_stmt.query_row([digest], |r| r.get(0)).optional()?;
    match bytes {
        Some(buf) => Ok(BlobReadOutcome::Ready(Arc::from(buf))),
        None => Ok(BlobReadOutcome::Failed),
    }
}

struct InterruptSlotGuard {
    shared: Arc<SharedQueue>,
    worker_idx: usize,
}

impl InterruptSlotGuard {
    fn set(&self, handle: Option<InterruptHandle>) {
        let mut slots = self
            .shared
            .interrupts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(slot) = slots.get_mut(self.worker_idx) {
            *slot = handle;
        }
    }
}

impl Drop for InterruptSlotGuard {
    fn drop(&mut self) {
        self.set(None);
    }
}

fn transient_summary(key: &DeltaKey, headline: &str, badge: &str, detail: String) -> DeltaResult {
    let heap_bytes = key.path.len() + key.curr_digest.len() + detail.len() + 192;
    DeltaResult {
        key: key.clone(),
        headline: headline.to_owned(),
        chips: vec![(badge.to_owned(), Color32::from_rgb(160, 166, 172))],
        visual: DeltaVisual::SummaryOnly { detail },
        heap_bytes,
    }
}

fn worker_loop(
    worker_idx: usize,
    shared: Arc<SharedQueue>,
    root: PathBuf,
    ctx: egui::Context,
    tx: mpsc::SyncSender<WorkerOutcome>,
) {
    const WORKER_IDLE_SHRINK_DELAY: Duration = Duration::from_secs(5);
    let mut conn: Option<Connection> = None;
    let mut idle_shrunk = true;
    let mut idle_since: Option<Instant> = None;
    let interrupt_guard = InterruptSlotGuard {
        shared: Arc::clone(&shared),
        worker_idx,
    };

    loop {
        let maybe_work = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }
                if let Some(blob_job) = state.blob_queue.pop_back() {
                    if blob_job.enqueued_epoch < shared.viewport_epoch.load(Ordering::Acquire) {
                        state.blob_in_flight.remove(&blob_job.digest);
                        continue;
                    }
                    idle_since = None;
                    break Some(WorkerJob::Blob(blob_job));
                }
                let Some(candidate) = state.heap.pop() else {
                    if conn.is_some() && !idle_shrunk {
                        let started = *idle_since.get_or_insert_with(Instant::now);
                        let elapsed = started.elapsed();
                        if elapsed >= WORKER_IDLE_SHRINK_DELAY {
                            break None;
                        }
                        let wait_for = WORKER_IDLE_SHRINK_DELAY.saturating_sub(elapsed);
                        let (guard, _) = shared
                            .cvar
                            .wait_timeout(state, wait_for)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state = guard;
                    } else {
                        state = shared
                            .cvar
                            .wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    continue;
                };

                // Skip obsolete heap entries superseded by priority promotion or epoch refresh.
                let is_current = state
                    .queued
                    .get(&candidate.key)
                    .is_some_and(|meta| meta.seq == candidate.seq);
                if !is_current {
                    continue;
                }
                state.queued.remove(&candidate.key);

                // Skip stale scrolled-past Visible and Prefetch jobs before touching SQLite.
                if matches!(candidate.priority, Priority::Visible | Priority::Prefetch)
                    && candidate.enqueued_epoch < shared.viewport_epoch.load(Ordering::Acquire)
                {
                    state.in_flight.remove(&candidate.key);
                    continue;
                }

                idle_since = None;
                break Some(WorkerJob::Delta(candidate));
            }
        };

        let Some(work) = maybe_work else {
            if let Some(db) = conn.as_ref() {
                let _ = db.execute_batch("PRAGMA shrink_memory;");
            }
            idle_shrunk = true;
            idle_since = None;
            continue;
        };

        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }

        if conn.is_none() {
            match open_readonly_db(&root) {
                Ok(opened) => {
                    interrupt_guard.set(Some(opened.get_interrupt_handle()));
                    conn = Some(opened);
                    if shared.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                }
                Err(_) => {
                    interrupt_guard.set(None);
                }
            }
        }
        if conn.is_some() {
            idle_shrunk = false;
        }

        match work {
            WorkerJob::Blob(blob_job) => {
                let mut blob_guard =
                    BlobInFlightGuard::new(Arc::clone(&shared), blob_job.digest.clone());
                let digest_ref = blob_job.digest.as_str();
                let max_bytes = blob_job.max_bytes;
                let outcome = catch_unwind(AssertUnwindSafe(|| match conn.as_ref() {
                    Some(db) => read_object_bytes_bounded(db, digest_ref, max_bytes),
                    None => Ok(BlobReadOutcome::Failed),
                }));
                let read_outcome = match outcome {
                    Ok(Ok(res)) => res,
                    Ok(Err(_sqlite_err)) => {
                        conn = None;
                        interrupt_guard.set(None);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        BlobReadOutcome::Failed
                    }
                    Err(_panic) => {
                        conn = None;
                        interrupt_guard.set(None);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        BlobReadOutcome::Failed
                    }
                };
                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }
                if tx
                    .send(WorkerOutcome::Blob {
                        digest: blob_job.digest,
                        outcome: read_outcome,
                    })
                    .is_err()
                {
                    return;
                }
                blob_guard.disarm();
                crate::desktop::design::request_data_repaint(&ctx);
            }
            WorkerJob::Delta(job) => {
                let mut in_flight_guard =
                    InFlightGuard::new(Arc::clone(&shared), job.key.clone());
                let job_key = job.key.clone();
                let outcome = catch_unwind(AssertUnwindSafe(|| match conn.as_ref() {
                    Some(db) => match compute_delta_checked(db, &job_key) {
                        Ok(res) => Ok((res, true)),
                        Err(err) => Err(err),
                    },
                    None => Ok((
                        transient_summary(
                            &job_key,
                            "Store unavailable",
                            "Unavailable",
                            "Workspace SQLite store is not available yet.".to_owned(),
                        ),
                        false,
                    )),
                }));

                let (result, cacheable) = match outcome {
                    Ok(Ok((res, cacheable))) => (res, cacheable),
                    Ok(Err(sqlite_err)) => {
                        // Reset connection so the worker reconnects cleanly on the next job.
                        conn = None;
                        interrupt_guard.set(None);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        (
                            transient_summary(
                                &job_key,
                                "Store unavailable",
                                "Retry",
                                format!("Temporary SQLite read error (will retry): {sqlite_err}"),
                            ),
                            false,
                        )
                    }
                    Err(_panic) => {
                        conn = None;
                        interrupt_guard.set(None);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        (
                            transient_summary(
                                &job_key,
                                "Delta unavailable",
                                "Recovered",
                                "Visual diff worker recovered from an unexpected error while inspecting this revision."
                                    .to_owned(),
                            ),
                            false,
                        )
                    }
                };

                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }

                if tx
                    .send(WorkerOutcome::Delta {
                        result: Arc::new(result),
                        cacheable,
                    })
                    .is_err()
                {
                    return;
                }
                // Handed off cleanly to the UI channel; `poll_results` will remove `key` from `in_flight`.
                in_flight_guard.disarm();
                // Wake immediately on HW GL for Interactive user clicks; on SW GL coalesce
                // burst completions into a single 4K frame; pace Visible/Prefetch via data repaint.
                if job.priority == Priority::Interactive {
                    if crate::desktop::design::is_software_gl() {
                        ctx.request_repaint_after(Duration::from_millis(50));
                    } else {
                        ctx.request_repaint();
                    }
                } else {
                    crate::desktop::design::request_data_repaint(&ctx);
                }
            }
        }
    }
}
