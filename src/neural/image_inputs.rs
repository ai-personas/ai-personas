//! Identity of a whole visual input, shared by the decision and history readers.
//! A reader envelope identifies its source. The provider audit separately proves
//! which image objects were sent, and in what order.
use super::{context, failure, store, Result};
use crate::store::sha256_bytes;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

const INSPECTION_CACHE_CAPACITY: usize = 64;
const HEADER_SNIFF_BYTES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedInspection {
    media: Option<&'static str>,
    bytes: usize,
    header_len: usize,
    header: [u8; HEADER_SNIFF_BYTES],
}

impl CachedInspection {
    fn from_bytes(bytes: &[u8]) -> Self {
        let header_len = bytes.len().min(HEADER_SNIFF_BYTES);
        let mut header = [0u8; HEADER_SNIFF_BYTES];
        header[..header_len].copy_from_slice(&bytes[..header_len]);
        Self {
            media: context::image_media(bytes),
            bytes: bytes.len(),
            header_len,
            header,
        }
    }

    fn into_input(self, digest: &str, mime: &str) -> Result<Input> {
        if self.media != Some(mime) {
            return Err(failure(
                "The retained image format differs from the recorded image input",
            ));
        }
        Ok(Input {
            object: format!("object:{digest}"),
            mime: mime.into(),
            bytes: self.bytes,
        })
    }
}

static INSPECTION_CACHE: OnceLock<Mutex<VecDeque<(String, CachedInspection)>>> = OnceLock::new();

fn inspection_cache() -> &'static Mutex<VecDeque<(String, CachedInspection)>> {
    INSPECTION_CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(INSPECTION_CACHE_CAPACITY)))
}

fn cached_inspection(digest: &str) -> Option<CachedInspection> {
    let mut cache = inspection_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = cache.iter().position(|(d, _)| d == digest)?;
    let inspection = cache[pos].1;
    if pos + 1 < cache.len() {
        if let Some(entry) = cache.remove(pos) {
            cache.push_back(entry);
        }
    }
    Some(inspection)
}

fn record_inspection(digest: &str, inspection: CachedInspection) {
    let mut cache = inspection_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = cache.iter().position(|(d, _)| d == digest) {
        cache[pos].1 = inspection;
        if pos + 1 < cache.len() {
            if let Some(entry) = cache.remove(pos) {
                cache.push_back(entry);
            }
        }
        return;
    }
    if cache.len() >= INSPECTION_CACHE_CAPACITY {
        cache.pop_front();
    }
    cache.push_back((digest.to_owned(), inspection));
}

fn matches_full_range(range: &Value, len: usize) -> bool {
    let Some([start, end]) = range.as_array().map(Vec::as_slice) else {
        return false;
    };
    start.as_u64() == Some(0) && end.as_u64() == u64::try_from(len).ok()
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Input {
    pub object: String,
    pub mime: String,
    pub bytes: usize,
}

impl Input {
    pub fn read(db: &Connection, digest: &str, mime: &str) -> Result<Self> {
        if let Some(cached) = cached_inspection(digest) {
            // Verify presence, byte length, and inline B-tree header bytes in O(1)
            // without reading multi-MB overflow pages or copying the full blob.
            let mut stmt = db.prepare_cached(
                "SELECT
                    CASE WHEN typeof(bytes)='blob' THEN length(bytes) END,
                    CASE WHEN typeof(bytes)='blob' THEN substr(bytes, 1, 24) END
                 FROM objects
                 WHERE digest=?1",
            )?;
            let row: Option<(Option<i64>, Option<Vec<u8>>)> = stmt
                .query_row([digest], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let Some((db_len, db_header)) = row else {
                return Err(failure(format!(
                    "Missing retained object: object:{digest}"
                )));
            };
            if db_len == i64::try_from(cached.bytes).ok()
                && db_header.as_deref() == Some(&cached.header[..cached.header_len])
            {
                return cached.into_input(digest, mime);
            }
            let mut raw_stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
            let raw: Vec<u8> = raw_stmt
                .query_row([digest], |r| r.get(0))
                .optional()?
                .ok_or_else(|| failure(format!("Missing retained object: object:{digest}")))?;
            if sha256_bytes(&raw) != digest {
                return Err(failure("retained object digest mismatch"));
            }
            let fresh = CachedInspection::from_bytes(&raw);
            record_inspection(digest, fresh);
            return fresh.into_input(digest, mime);
        }
        let bytes = store::bytes_arc(db, digest)?;
        let inspection = CachedInspection::from_bytes(&bytes);
        record_inspection(digest, inspection);
        inspection.into_input(digest, mime)
    }

    /// A document address, nested output or different edition of the same file
    /// is not the read that supplied these pixels. Selection and asset.read
    /// carry an exact range; direct image/render results need not carry one.
    pub fn matches_read(&self, db: &Connection, read: &Value, needs_range: bool) -> Result<bool> {
        let Some(reference) = read["reference"].as_str() else {
            return Ok(false);
        };
        let Some(digest) = read["image_blob"].as_str() else {
            return Ok(false);
        };
        if self.object.strip_prefix("object:") != Some(digest)
            || read["mime"] != self.mime
            || read["bytes"].as_u64() != u64::try_from(self.bytes).ok()
            || ((needs_range || read.get("range").is_some())
                && !matches_full_range(&read["range"], self.bytes))
        {
            return Ok(false);
        }
        if reference.starts_with("asset:") {
            let asset = store::exact(db, reference)?;
            return Ok(asset.reference.handle() == reference
                && asset.body["blob"] == digest
                && read["metadata"] == asset.body);
        }
        Ok(reference == self.object)
    }
}

pub(super) fn ordered(db: &Connection, blobs: &[(String, String)]) -> Result<Vec<Input>> {
    blobs.iter().map(|(d, m)| Input::read(db, d, m)).collect()
}
