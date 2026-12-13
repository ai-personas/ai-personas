//! Decode local artifacts on the file worker, never on the UI thread.
use super::*;
use crate::desktop::renderers::{
    self, FileProbe, ProbeConfidence, RenderInput, RenderProfile, RendererGroup, RendererRegistry,
};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Cursor, Read, Seek, Write};
use std::sync::Mutex;
use std::time::SystemTime;

const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ARCHIVE_LIST_ENTRIES: usize = 100_000;
const ARTIFACT_CACHE_MAX_ENTRIES: usize = 32;
const ARTIFACT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArtifactCacheKey {
    /// Immutable content-addressed payload keyed by verified lowercase SHA-256 hex digest
    /// (SQLite `objects.bytes` blobs and verified `Source::Snapshot` payloads).
    ObjectDigest(String),
    /// Regular local filesystem file keyed by `(canonical_path, mtime, size)`.
    FileStat {
        canonical_path: PathBuf,
        modified: SystemTime,
        size: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedSnapshotStat {
    canonical_path: PathBuf,
    modified: SystemTime,
    size: u64,
    sha256: String,
}

#[derive(Default)]
struct ArtifactBlobCache {
    entries: VecDeque<(ArtifactCacheKey, Arc<[u8]>)>,
    total_bytes: usize,
    verified_snapshots: VecDeque<VerifiedSnapshotStat>,
}

impl ArtifactBlobCache {
    fn get(&mut self, key: &ArtifactCacheKey) -> Option<Arc<[u8]>> {
        let rev_pos = self.entries.iter().rev().position(|(k, _)| k == key)?;
        let pos = self.entries.len() - 1 - rev_pos;
        if pos + 1 == self.entries.len() {
            return Some(Arc::clone(&self.entries[pos].1));
        }
        let entry = self.entries.remove(pos)?;
        let shared = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(shared)
    }

    fn insert(&mut self, key: ArtifactCacheKey, bytes: Arc<[u8]>) {
        let byte_len = bytes.len();
        if byte_len > ARTIFACT_CACHE_MAX_BYTES || ARTIFACT_CACHE_MAX_ENTRIES == 0 {
            return;
        }
        if let Some(rev_pos) = self.entries.iter().rev().position(|(k, _)| k == &key) {
            let pos = self.entries.len() - 1 - rev_pos;
            if let Some((_, old)) = self.entries.remove(pos) {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= ARTIFACT_CACHE_MAX_ENTRIES
                || self.total_bytes.saturating_add(byte_len) > ARTIFACT_CACHE_MAX_BYTES)
        {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.entries.push_back((key, bytes));
    }

    fn intern_digest(&mut self, lowercase_sha256: String, bytes: Vec<u8>) -> Arc<[u8]> {
        let key = ArtifactCacheKey::ObjectDigest(lowercase_sha256);
        if let Some(existing) = self.get(&key) {
            if existing.len() == bytes.len() {
                return existing;
            }
        }
        let shared: Arc<[u8]> = Arc::from(bytes);
        self.insert(key, Arc::clone(&shared));
        shared
    }

    fn get_verified_snapshot(
        &mut self,
        canonical_path: &Path,
        modified: SystemTime,
        size: u64,
        lowercase_sha256: &str,
    ) -> Option<Arc<[u8]>> {
        let rev_pos = self.verified_snapshots.iter().rev().position(|s| {
            s.size == size
                && s.modified == modified
                && s.sha256 == lowercase_sha256
                && s.canonical_path == canonical_path
        })?;
        let pos = self.verified_snapshots.len() - 1 - rev_pos;
        if pos + 1 < self.verified_snapshots.len() {
            if let Some(stat) = self.verified_snapshots.remove(pos) {
                self.verified_snapshots.push_back(stat);
            }
        }
        let key = ArtifactCacheKey::ObjectDigest(lowercase_sha256.to_owned());
        let shared = self.get(&key)?;
        (shared.len() as u64 == size).then_some(shared)
    }

    fn mark_verified_snapshot(&mut self, stat: VerifiedSnapshotStat) {
        if let Some(rev_pos) = self.verified_snapshots.iter().rev().position(|s| s == &stat) {
            let pos = self.verified_snapshots.len() - 1 - rev_pos;
            if pos + 1 < self.verified_snapshots.len() {
                if let Some(existing) = self.verified_snapshots.remove(pos) {
                    self.verified_snapshots.push_back(existing);
                }
            }
            return;
        }
        while self.verified_snapshots.len() >= ARTIFACT_CACHE_MAX_ENTRIES {
            self.verified_snapshots.pop_front();
        }
        self.verified_snapshots.push_back(stat);
    }
}

static ARTIFACT_BLOB_CACHE: OnceLock<Mutex<ArtifactBlobCache>> = OnceLock::new();

fn with_artifact_cache<R>(f: impl FnOnce(&mut ArtifactBlobCache) -> R) -> R {
    let mutex = ARTIFACT_BLOB_CACHE.get_or_init(|| Mutex::new(ArtifactBlobCache::default()));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn canonicalize_cache_path(path: &Path) -> Option<PathBuf> {
    ai_personas::platform::canonicalize(path)
        .or_else(|_| std::fs::canonicalize(path))
        .ok()
}

fn file_cache_key(path: &Path, meta: &std::fs::Metadata) -> Option<ArtifactCacheKey> {
    let modified = meta.modified().ok()?;
    let canonical_path = canonicalize_cache_path(path)?;
    Some(ArtifactCacheKey::FileStat {
        canonical_path,
        modified,
        size: meta.len(),
    })
}

fn file_stat_unchanged(file: &File, expected_modified: SystemTime, expected_size: u64) -> bool {
    file.metadata().ok().is_some_and(|after| {
        after.len() == expected_size && after.modified().ok() == Some(expected_modified)
    })
}

fn normalize_sha256_digest(digest: &str) -> Option<String> {
    let bare = digest.strip_prefix("object:").unwrap_or(digest).trim();
    if bare.len() != 64 || !bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(bare.to_ascii_lowercase())
}

fn decompress_zstd_slice_capped(compressed: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let mut decoder = zstd::stream::Decoder::new(Cursor::new(compressed))
        .map_err(|e| format!("Could not initialize Zstandard decoder: {e}"))?;
    read_capped(&mut decoder, limit)
}

fn decode_verified_sqlite_object_bytes(
    raw: Vec<u8>,
    expected_digest: &str,
) -> Result<Vec<u8>, String> {
    if sha256_hex(&raw) == expected_digest {
        return Ok(raw);
    }
    // Support transparent Zstandard compression in `neural.sqlite` `objects.bytes`
    // (either a raw Zstandard frame or a short magic envelope header followed by a frame).
    let header_window = &raw[..raw.len().min(28)];
    if let Some(frame_offset) = header_window
        .windows(4)
        .position(|w| w == ZSTD_FRAME_MAGIC)
    {
        if let Ok(decompressed) =
            decompress_zstd_slice_capped(&raw[frame_offset..], MAX_DECODE_BYTES)
        {
            if sha256_hex(&decompressed) == expected_digest {
                return Ok(decompressed);
            }
        }
    }
    Err("Retained object digest mismatch.".into())
}

/// Read an immutable content-addressed `objects.bytes` payload from SQLite by SHA-256
/// digest (or `object:<sha256>` reference), using `prepare_cached`, transparent Zstandard
/// decompression, SHA-256 verification, and the bounded 32-entry / 32 MiB LRU cache.
#[allow(dead_code)]
pub(crate) fn read_sqlite_object_shared(
    db: &rusqlite::Connection,
    digest: &str,
) -> Result<Arc<[u8]>, String> {
    let normalized = normalize_sha256_digest(digest)
        .ok_or_else(|| format!("Invalid SQLite object digest: {digest}"))?;
    let key = ArtifactCacheKey::ObjectDigest(normalized.clone());
    if let Some(cached) = with_artifact_cache(|cache| cache.get(&key)) {
        let mut exists_stmt = db
            .prepare_cached("SELECT 1 FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        if exists_stmt
            .exists([normalized.as_str()])
            .map_err(|e| e.to_string())?
        {
            return Ok(cached);
        }
    }
    let raw_len: i64 = {
        let mut len_stmt = db
            .prepare_cached("SELECT length(bytes) FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        len_stmt
            .query_row([normalized.as_str()], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Missing retained object: object:{normalized}"))?
    };
    let raw_len_u64 =
        u64::try_from(raw_len).map_err(|_| "Invalid negative SQLite object size.".to_owned())?;
    if raw_len_u64 > MAX_DECODE_BYTES {
        return Err(format!(
            "File ({}) exceeds the {} preview memory limit.",
            size_label(raw_len_u64),
            size_label(MAX_DECODE_BYTES)
        ));
    }
    let raw: Vec<u8> = {
        let mut blob_stmt = db
            .prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        blob_stmt
            .query_row([normalized.as_str()], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Missing retained object: object:{normalized}"))?
    };
    let decoded = decode_verified_sqlite_object_bytes(raw, &normalized)?;
    Ok(with_artifact_cache(|cache| {
        cache.intern_digest(normalized, decoded)
    }))
}

#[allow(dead_code)]
pub(crate) fn read_sqlite_object(
    db: &rusqlite::Connection,
    digest: &str,
) -> Result<Vec<u8>, String> {
    Ok(read_sqlite_object_shared(db, digest)?.as_ref().to_vec())
}

fn open_regular_local_file(
    path: &Path,
    not_regular_msg: &'static str,
) -> Result<(File, std::fs::Metadata), String> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| e.to_string())?
    };
    #[cfg(not(unix))]
    let file = File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(not_regular_msg.into());
    }
    Ok((file, meta))
}

#[allow(dead_code)]
pub(crate) fn read_file_shared(path: &Path) -> Result<Arc<[u8]>, String> {
    let (mut file, meta) = open_regular_local_file(path, "This path is not a regular file.")?;
    if meta.len() > MAX_DECODE_BYTES {
        return Err(format!(
            "File ({}) exceeds the {} preview memory limit.",
            size_label(meta.len()),
            size_label(MAX_DECODE_BYTES)
        ));
    }
    let cache_key = file_cache_key(path, &meta);
    if let Some(ref key) = cache_key {
        if let Some(cached) = with_artifact_cache(|cache| cache.get(key)) {
            return Ok(cached);
        }
    }
    let bytes = read_capped_with_hint(&mut file, MAX_DECODE_BYTES, Some(meta.len()))?;
    let shared: Arc<[u8]> = Arc::from(bytes);
    if shared.len() <= ARTIFACT_CACHE_MAX_BYTES {
        if let Some(ArtifactCacheKey::FileStat {
            canonical_path,
            modified,
            size,
        }) = cache_key
        {
            if shared.len() as u64 == size && file_stat_unchanged(&file, modified, size) {
                with_artifact_cache(|cache| {
                    cache.insert(
                        ArtifactCacheKey::FileStat {
                            canonical_path,
                            modified,
                            size,
                        },
                        Arc::clone(&shared),
                    );
                });
            }
        }
    }
    Ok(shared)
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let (mut file, meta) = open_regular_local_file(path, "This path is not a regular file.")?;
    if meta.len() > MAX_DECODE_BYTES {
        return Err(format!(
            "File ({}) exceeds the {} preview memory limit.",
            size_label(meta.len()),
            size_label(MAX_DECODE_BYTES)
        ));
    }
    let cache_key = file_cache_key(path, &meta);
    if let Some(ref key) = cache_key {
        if let Some(cached) = with_artifact_cache(|cache| cache.get(key)) {
            return Ok(cached.as_ref().to_vec());
        }
    }
    let bytes = read_capped_with_hint(&mut file, MAX_DECODE_BYTES, Some(meta.len()))?;
    if bytes.len() <= ARTIFACT_CACHE_MAX_BYTES {
        if let Some(ArtifactCacheKey::FileStat {
            canonical_path,
            modified,
            size,
        }) = cache_key
        {
            if bytes.len() as u64 == size && file_stat_unchanged(&file, modified, size) {
                let shared: Arc<[u8]> = Arc::from(bytes.as_slice());
                with_artifact_cache(|cache| {
                    cache.insert(
                        ArtifactCacheKey::FileStat {
                            canonical_path,
                            modified,
                            size,
                        },
                        shared,
                    );
                });
            }
        }
    }
    Ok(bytes)
}

fn read_capped_with_hint(
    reader: &mut impl Read,
    limit: u64,
    size_hint: Option<u64>,
) -> Result<Vec<u8>, String> {
    let reserve = size_hint
        .unwrap_or(0)
        .min(limit)
        .min(ARTIFACT_CACHE_MAX_BYTES as u64) as usize;
    let mut bytes = Vec::with_capacity(reserve);
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "File exceeds the {} preview memory limit.",
            size_label(limit)
        ));
    }
    Ok(bytes)
}

fn read_capped(reader: &mut impl Read, limit: u64) -> Result<Vec<u8>, String> {
    read_capped_with_hint(reader, limit, None)
}

#[allow(dead_code)]
fn read_all(reader: &mut impl Read) -> Result<Vec<u8>, String> {
    read_capped(reader, MAX_DECODE_BYTES)
}

struct OpenedInput {
    file: File,
    len: u64,
    cached: Option<Arc<[u8]>>,
    cache_key: Option<ArtifactCacheKey>,
}

impl OpenedInput {
    fn prefix(&self) -> Result<Cow<'_, [u8]>, String> {
        match &self.cached {
            Some(bytes) => Ok(Cow::Borrowed(&bytes[..bytes.len().min(8192)])),
            None => Ok(Cow::Owned(input::read_at(&self.file, 0, 8192)?)),
        }
    }

    fn load_shared_capped(&mut self, limit: u64) -> Result<Arc<[u8]>, String> {
        if let Some(ref shared) = self.cached {
            if shared.len() as u64 > limit {
                return Err(format!(
                    "File exceeds the {} preview memory limit.",
                    size_label(limit)
                ));
            }
            return Ok(Arc::clone(shared));
        }
        self.file.rewind().map_err(|e| e.to_string())?;
        let bytes = read_capped_with_hint(&mut self.file, limit, Some(self.len))?;
        let shared: Arc<[u8]> = Arc::from(bytes);
        if shared.len() <= ARTIFACT_CACHE_MAX_BYTES && shared.len() as u64 == self.len {
            match &self.cache_key {
                Some(ArtifactCacheKey::FileStat {
                    canonical_path,
                    modified,
                    size,
                }) => {
                    if *size == self.len && file_stat_unchanged(&self.file, *modified, *size) {
                        let key = ArtifactCacheKey::FileStat {
                            canonical_path: canonical_path.clone(),
                            modified: *modified,
                            size: *size,
                        };
                        with_artifact_cache(|cache| cache.insert(key, Arc::clone(&shared)));
                    }
                }
                Some(ArtifactCacheKey::ObjectDigest(digest)) => {
                    let key = ArtifactCacheKey::ObjectDigest(digest.clone());
                    with_artifact_cache(|cache| cache.insert(key, Arc::clone(&shared)));
                }
                None => {}
            }
            self.cached = Some(Arc::clone(&shared));
        }
        Ok(shared)
    }
}

fn svg(source: &Source, bytes: &[u8], maximum_upscale: f32) -> Result<Body, String> {
    let resources = match source {
        Source::File(path) => path.parent(),
        _ => None,
    };
    let preview = ai_personas::vector_preview::render(bytes, maximum_upscale, resources)?;
    let pixmap = preview.pixels;
    let (width, height) = (pixmap.width(), pixmap.height());
    Ok(Body::Image(
        egui::ColorImage::from_rgba_premultiplied([width as usize, height as usize], pixmap.data()),
        format!("SVG preview · {width} × {height} px"),
    ))
}

pub(super) fn native_drawing(
    source: &Source,
    cancel: &native_preview::Cancellation,
) -> Result<Decoded, String> {
    if cancel.is_cancelled() {
        return Err("Preview request cancelled.".into());
    }
    // Small physical drawing dimensions must not cap the readable page resolution.
    // Reuse the SVG renderer; the derived page still has a 2400-pixel longest side.
    let bytes = source.shared_bytes(cancel)?;
    let body = svg(source, bytes.as_ref(), f32::INFINITY)?;
    if cancel.is_cancelled() {
        return Err("Preview request cancelled.".into());
    }
    Ok(Decoded {
        body,
        note: String::new(),
        meta: None,
    })
}

impl Source {
    pub(super) fn name(&self) -> String {
        match self {
            Self::File(p) | Self::Snapshot { path: p, .. } => p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Self::Member { name, .. } => name.clone(),
        }
    }
    pub(super) fn label(&self) -> String {
        match self {
            Self::File(p) => p.display().to_string(),
            Self::Snapshot { .. } => format!("Recorded: {}", self.name()),
            Self::Member {
                container, name, ..
            } => format!("{} / {name}", container.label()),
        }
    }

    fn open_input_cached(
        &self,
        cancel: &native_preview::Cancellation,
    ) -> Result<OpenedInput, String> {
        if cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        match self {
            Self::File(path) => {
                let file =
                    ai_personas::platform::open_nonblocking_read(path).map_err(|e| e.to_string())?;
                let meta = file.metadata().map_err(|e| e.to_string())?;
                if !meta.is_file() {
                    return Err("Select a regular file.".into());
                }
                let len = meta.len();
                let cache_key = file_cache_key(path, &meta);
                let cached = cache_key.as_ref().and_then(|key| {
                    with_artifact_cache(|cache| cache.get(key))
                        .filter(|arc| arc.len() as u64 == len)
                });
                Ok(OpenedInput {
                    file,
                    len,
                    cached,
                    cache_key,
                })
            }
            Self::Snapshot { path, sha256, .. } => {
                let mut file =
                    ai_personas::platform::open_nonblocking_read(path).map_err(|e| e.to_string())?;
                let meta = file.metadata().map_err(|e| e.to_string())?;
                if !meta.is_file() {
                    return Err("Select a regular file.".into());
                }
                let expected = sha256.to_ascii_lowercase();
                let stat_info = meta.modified().ok().and_then(|modified| {
                    canonicalize_cache_path(path)
                        .map(|canonical_path| (canonical_path, modified, meta.len()))
                });
                if let Some((ref canonical_path, modified, size)) = stat_info {
                    if let Some(cached) = with_artifact_cache(|cache| {
                        cache.get_verified_snapshot(canonical_path, modified, size, &expected)
                    }) {
                        return Ok(OpenedInput {
                            file,
                            len: size,
                            cached: Some(cached),
                            cache_key: Some(ArtifactCacheKey::ObjectDigest(expected)),
                        });
                    }
                }
                let mut hash = Sha256::new();
                if meta.len() <= ARTIFACT_CACHE_MAX_BYTES as u64 {
                    let hint = (meta.len() as usize).min(ARTIFACT_CACHE_MAX_BYTES);
                    let mut buf = Vec::with_capacity(hint);
                    let mut chunk = [0u8; 64 * 1024];
                    let mut exceeded_cache = false;
                    loop {
                        if cancel.is_cancelled() {
                            return Err("Preview cancelled.".into());
                        }
                        let n = file.read(&mut chunk).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        hash.update(&chunk[..n]);
                        if !exceeded_cache {
                            if buf.len().saturating_add(n) <= ARTIFACT_CACHE_MAX_BYTES {
                                buf.extend_from_slice(&chunk[..n]);
                            } else {
                                exceeded_cache = true;
                                buf.clear();
                                buf.shrink_to_fit();
                            }
                        }
                    }
                    if hex::encode(hash.finalize()) != expected {
                        return Err(
                            "The recorded file changed after export. Refresh the recorded files."
                                .into(),
                        );
                    }
                    file.rewind().map_err(|e| e.to_string())?;
                    if !exceeded_cache {
                        let actual_len = buf.len() as u64;
                        let shared = with_artifact_cache(|cache| {
                            let arc = cache.intern_digest(expected.clone(), buf);
                            if let Some((canonical_path, modified, size)) = stat_info {
                                if actual_len == size && file_stat_unchanged(&file, modified, size)
                                {
                                    cache.mark_verified_snapshot(VerifiedSnapshotStat {
                                        canonical_path,
                                        modified,
                                        size,
                                        sha256: expected.clone(),
                                    });
                                }
                            }
                            arc
                        });
                        return Ok(OpenedInput {
                            file,
                            len: actual_len,
                            cached: Some(shared),
                            cache_key: Some(ArtifactCacheKey::ObjectDigest(expected)),
                        });
                    }
                    let actual_len = file.metadata().map_err(|e| e.to_string())?.len();
                    return Ok(OpenedInput {
                        file,
                        len: actual_len,
                        cached: None,
                        cache_key: None,
                    });
                }
                input::copy(&mut file, &mut hash, cancel)?;
                if hex::encode(hash.finalize()) != expected {
                    return Err(
                        "The recorded file changed after export. Refresh the recorded files."
                            .into(),
                    );
                }
                file.rewind().map_err(|e| e.to_string())?;
                let actual_len = file.metadata().map_err(|e| e.to_string())?.len();
                Ok(OpenedInput {
                    file,
                    len: actual_len,
                    cached: None,
                    cache_key: None,
                })
            }
            Self::Member { .. } => {
                let file = self.open_input(cancel)?;
                let len = file.metadata().map_err(|e| e.to_string())?.len();
                Ok(OpenedInput {
                    file,
                    len,
                    cached: None,
                    cache_key: None,
                })
            }
        }
    }

    fn shared_bytes(&self, cancel: &native_preview::Cancellation) -> Result<Arc<[u8]>, String> {
        let mut opened = self.open_input_cached(cancel)?;
        if opened.len > MAX_DECODE_BYTES {
            return Err(format!(
                "File ({}) exceeds the {} preview memory limit.",
                size_label(opened.len),
                size_label(MAX_DECODE_BYTES)
            ));
        }
        opened.load_shared_capped(MAX_DECODE_BYTES)
    }

    #[allow(dead_code)]
    pub(super) fn bytes(&self, cancel: &native_preview::Cancellation) -> Result<Vec<u8>, String> {
        let mut opened = self.open_input_cached(cancel)?;
        if opened.len > MAX_DECODE_BYTES {
            return Err(format!(
                "File ({}) exceeds the {} preview memory limit.",
                size_label(opened.len),
                size_label(MAX_DECODE_BYTES)
            ));
        }
        if opened.cached.is_some() || opened.len <= ARTIFACT_CACHE_MAX_BYTES as u64 {
            return Ok(opened.load_shared_capped(MAX_DECODE_BYTES)?.as_ref().to_vec());
        }
        opened.file.rewind().map_err(|e| e.to_string())?;
        read_capped_with_hint(&mut opened.file, MAX_DECODE_BYTES, Some(opened.len))
    }

    fn companion(&self, cancel: &native_preview::Cancellation) -> Option<Self> {
        match self {
            Self::File(p) => {
                for extension in ["stl", "glb", "obj", "3mf"] {
                    let candidate = p.with_extension(extension);
                    if candidate.is_file() {
                        return Some(Self::File(candidate));
                    }
                }
            }
            Self::Member {
                container,
                format,
                name,
                ..
            } => {
                let mut opened = container.open_input_cached(cancel).ok()?;
                let entries = format.entries(&mut opened.file, cancel).ok()?;
                for extension in ["stl", "glb", "obj", "3mf"] {
                    let candidate_name = Path::new(name)
                        .with_extension(extension)
                        .to_string_lossy()
                        .into_owned();
                    if let Some(entry) = entries
                        .iter()
                        .find(|entry| entry.name == candidate_name && entry.note.is_none())
                    {
                        return Some(Self::Member {
                            container: container.clone(),
                            format: *format,
                            name: candidate_name,
                            index: entry.index,
                        });
                    }
                }
            }
            _ => {}
        }
        None
    }
}

impl ArchiveFormat {
    pub(super) fn for_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        if [".zip", ".whl", ".jar"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        {
            return Some(Self::Zip);
        }
        if [
            ".tar",
            ".tar.gz",
            ".tgz",
            ".tar.bz2",
            ".tbz",
            ".tbz2",
            ".tar.xz",
            ".txz",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
        {
            return Some(Self::Tar);
        }
        [
            "7z", "rar", "iso", "ar", "deb", "cpio", "cab", "gz", "bz2", "xz", "lz", "lzma",
            "lzh", "xar",
        ]
        .contains(&extension(Path::new(&name)).as_str())
        .then_some(Self::System)
    }

    fn entries(
        &self,
        file: &mut File,
        cancel: &native_preview::Cancellation,
    ) -> Result<Vec<ArchiveEntry>, String> {
        file.rewind().map_err(|e| e.to_string())?;
        let mut entries = match self {
            Self::Zip => {
                let mut zip = ai_personas::neural::issued_zip::file_directory(file)
                    .map_err(|e| e.to_string())?;
                let entry_count = zip.len();
                if entry_count > MAX_ARCHIVE_LIST_ENTRIES {
                    return Err(format!(
                        "Archive has {entry_count} entries, exceeding the {MAX_ARCHIVE_LIST_ENTRIES} preview entry limit."
                    ));
                }
                let mut entries = Vec::new();
                for index in 0..entry_count {
                    if cancel.is_cancelled() {
                        return Err("Preview request cancelled.".into());
                    }
                    let f = zip.by_index_raw(index).map_err(|e| e.to_string())?;
                    if !f.is_dir() {
                        let regular = f.is_file()
                            && matches!(f.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000);
                        entries.push(ArchiveEntry {
                            index,
                            name: f.name().into(),
                            size: f.size(),
                            note: (!regular).then(|| "Link or special entry".into()),
                        });
                    }
                }
                entries
            }
            Self::Tar | Self::System => {
                serde_json::from_reader(native_preview::archive(file, *self, None, cancel)?)
                    .map_err(|e| format!("Could not read the archive directory: {e}"))?
            }
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.index.cmp(&b.index)));
        Ok(entries)
    }
}

pub(super) fn scan(root: &Path, show_hidden: bool) -> Result<Catalog, String> {
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut folders = vec![root.clone()];
    let mut issues = 0;
    while let Some(dir) = folders.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(d) => d,
            Err(_) => {
                issues += 1;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                issues += 1;
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !show_hidden
                && (name.starts_with('.')
                    || matches!(name.as_ref(), "__pycache__" | "node_modules"))
            {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                issues += 1;
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() || (kind.is_symlink() && path.is_file()) {
                let Ok(meta) = std::fs::metadata(&path) else {
                    issues += 1;
                    continue;
                };
                files.push(Entry {
                    path: path.strip_prefix(&root).unwrap_or(&path).into(),
                    size: meta.len(),
                    source: Source::File(path),
                    details: None,
                    citation_message: None,
                });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let note = if issues > 0 {
        format!("{issues} folders or files could not be read.")
    } else {
        "Files in this runtime’s working folder; shared across its tasks.".into()
    };
    Ok(Catalog { files, note })
}

pub(super) fn recorded(source: super::super::helpers::ResultFiles) -> Result<Catalog, String> {
    use super::super::journal::{decode, digest, require};
    let directory = Arc::new(
        tempfile::Builder::new()
            .prefix("personas-preview-")
            .tempdir()
            .map_err(|e| e.to_string())?,
    );
    let root = directory.path().join("files");
    let exported = source.export(&root)?;
    let note = "Exact delivered and cited files from replies, with source information. A citation is not a formal release or task completion.";
    if exported["status"] == "no_exportable_files" {
        return Ok(Catalog {
            files: vec![],
            note: note.into(),
        });
    }
    require(
        exported["status"] == "exported" && exported["inference_performed"] == false,
        "The runtime did not return a recorded-file export.",
    )?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let manifest = exported["files"]
        .as_array()
        .ok_or("Exported file metadata is missing.")?;
    let mut parsed_records: HashMap<PathBuf, serde_json::Value> = HashMap::new();
    let mut read_record = |path: &Path| -> Result<serde_json::Value, String> {
        if let Some(cached) = parsed_records.get(path) {
            return Ok(cached.clone());
        }
        let entry = manifest
            .iter()
            .find(|entry| entry["path"].as_str().is_some_and(|p| Path::new(p) == path))
            .ok_or("The preview source record is missing from its export.")?;
        let bytes = read_file_shared(path)?;
        require(
            entry["sha256"] == digest(&bytes)
                && entry["bytes"].as_u64() == Some(bytes.len() as u64),
            "The preview source record changed after export.",
        )?;
        let value = decode(&bytes)?;
        parsed_records.insert(path.to_path_buf(), value.clone());
        Ok(value)
    };
    let context = read_record(&root.join("export-context.json"))?;
    let mut files = Vec::new();
    for entry in manifest {
        let path = PathBuf::from(
            entry["path"]
                .as_str()
                .ok_or("Exported file path is missing.")?,
        );
        let relative = path
            .strip_prefix(&root)
            .map_err(|_| "Exported file is outside the preview folder.")?;
        require(
            relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Exported file path is not relative to its preview folder.",
        )?;
        let Some(content) = path
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "content"))
        else {
            continue;
        };
        let group = content
            .parent()
            .ok_or("The recorded file has no source group.")?;
        let is_delivery = relative.components().next().is_some_and(|part| {
            part.as_os_str().to_string_lossy().starts_with("delivery-")
        });
        let source = if is_delivery {
            let receipt = read_record(
                &group
                    .parent()
                    .ok_or("The delivery has no receipt folder.")?
                    .join("receipt.json"),
            )?;
            serde_json::json!({"delivery_receipt":receipt["receipt"],"actor":receipt["body"]["actor"],"release":receipt["body"]["release"]})
        } else {
            read_record(&group.join("source.json"))?
        };
        let history = source["kind"] == "requested_cited_history_export";
        let qualifications = read_record(&if history {
            path.clone()
        } else {
            group.join("qualified-bundle.json")
        })?;
        let sha256 = entry["sha256"]
            .as_str()
            .ok_or("The recorded file digest is missing.")?
            .to_owned();
        let size = entry["bytes"]
            .as_u64()
            .ok_or("The recorded file size is missing.")?;
        let label = if is_delivery {
            "Delivery"
        } else {
            source["citation_message"]["sender_label"]
                .as_str()
                .unwrap_or("Reply")
        }
        .split('/')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" · ");
        let name = path
            .file_name()
            .ok_or("The recorded filename is missing.")?
            .to_string_lossy();
        let display = PathBuf::from(format!("{}. {label} — {name}", files.len() + 1));
        let details = serde_json::to_string_pretty(&serde_json::json!({
            "source": source, "qualifications": qualifications, "export_context": context,
            "content_sha256": sha256, "content_bytes": size,
        }))
        .map_err(|e| e.to_string())?;
        files.push(Entry {
            path: display,
            size,
            source: Source::Snapshot {
                path,
                sha256,
                _directory: directory.clone(),
            },
            details: Some(details),
            citation_message: source["citation_message"]["id"].as_str().map(str::to_owned),
        });
    }
    Ok(Catalog {
        files,
        note: note.into(),
    })
}

fn build_meta(
    source: &Source,
    name: &str,
    prefix: &[u8],
    len: u64,
    format_id: &str,
) -> FileMeta {
    let (mut encoding, mut line_ending) = formats::detect_encoding(prefix);
    let mut is_text = formats::looks_text(prefix);
    let mut probe = match source {
        Source::File(path) | Source::Snapshot { path, .. } => {
            renderers::probe_file(path, name, None).unwrap_or_else(|_| {
                let mut p = renderers::probe_bytes(name, prefix, None);
                p.size = len;
                p
            })
        }
        Source::Member { .. } => {
            let mut p = renderers::probe_bytes(name, prefix, None);
            p.size = len;
            p
        }
    };
    probe.size = len;
    if is_text {
        probe.is_text = true;
        probe.encoding = encoding;
        if !line_ending.is_empty() {
            probe.line_ending = line_ending;
        }
    } else if probe.is_text {
        // Preserve probe's Latin-1 / Windows-1252 text classification instead of clobbering it.
        is_text = true;
        encoding = probe.encoding;
        if probe.line_ending != "—" {
            line_ending = probe.line_ending;
        }
    } else {
        probe.encoding = encoding;
        if !line_ending.is_empty() {
            probe.line_ending = line_ending;
        }
    }
    let probe_is_fallback = matches!(
        probe.confidence,
        ProbeConfidence::TextFallback | ProbeConfidence::BinaryFallback
    ) || probe.format_id.is_empty()
        || matches!(probe.format_id.as_str(), "text" | "binary" | "unknown");
    let is_generic_binary_pres = |pres: renderers::FormatPresentation| {
        pres.tag == "BIN" && pres.display_name == "Binary Data"
    };
    if !format_id.is_empty()
        && probe.format_id != format_id
        && (probe_is_fallback
            || (!formats::generic(format_id)
                && probe.format_id == "json"
                && matches!(format_id, "ipynb" | "gbrjob" | "kicad_pro")))
    {
        let canonical = match format_id {
            "gbr" => "gerber",
            "drl" => "excellon",
            "mmd" => "mermaid",
            "gv" => "dot",
            "patch" => "diff",
            "xlam" => "xlsx",
            "cir" | "sp" | "ckt" => "spice",
            other => other,
        };
        probe.format_id = canonical.to_owned();
        let refined = renderers::probe::presentation_for_format(&probe.format_id);
        if is_generic_binary_pres(refined) && probe.is_text {
            // Keep a clean text presentation instead of mislabeling custom text
            // formats (e.g. `.typ`, `.adoc`, `.org`) as `BIN / Binary Data`.
            if is_generic_binary_pres(probe.presentation) {
                probe.presentation = renderers::probe::presentation_for_format("txt");
            }
        } else {
            probe.presentation = refined;
        }
    }
    if probe_is_fallback && probe.is_text && is_generic_binary_pres(probe.presentation) {
        probe.presentation = renderers::probe::presentation_for_format("txt");
    }
    let offers = RendererRegistry::standard().match_all(&probe, RenderProfile::FullDesk);
    let provenance = match source {
        Source::File(_) => "Local file".to_owned(),
        Source::Snapshot { sha256, .. } => {
            format!("Verified snapshot · {}", &sha256[..sha256.len().min(8)])
        }
        Source::Member { format, .. } => match format {
            ArchiveFormat::Zip => "ZIP member".to_owned(),
            ArchiveFormat::Tar => "TAR member".to_owned(),
            ArchiveFormat::System => "Archive member".to_owned(),
        },
    };
    let converter_label = native_preview::route(format_id).map(|r| r.label.to_owned());
    FileMeta {
        size: len,
        format_id: format_id.to_owned(),
        encoding,
        line_ending,
        is_text,
        provenance,
        probe,
        offers,
        converter_label,
    }
}

fn build_render_input(
    source: &Source,
    name: &str,
    probe: FileProbe,
    bytes: Option<Arc<[u8]>>,
) -> RenderInput {
    let (path, allow_adjacent_resources) = match source {
        Source::File(p) => (Some(p.clone()), true),
        Source::Snapshot { path, .. } => (Some(path.clone()), false),
        Source::Member { .. } => (None, false),
    };
    RenderInput {
        path,
        display_name: name.to_owned(),
        probe,
        bytes,
        allow_adjacent_resources,
    }
}

fn zst_inner_name(name: &str, prefix: &[u8]) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tzst") && name.len() > 5 {
        return format!("{}.tar", &name[..name.len() - 5]);
    }
    if lower.ends_with(".zst") && name.len() > 4 {
        let stripped = &name[..name.len() - 4];
        if !stripped.is_empty() {
            return stripped.to_owned();
        }
    }
    if prefix.get(257..262) == Some(b"ustar") {
        "archive.tar".to_owned()
    } else {
        "decompressed.bin".to_owned()
    }
}

