//! Recipient-side comparison of two explicitly selected files in exact issued editions.
//! Read the ZIPs as data: no extraction, host paths, command execution or review state.
mod inspection;
mod locations;
mod paths;
mod retained;
use super::{failure, issued_files::{Edition, Source}, Result};
pub use inspection::{MemberText, Members};
pub use locations::{Locations, MemberAddress, Side};
pub use paths::Contents;
pub use retained::{compare_registered, RegisteredQuery};
use rusqlite::Connection;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom},
};
use zip::ZipArchive;

const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_TOTAL_DECOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_MEMBER_DECOMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_INSPECT_MEMBER_BYTES: u64 = 16 * 1024 * 1024;
const RATIO_GUARD_THRESHOLD_BYTES: u64 = 1024 * 1024;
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

fn check_aggregate_compression_ratio(
    compressed_bytes: u64,
    decompressed_bytes: u64,
) -> Result<()> {
    if decompressed_bytes > RATIO_GUARD_THRESHOLD_BYTES {
        let compressed = compressed_bytes.max(1);
        if decompressed_bytes / compressed > MAX_COMPRESSION_RATIO {
            return Err(failure(format!(
                "ZIP archive exceeds safe aggregate compression ratio limit ({decompressed_bytes} bytes from {compressed_bytes} compressed bytes)"
            )));
        }
    }
    Ok(())
}

/// zip 4 indexes by decoded name and can silently collapse two directory records.
/// A recipient using a different reader need not see the same member in that case.
pub fn directory(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>> {
    let zip = ZipArchive::new(Cursor::new(bytes))?;
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(failure(format!(
            "ZIP archive exceeds the {MAX_ZIP_ENTRIES} entry limit ({} entries)",
            zip.len()
        )));
    }
    let tail = bytes.get(usize::try_from(zip.central_directory_start())?..)
        .ok_or_else(|| failure("Invalid ZIP directory offset"))?;
    unique_entries(tail, zip.len())?;
    Ok(zip)
}

/// The full-file viewer streams archives, including archives nested in an
/// immutable snapshot. Apply the same directory check as the edition reader.
pub fn file_directory(mut file: &File) -> Result<ZipArchive<&File>> {
    let zip = ZipArchive::new(file)?;
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(failure(format!(
            "ZIP archive exceeds the {MAX_ZIP_ENTRIES} entry limit ({} entries)",
            zip.len()
        )));
    }
    let resume = file.stream_position()?;
    file.seek(SeekFrom::Start(zip.central_directory_start()))?;
    unique_entries(BufReader::new(file), zip.len())?;
    file.seek(SeekFrom::Start(resume))?;
    Ok(zip)
}

fn unique_entries(mut tail: impl Read, expected: usize) -> Result<()> {
    if expected > MAX_ZIP_ENTRIES {
        return Err(failure(format!(
            "ZIP archive exceeds the {MAX_ZIP_ENTRIES} entry limit ({expected} entries)"
        )));
    }
    let mut count = 0usize;
    let mut header = [0; 46];
    loop {
        tail.read_exact(&mut header[..4])?;
        if &header[..4] != b"PK\x01\x02" {
            break;
        }
        count += 1;
        if count > MAX_ZIP_ENTRIES {
            return Err(failure(format!(
                "ZIP archive exceeds the {MAX_ZIP_ENTRIES} entry limit"
            )));
        }
        tail.read_exact(&mut header[4..])?;
        let field = |i: usize| u64::from(u16::from_le_bytes([header[i], header[i + 1]]));
        let n = field(28) + field(30) + field(32);
        if io::copy(&mut (&mut tail).take(n), &mut io::sink())? != n {
            return Err(failure("Incomplete ZIP directory entry"));
        }
    }
    if count != expected {
        return Err(failure(
            "Cannot identify unique file paths in this ZIP directory",
        ));
    }
    Ok(())
}

