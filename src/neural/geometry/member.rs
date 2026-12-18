//! Select an STL by its original path in a retained ZIP. Nothing is unpacked
//! onto the filesystem; reported mesh handles identify the member bytes.
use super::{context, failure, store, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::Read;

pub(super) struct MeshInput {
    pub digest: String,
    pub bytes: Vec<u8>,
    pub member: Option<Value>,
}

impl MeshInput {
    pub fn read(db: &Connection, reference: &str, path: Option<&str>, edition: Option<&str>) -> Result<Self> {
        Self::read_for(db, None, reference, path, edition)
    }

    pub fn read_for(
        db: &Connection,
        actor: Option<&str>,
        reference: &str,
        path: Option<&str>,
        edition: Option<&str>,
    ) -> Result<Self> {
        let (digest, bytes) = if let Some(edition) = edition {
            let file = crate::neural::human_requests::Materials::open(db, edition)?.read(reference)?;
            if actor.is_some() {
                let _ = context::byte_resource_for(db, actor, &format!("object:{}", file.digest))?;
            }
            (file.digest, file.bytes)
        } else {
            let resource = context::byte_resource_for(db, actor, reference)?;
            (resource.digest, resource.bytes)
        };
        let Some(path) = path else {
            return Ok(Self {
                digest,
                bytes,
                member: None,
            });
        };
        let blob_limit = db.limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH)?;
        let (mesh, index, crc) = extract(&bytes, path, u64::try_from(blob_limit)?)?;
        let member = json!({"archive": format!("object:{digest}"), "path": path,
            "index": index, "bytes": mesh.len(), "crc32": format!("{crc:08x}")});
        Ok(Self {
            digest: crate::store::sha256_bytes(&mesh),
            bytes: mesh,
            member: Some(member),
        })
    }

    /// Called only after the selected bytes parsed as geometry.
    pub fn retain(&self, db: &Connection, result: &mut Value) -> Result<()> {
        if let Some(member) = &self.member {
            if !store::insert_bytes(db, &self.digest, "model/stl", &self.bytes)?
                && !db.query_row(
                    "SELECT bytes=?2 FROM objects WHERE digest=?1",
                    rusqlite::params![self.digest, self.bytes],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Err(failure(
                    "Previously retained mesh bytes differ from the selected ZIP member",
                ));
            }
            result["zip_member"] = member.clone();
        }
        Ok(())
    }
}

const MAX_STL_MEMBER_BYTES: u64 = 64 * 1024 * 1024;
const RATIO_GUARD_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024;
const MAX_COMPRESSION_RATIO: u64 = 200;

fn check_compression_ratio(
    name: &str,
    compressed_size: u64,
    decompressed_bytes: u64,
) -> Result<()> {
    if decompressed_bytes > RATIO_GUARD_THRESHOLD_BYTES {
        let compressed = compressed_size.max(1);
        if decompressed_bytes / compressed > MAX_COMPRESSION_RATIO {
            return Err(failure(format!(
                "ZIP member {name} exceeds safe compression ratio limit ({decompressed_bytes} bytes from {compressed_size} compressed bytes)"
            )));
        }
    }
    Ok(())
}

fn extract(bytes: &[u8], path: &str, blob_limit: u64) -> Result<(Vec<u8>, usize, u32)> {
    let mut zip = crate::neural::issued_zip::directory(bytes)?;
    let index = zip
        .index_for_name(path)
        .ok_or_else(|| failure(format!("No such file in this ZIP: {path}")))?;
    let mut file = zip.by_index(index)?;
    if !file.is_file() || !matches!(file.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000) {
        return Err(failure("Select a regular mesh file in the ZIP"));
    }
    let size = file.size();
    let compressed_size = file.compressed_size();
    let crc = file.crc32();
    if size > MAX_STL_MEMBER_BYTES {
        return Err(failure(format!(
            "ZIP member {path} lists {size} bytes, exceeding the {} MiB STL member limit",
            MAX_STL_MEMBER_BYTES / (1024 * 1024)
        )));
    }
    // Do not inflate beyond what this store can actually retain as a byte object.
    if size > blob_limit {
        return Err(failure(format!("The ZIP member lists {size} bytes; this SQLite connection can store at most {blob_limit} bytes per value")));
    }
    check_compression_ratio(path, compressed_size, size)?;
    let max_bytes = blob_limit.min(MAX_STL_MEMBER_BYTES);
    let mut mesh = Vec::new();
    let mut count = 0u64;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        count = count
            .checked_add(n as u64)
            .ok_or_else(|| failure(format!("ZIP length overflow for {path}")))?;
        if count > max_bytes {
            return Err(failure(format!(
                "ZIP member {path} exceeds the {} MiB STL member limit",
                MAX_STL_MEMBER_BYTES / (1024 * 1024)
            )));
        }
        if count > size {
            return Err(failure("The mesh bytes differ from the ZIP member length"));
        }
        check_compression_ratio(path, compressed_size, count)?;
        mesh.extend_from_slice(&buf[..n]);
    }
    if count != size {
        return Err(failure("The mesh bytes differ from the ZIP member length"));
    }
    Ok((mesh, index, crc))
}