fn decompress_zstd(
    file: &mut File,
    name: &str,
    cancel: &native_preview::Cancellation,
) -> Result<(Source, u64, String), String> {
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    let mut decoder = zstd::stream::Decoder::new(&mut *file)
        .map_err(|e| format!("Could not initialize Zstandard decoder: {e}"))?;
    let mut first = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    while first.len() < 8192 {
        if cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        let n = decoder
            .read(&mut buf)
            .map_err(|e| format!("Could not decompress Zstandard stream: {e}"))?;
        if n == 0 {
            break;
        }
        first.extend_from_slice(&buf[..n]);
        if first.len() as u64 > MAX_DECODE_BYTES {
            return Err(format!(
                "Decompressed Zstandard payload exceeds the {} preview limit.",
                size_label(MAX_DECODE_BYTES)
            ));
        }
    }
    let inner_name = zst_inner_name(name, &first);
    let safe_name = Path::new(&inner_name)
        .file_name()
        .filter(|n| !n.is_empty())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "decompressed.bin".to_owned());
    let dir = Arc::new(
        tempfile::Builder::new()
            .prefix("personas-zst-")
            .tempdir()
            .map_err(|e| e.to_string())?,
    );
    let inner_path = dir.path().join(&safe_name);
    let mut out = File::create(&inner_path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    if !first.is_empty() {
        out.write_all(&first).map_err(|e| e.to_string())?;
        hash.update(&first);
    }
    let mut written = first.len() as u64;
    loop {
        if cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        let n = decoder
            .read(&mut buf)
            .map_err(|e| format!("Could not decompress Zstandard stream: {e}"))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > MAX_DECODE_BYTES {
            return Err(format!(
                "Decompressed Zstandard payload exceeds the {} preview limit.",
                size_label(MAX_DECODE_BYTES)
            ));
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        hash.update(&buf[..n]);
    }
    out.flush().map_err(|e| e.to_string())?;
    let sha256 = hex::encode(hash.finalize());
    Ok((
        Source::Snapshot {
            path: inner_path,
            sha256,
            _directory: dir,
        },
        written,
        safe_name,
    ))
}

pub(super) fn raw(
    source: &Source,
    cancel: &native_preview::Cancellation,
) -> Result<Decoded, String> {
    let opened = source.open_input_cached(cancel)?;
    let name = source.name();
    let named = extension(Path::new(&name));
    let meta = {
        let prefix = opened.prefix()?;
        let format = formats::identify(&prefix, &named, &opened.file);
        build_meta(source, &name, &prefix, opened.len, &format)
    };
    raw_input(opened.file, String::new(), Some(meta))
}

pub(super) fn source_text(
    source: &Source,
    cancel: &native_preview::Cancellation,
) -> Result<Decoded, String> {
    let mut opened = source.open_input_cached(cancel)?;
    let name = source.name();
    let named = extension(Path::new(&name));
    let len = opened.len;
    let meta = {
        let prefix = opened.prefix()?;
        let format = formats::identify(&prefix, &named, &opened.file);
        build_meta(source, &name, &prefix, len, &format)
    };
    if len > MAX_DECODE_BYTES {
        let mut decoded = raw_input(
            opened.file,
            format!(
                "Large file ({}) · showing paged text inspection.",
                size_label(len)
            ),
            Some(meta),
        )?;
        if let Body::Bytes(page) = &mut decoded.body {
            page.prefer_text = true;
        }
        return Ok(decoded);
    }
    if !meta.is_text {
        return raw_input(
            opened.file,
            "Binary content · showing paged bytes.".into(),
            Some(meta),
        );
    }
    let bytes = opened.load_shared_capped(MAX_DECODE_BYTES)?;
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    match formats::text(&bytes).or_else(|| renderers::decode_text_bytes(&bytes)) {
        Some(text) => Ok(Decoded {
            body: Body::Text(text, false),
            note: String::new(),
            meta: Some(meta),
        }),
        None => raw_input(
            opened.file,
            "Could not decode as UTF-8/UTF-16 text · showing paged bytes.".into(),
            Some(meta),
        ),
    }
}

pub(super) fn render_registry(
    source: &Source,
    renderer_id: &str,
    cancel: &native_preview::Cancellation,
) -> Result<Decoded, String> {
    let mut opened = source.open_input_cached(cancel)?;
    let name = source.name();
    let named = extension(Path::new(&name));
    let len = opened.len;
    let (format, meta) = {
        let prefix = opened.prefix()?;
        let format = formats::identify(&prefix, &named, &opened.file);
        let meta = build_meta(source, &name, &prefix, len, &format);
        (format, meta)
    };
    let ext = format.as_str();
    let bytes = if matches!(source, Source::Member { .. }) {
        if len > MAX_DECODE_BYTES {
            return Err(format!(
                "Archive member ({}) exceeds the {} preview memory limit.",
                size_label(len),
                size_label(MAX_DECODE_BYTES)
            ));
        }
        Some(opened.load_shared_capped(MAX_DECODE_BYTES)?)
    } else if opened.cached.is_some() {
        opened.cached.clone()
    } else if len <= ARTIFACT_CACHE_MAX_BYTES as u64
        && ext != "sqlite"
        && !is_video_container_format(ext, meta.probe.format_id.as_str())
    {
        opened.load_shared_capped(MAX_DECODE_BYTES).ok()
    } else {
        None
    };
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    let input = build_render_input(source, &name, meta.probe.clone(), bytes);
    let outcome = renderers::plugins::with_active_cancel(cancel.flag(), || {
        RendererRegistry::standard().render_with_fallback(
            &input,
            Some(renderer_id),
            RenderProfile::FullDesk,
        )
    })?;
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    Ok(Decoded {
        body: Body::Registry(outcome.view),
        note: outcome.fallback_note.unwrap_or_default(),
        meta: Some(meta),
    })
}

fn raw_input(file: File, note: String, meta: Option<FileMeta>) -> Result<Decoded, String> {
    Ok(Decoded {
        body: Body::Bytes(byte_view::Page::read(Arc::new(file), 0)?),
        note,
        meta,
    })
}

fn is_kicad_canvas_format(ext: &str, format_id: &str) -> bool {
    matches!(ext, "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym")
        || matches!(
            format_id,
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym"
        )
}

fn is_gerber_canvas_format(ext: &str, format_id: &str) -> bool {
    matches!(
        format_id,
        "gerber"
            | "excellon"
            | "gbr"
            | "ger"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "gm2"
            | "gm3"
            | "drl"
            | "xln"
            | "exc"
    ) || matches!(
        ext,
        "gerber"
            | "excellon"
            | "gbr"
            | "ger"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "gm2"
            | "gm3"
            | "drl"
            | "xln"
            | "exc"
    ) || renderers::probe::is_numbered_gerber_ext(ext)
}

fn is_html_registry_format(ext: &str, format_id: &str) -> bool {
    matches!(ext, "html" | "htm" | "xhtml") || matches!(format_id, "html" | "htm" | "xhtml")
}

fn is_pdf_registry_format(ext: &str, format_id: &str) -> bool {
    ext.eq_ignore_ascii_case("pdf") || format_id.eq_ignore_ascii_case("pdf")
}

fn is_compressed_audio_format(ext: &str, format_id: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "aif" | "aiff" | "wma" | "ac3"
    ) || matches!(
        format_id.to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "aif" | "aiff" | "wma" | "ac3"
    )
}