fn members(db: &Connection, source: &Source) -> Result<paths::Files> {
    fingerprint(&source.read_bytes(db)?).map_err(|e| {
        failure(format!("Cannot compare {} in {}: {e}", source.path, source.edition))
    })
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Fingerprint {
    pub bytes: u64,
    pub sha256: String,
}
#[derive(Clone, Serialize)]
pub struct Entry {
    /// Index in this exact ZIP only. Directory order is not content identity.
    #[serde(skip)]
    pub index: usize,
    #[serde(flatten)]
    pub fingerprint: Fingerprint,
}
fn fingerprint(bytes: &[u8]) -> Result<paths::Files> {
    let mut zip = directory(bytes)?;
    let archive_len = bytes.len() as u64;
    let mut members = BTreeMap::new();
    let mut total_decompressed = 0u64;
    let mut total_compressed = 0u64;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let kind = file.unix_mode().unwrap_or(0) & 0o170000;
        if file.is_dir() && matches!(kind, 0 | 0o040000) && file.size() == 0 {
            continue;
        }
        if !file.is_file() || !matches!(kind, 0 | 0o100000) {
            return Err(failure(format!("Not a regular file: {}", file.name())));
        }
        let name = file.name().to_owned();
        let size = file.size();
        let compressed_size = file.compressed_size().min(archive_len);
        if size > MAX_MEMBER_DECOMPRESSED_BYTES {
            return Err(failure(format!(
                "ZIP member {name} exceeds the {} MiB per-member decompressed limit",
                MAX_MEMBER_DECOMPRESSED_BYTES / (1024 * 1024)
            )));
        }
        let projected_total = total_decompressed
            .checked_add(size)
            .filter(|&projected| projected <= MAX_TOTAL_DECOMPRESSED_BYTES)
            .ok_or_else(|| {
                failure(format!(
                    "ZIP archive exceeds the {} MiB total decompressed limit",
                    MAX_TOTAL_DECOMPRESSED_BYTES / (1024 * 1024)
                ))
            })?;
        total_compressed = total_compressed
            .saturating_add(compressed_size)
            .min(archive_len);
        check_compression_ratio(&name, compressed_size, size)?;
        check_aggregate_compression_ratio(total_compressed, projected_total)?;
        let mut hash = Sha256::new();
        let mut count = 0u64;
        let mut buf = [0u8; 32 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            count = count
                .checked_add(n as u64)
                .ok_or_else(|| failure(format!("ZIP length overflow for {name}")))?;
            if count > size {
                return Err(failure(format!("ZIP length differs for {name}")));
            }
            if count > MAX_MEMBER_DECOMPRESSED_BYTES {
                return Err(failure(format!(
                    "ZIP member {name} exceeds the {} MiB per-member decompressed limit",
                    MAX_MEMBER_DECOMPRESSED_BYTES / (1024 * 1024)
                )));
            }
            total_decompressed = total_decompressed
                .checked_add(n as u64)
                .filter(|&total| total <= MAX_TOTAL_DECOMPRESSED_BYTES)
                .ok_or_else(|| {
                    failure(format!(
                        "ZIP archive exceeds the {} MiB total decompressed limit",
                        MAX_TOTAL_DECOMPRESSED_BYTES / (1024 * 1024)
                    ))
                })?;
            check_compression_ratio(&name, compressed_size, count)?;
            check_aggregate_compression_ratio(total_compressed, total_decompressed)?;
            hash.update(&buf[..n]);
        }
        if count != size {
            return Err(failure(format!("ZIP length differs for {name}")));
        }
        members.insert(
            name,
            Entry {
                index: i,
                fingerprint: Fingerprint {
                    bytes: count,
                    sha256: hex::encode(hash.finalize()),
                },
            },
        );
    }
    Ok(members)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Difference {
    Same,
    Changed,
    OnlyBaseline,
    OnlySelected,
}
#[derive(Serialize)]
pub struct Member {
    pub path: String,
    pub difference: Difference,
    pub baseline: Option<Entry>,
    pub selected: Option<Entry>,
}
#[derive(Serialize)]
pub struct Comparison {
    pub baseline: Source,
    pub selected: Source,
    #[serde(flatten)]
    pub contents: Contents,
}
pub fn compare(
    db: &Connection,
    baseline_edition: &str,
    baseline_file: &str,
    selected_edition: &str,
    selected_file: &str,
    baseline_root: &str,
    selected_root: &str,
) -> Result<Comparison> {
    // Verify both memberships even when the registrations or byte addresses coincide.
    let baseline = Edition::open(db, baseline_edition)?.source(baseline_file)?;
    let selected = Edition::open(db, selected_edition)?.source(selected_file)?;
    let left = members(db, &baseline)?;
    let right = if baseline.sha256 == selected.sha256 {
        left.clone()
    } else {
        members(db, &selected)?
    };
    let contents = paths::compare(left, right, baseline_root, selected_root)?;
    Ok(Comparison {
        baseline,
        selected,
        contents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    fn build_zip(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data, method) in entries {
            let opts = SimpleFileOptions::default().compression_method(*method);
            writer.start_file(*name, opts).expect("start_file");
            writer.write_all(data).expect("write_all");
        }
        writer.finish().expect("finish").into_inner()
    }

    #[test]
    fn directory_rejects_zip_exceeding_entry_count_cap() {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..=MAX_ZIP_ENTRIES {
            writer
                .start_file(format!("f_{i:05}.txt"), opts)
                .expect("start_file");
        }
        let bytes = writer.finish().expect("finish").into_inner();
        let err = directory(&bytes).expect_err("entry-count flood must be rejected");
        assert!(
            err.to_string().contains("entry limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fingerprint_rejects_sub_10mib_single_member_ratio_bomb() {
        // 2 MiB of zeros compresses to ~2 KiB (> 900:1), closing the old 10 MiB bypass.
        let zeros = vec![0u8; 2 * 1024 * 1024];
        let bytes = build_zip(&[("bomb.bin", &zeros, CompressionMethod::Deflated)]);
        let err = fingerprint(&bytes)
            .err()
            .expect("2 MiB high-ratio bomb must be rejected");
        assert!(
            err.to_string().contains("compression ratio"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fingerprint_rejects_multi_member_split_ratio_bomb() {
        // Each member is 512 KiB (< 1 MiB per-member threshold), but 4 members total 2 MiB
        // from ~2 KiB compressed (> 800:1 aggregate ratio).
        let chunk = vec![0u8; 512 * 1024];
        let bytes = build_zip(&[
            ("a.bin", &chunk, CompressionMethod::Deflated),
            ("b.bin", &chunk, CompressionMethod::Deflated),
            ("c.bin", &chunk, CompressionMethod::Deflated),
            ("d.bin", &chunk, CompressionMethod::Deflated),
        ]);
        let err = fingerprint(&bytes)
            .err()
            .expect("split multi-member ratio bomb must be rejected");
        assert!(
            err.to_string().contains("aggregate compression ratio"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fingerprint_accepts_legitimate_zip_archive() {
        let bytes = build_zip(&[
            ("docs/readme.md", b"# Hello\nNormal content.\n", CompressionMethod::Deflated),
            ("data/values.csv", b"a,b\n1,2\n3,4\n", CompressionMethod::Deflated),
        ]);
        let files = fingerprint(&bytes).expect("legitimate zip must succeed");
        assert_eq!(files.len(), 2);
        assert_eq!(files["docs/readme.md"].fingerprint.bytes, 24);
        assert_eq!(files["data/values.csv"].fingerprint.bytes, 12);
    }
}
