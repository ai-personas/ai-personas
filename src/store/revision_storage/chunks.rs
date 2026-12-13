//! Shared physical bytes for immutable revisions. Manifests do not reference
//! other manifests, so reading an old revision never walks a delta chain.
use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

pub(super) const MAGIC: &[u8; 8] = b"AIPRC001";
pub(super) const MINIMUM_REVISION_BYTES: usize = 64 * 1024;
const MINIMUM_CHUNK_BYTES: usize = 4 * 1024;
const MAXIMUM_CHUNK_BYTES: usize = 64 * 1024;
const DESCRIPTOR_BYTES: usize = 32 + 8;
const CUT_MASK: u64 = (1 << 14) - 1;
const GEAR: [u64; 256] = gear_table();

const VERIFIED_CHUNK_CACHE_CAP: usize = 256;

#[derive(Clone)]
struct VerifiedChunkEntry {
    digest: [u8; 32],
    length: usize,
    encoding: i64,
    exact_stored_blob: Box<[u8]>,
    exact_raw_chunk: Arc<[u8]>,
}

static VERIFIED_CHUNKS: OnceLock<Mutex<VecDeque<VerifiedChunkEntry>>> = OnceLock::new();

fn lookup_verified_chunk(
    digest: &[u8; 32],
    length: usize,
    encoding: i64,
    stored_blob: &[u8],
) -> Option<Arc<[u8]>> {
    let cache = VERIFIED_CHUNKS
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(VERIFIED_CHUNK_CACHE_CAP)));
    let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .iter()
        .rev()
        .find(|e| {
            e.digest == *digest
                && e.length == length
                && e.encoding == encoding
                && e.exact_stored_blob.as_ref() == stored_blob
        })
        .map(|e| Arc::clone(&e.exact_raw_chunk))
}

fn insert_verified_chunk(
    digest: [u8; 32],
    length: usize,
    encoding: i64,
    stored_blob: &[u8],
    raw_chunk: Arc<[u8]>,
) {
    let cache = VERIFIED_CHUNKS
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(VERIFIED_CHUNK_CACHE_CAP)));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.iter().rev().any(|e| {
        e.digest == digest
            && e.length == length
            && e.encoding == encoding
            && e.exact_stored_blob.as_ref() == stored_blob
    }) {
        return;
    }
    if guard.len() >= VERIFIED_CHUNK_CACHE_CAP {
        guard.pop_front();
    }
    guard.push_back(VerifiedChunkEntry {
        digest,
        length,
        encoding,
        exact_stored_blob: stored_blob.to_vec().into_boxed_slice(),
        exact_raw_chunk: raw_chunk,
    });
}

// This fixed rolling hash chooses boundaries, not identities. SHA-256 binds
// every actual chunk and the complete reconstructed revision separately.
const fn gear_table() -> [u64; 256] {
    let mut table = [0; 256];
    let mut seed = 0x243f6a8885a308d3u64;
    let mut i = 0;
    while i < table.len() {
        seed = seed.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = seed;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        table[i] = value ^ (value >> 31);
        i += 1;
    }
    table
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS store_revision_chunks (
             sha256 BLOB PRIMARY KEY CHECK(length(sha256)=32),
             raw_bytes INTEGER NOT NULL CHECK(raw_bytes>0),
             encoding INTEGER NOT NULL CHECK(encoding IN (0,1)),
             data BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS immutable_revision_chunks
         BEFORE UPDATE ON store_revision_chunks
         BEGIN SELECT RAISE(ABORT,'immutable revision chunk'); END;
         CREATE TRIGGER IF NOT EXISTS permanent_revision_chunks
         BEFORE DELETE ON store_revision_chunks
         BEGIN SELECT RAISE(ABORT,'retained revision chunk'); END;",
    )?;
    Ok(())
}

fn raw_chunk_verified(
    digest: &[u8; 32],
    length: usize,
    encoding: i64,
    stored_blob: &[u8],
) -> Result<Arc<[u8]>> {
    if let Some(hit) = lookup_verified_chunk(digest, length, encoding, stored_blob) {
        return Ok(hit);
    }
    let raw: Vec<u8> = match encoding {
        0 => stored_blob.to_vec(),
        1 => zstd::bulk::decompress(stored_blob, length)
            .map_err(|error| StoreError::Corrupt(format!("compressed revision chunk: {error}")))?,
        _ => return Err(StoreError::Corrupt("revision chunk encoding".into())),
    };
    if raw.len() != length || Sha256::digest(&raw)[..] != *digest {
        return Err(StoreError::Corrupt(
            "revision chunk length or digest".into(),
        ));
    }
    let raw_arc: Arc<[u8]> = Arc::from(raw);
    insert_verified_chunk(*digest, length, encoding, stored_blob, Arc::clone(&raw_arc));
    Ok(raw_arc)
}