fn is_video_container_format(ext: &str, format_id: &str) -> bool {
    if is_compressed_audio_format(ext, format_id) {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v" | "mpeg" | "mpg" | "ogv" | "vob" | "wmv" | "flv"
    ) || matches!(
        format_id.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v" | "mpeg" | "mpg" | "ogv" | "vob" | "wmv" | "flv"
    )
}

fn is_native_derived_hdf5_json(source: &Source, ext: &str) -> bool {
    if ext != "json" {
        return false;
    }
    let Source::File(path) = source else {
        return false;
    };
    let file_ok = path.file_name().and_then(|n| n.to_str()) == Some("datasets.json");
    let parent_ok = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|dir| dir.starts_with("personas-render-"));
    file_ok && parent_ok
}

fn select_rich_offers(meta: &FileMeta) -> Vec<(String, String)> {
    meta.offers
        .iter()
        .filter(|o| {
            matches!(
                o.group,
                RendererGroup::Primary | RendererGroup::Visual | RendererGroup::Structured
            )
        })
        .map(|o| (o.id.clone(), o.label.clone()))
        .collect()
}

fn combine_notes(reason: String, fallback_note: Option<String>) -> String {
    match (reason.is_empty(), fallback_note) {
        (true, None) => String::new(),
        (true, Some(fb)) => fb,
        (false, None) => reason,
        (false, Some(fb)) => format!("{reason}\n{fb}"),
    }
}

fn append_reason(reason: String, err: String) -> String {
    if reason.is_empty() {
        err
    } else {
        format!("{reason}\n{err}")
    }
}

fn try_render_rich_offers(
    registry: &RendererRegistry,
    input: &RenderInput,
    rich_offers: &[(String, String)],
    cancel: &native_preview::Cancellation,
) -> Result<Option<(Box<dyn renderers::RenderedView>, Option<String>)>, String> {
    let mut errors: Vec<String> = Vec::new();
    for (id, label) in rich_offers {
        if cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        match renderers::plugins::with_active_cancel(cancel.flag(), || {
            registry.render_by_id_hosted(id, input, true)
        }) {
            Ok(view) => {
                let fallback_note = (!errors.is_empty()).then(|| errors.join(" · "));
                return Ok(Some((view, fallback_note)));
            }
            Err(err) => {
                errors.push(format!("{label}: {err}"));
            }
        }
    }
    if errors.is_empty() {
        Ok(None)
    } else {
        Err(errors.join(" · "))
    }
}

pub(super) fn decode(
    source: &Source,
    cancel: &native_preview::Cancellation,
) -> Result<Decoded, String> {
    decode_with_depth(source, cancel, 0)
}

fn decode_with_depth(
    source: &Source,
    cancel: &native_preview::Cancellation,
    depth: u8,
) -> Result<Decoded, String> {
    let mut opened = source.open_input_cached(cancel)?;
    let name = source.name();
    let named = extension(Path::new(&name));
    let len = opened.len;
    let (prefix_looks_text, format, mut meta) = {
        let prefix = opened.prefix()?;
        let looks_text = formats::looks_text(&prefix);
        let format = formats::identify(&prefix, &named, &opened.file);
        let meta = build_meta(source, &name, &prefix, len, format.as_str());
        (looks_text, format, meta)
    };
    let ext = format.as_str();
    let mut reason = String::new();

    // Native Rust Zstandard decompression (no Python / libarchive shell-out).
    if (ext == "zst" || named == "tzst") && depth < 2 {
        match decompress_zstd(&mut opened.file, &name, cancel) {
            Ok((inner_source, decompressed_len, inner_name)) => {
                match decode_with_depth(&inner_source, cancel, depth + 1) {
                    Ok(mut inner_decoded) => {
                        if let Body::Archive(_, _, container) = &mut inner_decoded.body {
                            if container.is_none() {
                                *container = Some(inner_source.clone());
                            }
                        }
                        let inner_fmt = inner_decoded
                            .meta
                            .as_ref()
                            .map(|m| m.format_id.as_str())
                            .unwrap_or("");
                        if !inner_fmt.is_empty() && inner_fmt != "zst" {
                            meta.format_id = format!("zst → {inner_fmt}");
                        }
                        meta.offers.clear();
                        let summary = format!(
                            "Zstandard stream ({inner_name} · {} → {})",
                            size_label(len),
                            size_label(decompressed_len)
                        );
                        inner_decoded.note = if inner_decoded.note.is_empty() {
                            summary
                        } else {
                            format!("{summary} · {}", inner_decoded.note)
                        };
                        inner_decoded.meta = Some(meta);
                        return Ok(inner_decoded);
                    }
                    Err(err) if cancel.is_cancelled() => return Err(err),
                    Err(err) => {
                        return raw_input(opened.file, err, Some(meta));
                    }
                }
            }
            Err(err) if cancel.is_cancelled() => return Err(err),
            Err(err) => {
                return raw_input(opened.file, err, Some(meta));
            }
        }
    }

    if ext == "vcd" {
        if len <= logic_trace::MAX_BYTES as u64 {
            let bytes = opened.load_shared_capped(logic_trace::MAX_BYTES as u64);
            // A local file can grow after stat. Never present a bounded
            // prefix as a complete source file or compute timings from it.
            if let Ok(bytes) = bytes {
                return match logic_trace::Trace::read(&bytes, cancel) {
                    Ok(trace) => Ok(Decoded {
                        body: Body::Logic(trace),
                        note: String::new(),
                        meta: Some(meta),
                    }),
                    Err(_) if cancel.is_cancelled() => Err("Preview cancelled.".into()),
                    Err(note) => match formats::text(&bytes) {
                        Some(text) => Ok(Decoded {
                            body: Body::Text(text, false),
                            note,
                            meta: Some(meta),
                        }),
                        None => raw_input(opened.file, note, Some(meta)),
                    },
                };
            }
        }
        let mut view = raw_input(
            opened.file,
            "VCD timing preview limit: 8 MiB. Showing paged source bytes.".into(),
            Some(meta),
        )?;
        if let Body::Bytes(page) = &mut view.body {
            page.prefer_text = prefix_looks_text;
        }
        return Ok(view);
    }
    if ext == "dst" {
        if len > stitch::MAX_BYTES as u64 {
            return raw_input(
                opened.file,
                "Design exceeds the stitch preview limit · paged bytes".into(),
                Some(meta),
            );
        }
        let bytes = match opened.load_shared_capped(stitch::MAX_BYTES as u64) {
            Ok(b) => b,
            Err(note) => return raw_input(opened.file, note, Some(meta)),
        };
        return match stitch::Plan::read(&bytes, &name, cancel) {
            Ok(plan) => Ok(Decoded {
                body: Body::Stitches(plan),
                note: String::new(),
                meta: Some(meta),
            }),
            Err(reason) => raw_input(opened.file, reason, Some(meta)),
        };
    }
    if ext == "sqlite" {
        match database::Page::open(source, &mut opened.file, cancel) {
            Ok(page) => {
                return Ok(Decoded {
                    body: Body::Database(page),
                    note: String::new(),
                    meta: Some(meta),
                })
            }
            Err(error) => return raw_input(opened.file, error, Some(meta)),
        }
    }
    if matches!(ext, "xlsx" | "xls" | "xlsb" | "xlsm" | "xlam" | "ods") {
        if len > MAX_DECODE_BYTES {
            return raw_input(
                opened.file,
                format!(
                    "Workbook ({}) exceeds the {} preview limit · showing paged bytes.",
                    size_label(len),
                    size_label(MAX_DECODE_BYTES)
                ),
                Some(meta),
            );
        }
        let bytes = match opened.load_shared_capped(MAX_DECODE_BYTES) {
            Ok(b) => b,
            Err(error) => return raw_input(opened.file, error, Some(meta)),
        };
        // A failed stored-cell read is not permission to load the workbook in
        // an office calculation engine. Keep the exact bytes available instead.
        return match office::Book::workbook(&bytes) {
            Ok(book) => Ok(Decoded {
                body: Body::Book(book),
                note: String::new(),
                meta: Some(meta),
            }),
            Err(error) => raw_input(
                opened.file,
                format!(
                    "Cannot read stored workbook cells: {error}. Showing bytes without recalculation."
                ),
                Some(meta),
            ),
        };
    }
    if ext == "wav" {
        opened.file.rewind().map_err(|e| e.to_string())?;
        if let Ok(wave) = sound::Wave::read(std::io::BufReader::new(&mut opened.file), cancel) {
            return Ok(Decoded {
                body: Body::Wave(wave),
                note: String::new(),
                meta: Some(meta),
            });
        }
    }
    let is_compressed_audio = is_compressed_audio_format(ext, meta.probe.format_id.as_str());
    let is_video_container = is_video_container_format(ext, meta.probe.format_id.as_str());
    if is_video_container {
        if let Source::File(path) | Source::Snapshot { path, .. } = source {
            let _ = renderers::plugins::with_active_cancel(cancel.flag(), || {
                renderers::plugins::probe_media_file(path, &name, len)
            });
            if cancel.is_cancelled() {
                return Err("Preview cancelled.".into());
            }
        }
        if let Some(info) = renderers::plugins::cached_media_probe_info(&name, len) {
            meta.offers =
                RendererRegistry::standard().match_all(&meta.probe, RenderProfile::FullDesk);
            if info.stream_kind() == renderers::plugins::MediaStreamKind::AudioOnly {
                meta.converter_label = None;
            }
        }
    }
    let mut rich_offers = select_rich_offers(&meta);
    let has_builtin_html = rich_offers.iter().any(|(id, _)| id == "builtin.html");
    let has_builtin_pdf = rich_offers.iter().any(|(id, _)| id == "builtin.pdf");
    let has_builtin_ffmpeg_audio = rich_offers
        .iter()
        .any(|(id, _)| id == "builtin.ffmpeg_audio_wave");
    let is_audio_only_video = is_video_container
        && renderers::plugins::cached_media_probe_info(&name, len)
            .is_some_and(|info| info.stream_kind() == renderers::plugins::MediaStreamKind::AudioOnly);
    if has_builtin_ffmpeg_audio && (is_compressed_audio || is_audio_only_video) {
        meta.converter_label = None;
    }
    let prefer_registry_over_native = !rich_offers.is_empty()
        && (is_kicad_canvas_format(ext, meta.probe.format_id.as_str())
            || is_gerber_canvas_format(ext, meta.probe.format_id.as_str())
            || (has_builtin_html && is_html_registry_format(ext, meta.probe.format_id.as_str()))
            || (has_builtin_pdf && is_pdf_registry_format(ext, meta.probe.format_id.as_str()))
            || (has_builtin_ffmpeg_audio && (is_compressed_audio || is_audio_only_video)));

    if !prefer_registry_over_native {
        if let Some(route) = native_preview::route(ext) {
            match native_preview::prepare(source, &mut opened.file, ext, route, cancel) {
                Ok(document) => {
                    let note = document.summary.clone();
                    return Ok(Decoded {
                        body: Body::Native(document),
                        note,
                        meta: Some(meta),
                    });
                }
                Err(error) => {
                    if cancel.is_cancelled() {
                        return Err("Preview cancelled.".into());
                    }
                    let became_audio_only = is_video_container
                        && renderers::plugins::cached_media_probe_info(&name, len).is_some_and(
                            |info| {
                                info.stream_kind()
                                    == renderers::plugins::MediaStreamKind::AudioOnly
                            },
                        );
                    if became_audio_only {
                        meta.offers = RendererRegistry::standard()
                            .match_all(&meta.probe, RenderProfile::FullDesk);
                        rich_offers = select_rich_offers(&meta);
                        meta.converter_label = None;
                        reason.clear();
                    } else {
                        reason = error;
                    }
                    if matches!(ext, "step" | "stp") {
                        if let Some(companion) = source.companion(cancel) {
                            if let Ok(mut view) = decode_with_depth(&companion, cancel, depth + 1) {
                                view.note = format!(
                                    "Companion mesh {}. STEP preview unavailable. {reason}",
                                    companion.name()
                                );
                                return Ok(view);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut rich_offers_tried = false;
    let archive = if matches!(ext, "zip" | "whl" | "jar" | "epub") {
        Some(ArchiveFormat::Zip)
    } else if ext == "tar" {
        Some(ArchiveFormat::Tar)
    } else if ext == "zst" || named == "tzst" {
        None
    } else {
        ArchiveFormat::for_name(&name).or_else(|| ArchiveFormat::for_name(&format!("file.{ext}")))
    };
    if let Some(archive) = archive {
        // Before hijacking `.epub` or any ZIP/archive-wrapped container into `Body::Archive`,
        // give matching Primary/Visual/Structured registry renderers (e.g. `builtin.office`
        // for `.epub` or custom ZIP-based plugin renderers) first refusal.
        if !rich_offers.is_empty() {
            let member_bytes: Option<Arc<[u8]>> = if matches!(source, Source::Member { .. }) {
                if len <= MAX_DECODE_BYTES {
                    match opened.load_shared_capped(MAX_DECODE_BYTES) {
                        Ok(bytes) => Some(bytes),
                        Err(err) => {
                            reason = append_reason(reason, err);
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                opened.cached.clone()
            };
            if !matches!(source, Source::Member { .. }) || member_bytes.is_some() {
                rich_offers_tried = true;
                let render_input =
                    build_render_input(source, &name, meta.probe.clone(), member_bytes);
                let registry = RendererRegistry::standard();
                match try_render_rich_offers(&registry, &render_input, &rich_offers, cancel) {
                    Ok(Some((view, fallback_note))) => {
                        if cancel.is_cancelled() {
                            return Err("Preview cancelled.".into());
                        }
                        let note = combine_notes(reason, fallback_note);
                        return Ok(Decoded {
                            body: Body::Registry(view),
                            note,
                            meta: Some(meta),
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if cancel.is_cancelled() {
                            return Err("Preview cancelled.".into());
                        }
                        reason = append_reason(reason, err);
                    }
                }
            }
        }
        match archive.entries(&mut opened.file, cancel) {
            Ok(entries) => {
                return Ok(Decoded {
                    body: Body::Archive(archive, entries, None),
                    note: reason,
                    meta: Some(meta),
                })
            }
            Err(error) => reason = append_reason(reason, error),
        }
    }
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    let textual = meta.is_text;
    let known = formats::structured(ext);
    let allow_rich_registry = !rich_offers.is_empty() && !rich_offers_tried;
    // Enforce the explicit 128 MiB cap BEFORE reading ANY file into memory,
    // including structured binary formats (PNG, JSON, STL, CSV, DOCX, 3MF).
    if len > MAX_DECODE_BYTES {
        if allow_rich_registry && !matches!(source, Source::Member { .. }) {
            let render_input = build_render_input(source, &name, meta.probe.clone(), None);
            let registry = RendererRegistry::standard();
            match try_render_rich_offers(&registry, &render_input, &rich_offers, cancel) {
                Ok(Some((view, fallback_note))) => {
                    if cancel.is_cancelled() {
                        return Err("Preview cancelled.".into());
                    }
                    let note = combine_notes(reason, fallback_note);
                    return Ok(Decoded {
                        body: Body::Registry(view),
                        note,
                        meta: Some(meta),
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err("Preview cancelled.".into());
                    }
                    reason = append_reason(reason, err);
                }
            }
        }
        if reason.is_empty() {
            reason = format!(
                "Large file ({}) · paged inspection (exceeds {} preview cap)",
                size_label(len),
                size_label(MAX_DECODE_BYTES)
            );
        }
        let mut decoded = raw_input(opened.file, reason, Some(meta))?;
        if let Body::Bytes(page) = &mut decoded.body {
            page.prefer_text = textual;
        }
        return Ok(decoded);
    }
    if !known && !textual && !allow_rich_registry {
        let mut decoded = raw_input(opened.file, reason, Some(meta))?;
        if let Body::Bytes(page) = &mut decoded.body {
            page.prefer_text = textual;
        }
        return Ok(decoded);
    }
    if !known && !textual && allow_rich_registry && !matches!(source, Source::Member { .. }) {
        let render_input =
            build_render_input(source, &name, meta.probe.clone(), opened.cached.clone());
        let registry = RendererRegistry::standard();
        match try_render_rich_offers(&registry, &render_input, &rich_offers, cancel) {
            Ok(Some((view, fallback_note))) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                let note = combine_notes(reason, fallback_note);
                return Ok(Decoded {
                    body: Body::Registry(view),
                    note,
                    meta: Some(meta),
                });
            }
            Ok(None) => {}
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                reason = append_reason(reason, err);
            }
        }
        return raw_input(opened.file, reason, Some(meta));
    }
    let shared_bytes = match opened.load_shared_capped(MAX_DECODE_BYTES) {
        Ok(b) => b,
        Err(cap_err) => {
            let mut decoded = raw_input(opened.file, cap_err, Some(meta))?;
            if let Body::Bytes(page) = &mut decoded.body {
                page.prefer_text = textual;
            }
            return Ok(decoded);
        }
    };
    let prefer_registry_over_structured = allow_rich_registry
        && !is_native_derived_hdf5_json(source, ext)
        && matches!(ext, "csv" | "tsv" | "json" | "html" | "htm" | "xhtml");
    let mut registry_attempted = false;
    if prefer_registry_over_structured {
        registry_attempted = true;
        let render_input =
            build_render_input(source, &name, meta.probe.clone(), Some(shared_bytes.clone()));
        let registry = RendererRegistry::standard();
        match try_render_rich_offers(&registry, &render_input, &rich_offers, cancel) {
            Ok(Some((view, fallback_note))) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                let note = combine_notes(reason, fallback_note);
                return Ok(Decoded {
                    body: Body::Registry(view),
                    note,
                    meta: Some(meta),
                });
            }
            Ok(None) => {}
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                reason = append_reason(reason, err);
            }
        }
    }
    match structured(source, shared_bytes.as_ref(), ext, cancel) {
        Ok(Some(body)) => {
            return Ok(Decoded {
                body,
                note: String::new(),
                meta: Some(meta),
            })
        }
        Err(error) => reason = error,
        Ok(None) => {}
    }
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    if allow_rich_registry && !registry_attempted {
        let render_input =
            build_render_input(source, &name, meta.probe.clone(), Some(shared_bytes.clone()));
        let registry = RendererRegistry::standard();
        match try_render_rich_offers(&registry, &render_input, &rich_offers, cancel) {
            Ok(Some((view, fallback_note))) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                let note = combine_notes(reason, fallback_note);
                return Ok(Decoded {
                    body: Body::Registry(view),
                    note,
                    meta: Some(meta),
                });
            }
            Ok(None) => {}
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                reason = append_reason(reason, err);
            }
        }
    }
    if matches!(ext, "gbrjob" | "kicad_pro" | "ipynb") {
        if let Some(text) = formats::text(shared_bytes.as_ref()) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                let datasets = data_view::json_datasets(&value);
                return Ok(Decoded {
                    body: Body::Parameters(value, text, datasets),
                    note: reason,
                    meta: Some(meta),
                });
            }
        }
    }
    if let Some(text) = formats::text(shared_bytes.as_ref()).or_else(|| {
        textual
            .then(|| renderers::decode_text_bytes(shared_bytes.as_ref()))
            .flatten()
    }) {
        return Ok(Decoded {
            body: Body::Text(text, matches!(ext, "md" | "markdown" | "mdown")),
            note: reason,
            meta: Some(meta),
        });
    }
    raw_input(opened.file, reason, Some(meta))
}

fn structured(
    source: &Source,
    bytes: &[u8],
    ext: &str,
    cancel: &native_preview::Cancellation,
) -> Result<Option<Body>, String> {
    let body = match ext {
        "svg" => svg(source, bytes, 2.0)?,
        "mid" | "midi" => Body::Score(sound::Score::read(bytes)?),
        "docx" | "pptx" | "odt" | "odp" => Body::Book(office::Book::document(bytes, ext)?),
        "html" | "htm" | "xhtml" => {
            let html = formats::text(bytes).ok_or("Could not decode the HTML document.")?;
            Body::Html(super::super::html_view::Document::new(html))
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "pgm"
        | "ppm" | "pbm" | "pnm" | "pam" | "qoi" | "tga" | "hdr" | "dds" | "ff" => {
            let make_reader = || {
                let mut reader = image::ImageReader::new(Cursor::new(bytes));
                if let Some(format) = image::ImageFormat::from_extension(ext) {
                    reader.set_format(format);
                }
                reader.with_guessed_format().map_err(|e| e.to_string())
            };
            let (w, h) = make_reader()?
                .into_dimensions()
                .map_err(|e| e.to_string())?;
            if u64::from(w) * u64::from(h) > 64 * 1024 * 1024 {
                return Err(format!(
                    "{w} × {h} px exceeds the raster preview memory budget."
                ));
            }
            if w.max(h) <= 4096 {
                if let Some(animated) = sequence::animated(bytes, ext, cancel)? {
                    return Ok(Some(animated));
                }
            }
            let decoded = make_reader()?.decode().map_err(|e| e.to_string())?;
            let scaled = w.max(h) > 4096;
            let display = if scaled {
                decoded.thumbnail(4096, 4096)
            } else {
                decoded
            }
            .into_rgba8();
            let info = format!(
                "{w} × {h} px{}",
                if scaled { " · Scaled preview" } else { "" }
            );
            Body::Image(
                egui::ColorImage::from_rgba_unmultiplied(
                    [display.width() as usize, display.height() as usize],
                    display.as_raw(),
                ),
                info,
            )
        }
        "stl" | "obj" | "glb" | "gltf" | "3mf" => Body::Mesh(super::super::mesh::load(
            bytes,
            ext,
            if let Source::File(p) = source {
                Some(p)
            } else {
                None
            },
        )?),
        "wasm" => Body::Wasm(
            ai_personas::computation::module_interface(bytes)
                .map_err(|code| format!("Could not decode the WebAssembly module ({code})."))?,
            bytes.len(),
        ),
        "csv" | "tsv" => {
            let text = formats::text(bytes).ok_or("Could not decode the table as text.")?;
            let rows = data_view::delimited_rows(&text, ext == "tsv").map_err(|e| e.to_string())?;
            Body::Table(rows, text)
        }
        "json" => {
            let text = formats::text(bytes).ok_or("Could not decode JSON as text.")?;
            let value = serde_json::from_str(&text).map_err(|e| format!("Invalid JSON. {e}"))?;
            let datasets = data_view::json_datasets(&value);
            Body::Parameters(value, text, datasets)
        }
        _ => return Ok(None),
    };
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    Ok(Some(body))
}