pub(super) fn encode(db: &Connection, data: &[u8]) -> Result<Vec<u8>> {
    // These writes use the caller's existing SQLite transaction. Failure in a
    // later cell or metadata write rolls back new chunks with the entire commit.
    let mut lookup = db.prepare_cached(
        "SELECT raw_bytes,encoding,data FROM store_revision_chunks WHERE sha256=?1",
    )?;
    let mut insert = db.prepare_cached(
        "INSERT INTO store_revision_chunks(sha256,raw_bytes,encoding,data) VALUES(?1,?2,?3,?4)",
    )?;
    let mut validated = BTreeSet::new();
    let mut manifest = Vec::with_capacity(HEADER_BYTES + (data.len() / 8192 + 4) * DESCRIPTOR_BYTES);
    manifest.extend_from_slice(MAGIC);
    manifest.extend_from_slice(
        &u64::try_from(data.len())
            .map_err(|_| StoreError::Overflow("revision byte length"))?
            .to_le_bytes(),
    );
    manifest.extend_from_slice(&Sha256::digest(data));
    let mut start = 0;
    let mut rolling = 0u64;
    for (index, byte) in data.iter().enumerate() {
        rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[*byte as usize]);
        let end = index + 1;
        let length = end - start;
        if end != data.len()
            && (length < MINIMUM_CHUNK_BYTES
                || (rolling & CUT_MASK != 0 && length < MAXIMUM_CHUNK_BYTES))
        {
            continue;
        }
        let chunk = &data[start..end];
        let digest: [u8; 32] = Sha256::digest(chunk).into();
        if validated.insert(digest) {
            let mut rows = lookup.query([digest.as_slice()])?;
            if let Some(row) = rows.next()? {
                let stored_length: i64 = row.get(0)?;
                let encoding: i64 = row.get(1)?;
                let val_ref = row.get_ref(2)?;
                let stored_slice = val_ref.as_blob().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(2, val_ref.data_type(), Box::new(e))
                })?;
                let matches = usize::try_from(stored_length).ok() == Some(length)
                    && raw_chunk_verified(&digest, length, encoding, stored_slice)?.as_ref() == chunk;
                drop(rows);
                if !matches {
                    return Err(StoreError::Corrupt(
                        "revision chunk identity conflict".into(),
                    ));
                }
            } else {
                drop(rows);
                let compressed = zstd::bulk::compress(chunk, 1)?;
                let (encoding, stored) = if compressed.len() < chunk.len() {
                    (1, compressed.as_slice())
                } else {
                    (0, chunk)
                };
                insert.execute(params![digest.as_slice(), length as i64, encoding, stored])?;
                insert_verified_chunk(digest, length, encoding, stored, Arc::from(chunk));
            }
        }
        manifest.extend_from_slice(&digest);
        manifest.extend_from_slice(&(length as u64).to_le_bytes());
        start = end;
        rolling = 0;
    }
    Ok(manifest)
}

pub(super) fn decode(db: &Connection, manifest: &[u8], allocation: u64) -> Result<Vec<u8>> {
    if manifest.len() <= HEADER_BYTES
        || &manifest[..8] != MAGIC
        || (manifest.len() - HEADER_BYTES) % DESCRIPTOR_BYTES != 0
    {
        return Err(StoreError::Corrupt("revision chunk manifest".into()));
    }
    let length = u64::from_le_bytes(manifest[8..16].try_into().expect("checked header"));
    if length > allocation {
        return Err(StoreError::Corrupt(
            "revision length exceeds recorded allocation".into(),
        ));
    }
    let capacity =
        usize::try_from(length).map_err(|_| StoreError::Overflow("decoded revision byte length"))?;
    let mut decoded = Vec::with_capacity(capacity);
    let mut lookup = db.prepare_cached(
        "SELECT raw_bytes,encoding,data FROM store_revision_chunks WHERE sha256=?1",
    )?;
    for descriptor in manifest[HEADER_BYTES..].chunks_exact(DESCRIPTOR_BYTES) {
        let digest: [u8; 32] = descriptor[..32].try_into().expect("checked 32-byte digest");
        let expected = u64::from_le_bytes(descriptor[32..].try_into().expect("checked descriptor"));
        let expected = usize::try_from(expected)
            .map_err(|_| StoreError::Overflow("revision chunk byte length"))?;
        if expected == 0 || expected > capacity - decoded.len() {
            return Err(StoreError::Corrupt("revision chunk lengths".into()));
        }
        let mut rows = lookup.query([digest.as_slice()])?;
        let Some(row) = rows.next()? else {
            return Err(StoreError::Corrupt("revision chunk missing".into()));
        };
        let stored_length: i64 = row.get(0)?;
        let encoding: i64 = row.get(1)?;
        let val_ref = row.get_ref(2)?;
        let stored_slice = val_ref.as_blob().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, val_ref.data_type(), Box::new(e))
        })?;
        if usize::try_from(stored_length).ok() != Some(expected) {
            return Err(StoreError::Corrupt("revision chunk recorded length".into()));
        }
        let raw_arc = raw_chunk_verified(&digest, expected, encoding, stored_slice)?;
        drop(rows);
        decoded.extend_from_slice(&raw_arc);
    }
    if decoded.len() != capacity || Sha256::digest(&decoded)[..] != manifest[16..HEADER_BYTES] {
        return Err(StoreError::Corrupt("revision byte length or digest".into()));
    }
    Ok(decoded)
}
