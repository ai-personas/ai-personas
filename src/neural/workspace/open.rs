//! Explicit, activity-local working sources. Only an accepted open operation
//! reads the host. Later requests use the selected edition's immutable bytes.
use super::{hash_file_streaming, read_file};
use crate::neural::{context, failure, store, Result};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, io::ErrorKind, path::Path};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Open {
    /// Replace your open text sources for this activity. [] closes all.
    pub paths: Vec<Source>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum Source {
    File(String),
    /// An exact UTF-8 byte range, end exclusive.
    Range {
        path: String,
        start: usize,
        end: usize,
    },
}

impl Source {
    fn parts(&self) -> (&str, Option<(usize, usize)>) {
        match self {
            Self::File(path) => (path, None),
            Self::Range { path, start, end } => (path, Some((*start, *end))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenedFile {
    pub path: String,
    pub reference: String,
    #[serde(default)]
    pub sha256: String,
    pub bytes: usize,
    pub start: usize,
    pub end: usize,
    pub ranged: bool,
}

pub(crate) fn capture(
    store: &mut store::Store,
    directory: &Path,
    work: &str,
    actor: &str,
    call: &str,
    operation: &str,
    input: Open,
) -> Result<Value> {
    let mut captured = std::collections::BTreeMap::new();
    let mut sources = Vec::new();
    let mut seen = BTreeSet::new();
    for source in &input.paths {
        let (name, range) = source.parts();
        let ranged = range.is_some();
        let stripped = Path::new(name)
            .strip_prefix(directory)
            .unwrap_or(Path::new(name));
        let display_path = stripped
            .to_str()
            .and_then(|s| super::normalize_relative_path(s).ok())
            .unwrap_or_else(|| stripped.to_string_lossy().into_owned());
        if !captured.contains_key(&display_path) {
            let (_, data) = read_file(directory, name).map_err(|e| {
                failure(format!(
                    "Cannot open {name:?}: {e}; previous selection retained"
                ))
            })?;
            captured.insert(display_path.clone(), data);
        }
        let data = &captured[&display_path];
        let (start, end) = range.unwrap_or((0, data.len()));
        let text = data
            .get(start..end)
            .and_then(|s| std::str::from_utf8(s).ok());
        if text.is_none() {
            return Err(failure(format!(
                "No UTF-8 byte range {start}..{end} in {name:?}; previous selection retained"
            )));
        }
        if seen.insert((display_path.clone(), start, end, ranged)) {
            sources.push((display_path, start, end, ranged));
        }
    }
    store.transaction(|db| {
        let mut pre_existing_objects = BTreeSet::new();
        let mut objects = std::collections::BTreeMap::new();
        for (path, data) in &captured {
            let digest = crate::store::sha256_bytes(data);
            if object_exists_in_store(db, &format!("object:{digest}"))? {
                pre_existing_objects.insert(digest.clone());
            }
            store::put_prehashed_bytes(db, &digest, "application/octet-stream", data)?;
            objects.insert(path.clone(), digest);
        }
        let files = sources
            .iter()
            .map(|(path, start, end, ranged)| {
                let sha256 = objects[path].clone();
                OpenedFile {
                    path: path.clone(),
                    reference: format!("object:{sha256}"),
                    sha256,
                    bytes: captured[path].len(),
                    start: *start,
                    end: *end,
                    ranged: *ranged,
                }
            })
            .collect::<Vec<_>>();
        // Check the same view preparation will use (including protected
        // historical provider metadata) before replacing the last good set,
        // without re-reading up to 16 MiB into a throwaway serde_json::Value.
        let mut checked_digests = BTreeSet::new();
        for f in &files {
            let data = &captured[&f.path];
            if f.start == 0 && f.end == data.len() && context::image_media(data).is_some() {
                return Err(failure(
                    "Select a readable text resource; previous selection retained",
                ));
            }
            if !checked_digests.insert(f.sha256.as_str()) {
                continue;
            }
            let needs_scope_check = pre_existing_objects.contains(&f.sha256)
                || data.len() <= 4 * 1024 * 1024
                || is_digest_referenced_in_store(db, &f.sha256)?;
            if needs_scope_check
                && !context::read_for(db, Some(actor), &f.reference, Some(0), Some(0))?["text"]
                    .is_string()
            {
                return Err(failure(
                    "Select a readable text resource; previous selection retained",
                ));
            }
        }
        let key = format!("{work}/{actor}");
        let last = store::head(db, "project_view", &key)?.map_or(0, |r| r.reference.revision);
        let body = json!({"work":work,"actor":actor,"invocation":call,"operation":operation,
            "directory":directory,"files":files});
        let edition = store::write(db, "project_view", &key, last, &body, Some(call))?;
        Ok(json!({"view":edition.handle(),"files":files,"host_files_written":false}))
    })
}

enum DiskFreshness {
    Unchecked,
    Fresh,
    Modified { sha256: String, bytes: u64 },
    Deleted,
    Unreadable(String),
}

fn object_exists_in_store(db: &Connection, reference: &str) -> Result<bool> {
    let Some(digest) = reference.strip_prefix("object:") else {
        return Ok(true);
    };
    let mut stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
    Ok(stmt.exists([digest])?)
}

fn is_digest_referenced_in_store(db: &Connection, digest: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM object_provenance WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM events WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM invocations WHERE snapshot=?1 OR response=?1 OR receipt=?1)
             OR EXISTS(SELECT 1 FROM deletion_tombstone WHERE digest=?1)",
    )?;
    Ok(stmt.query_row([digest], |r| r.get::<_, bool>(0))?)
}

fn base_stub(
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
    note: &str,
) -> Value {
    let deleted_on_disk = matches!(freshness, DiskFreshness::Deleted);
    let stale_on_disk = !matches!(freshness, DiskFreshness::Fresh | DiskFreshness::Unchecked);
    let (current_disk_sha256, current_disk_bytes, disk_check_error) = match freshness {
        DiskFreshness::Modified { sha256, bytes } => (Some(sha256.as_str()), Some(*bytes), None),
        DiskFreshness::Unreadable(err) => (None, None, Some(err.as_str())),
        DiskFreshness::Fresh | DiskFreshness::Deleted | DiskFreshness::Unchecked => {
            (None, None, None)
        }
    };
    let mut stub = json!({
        "reference": f.reference,
        "content_object": f.reference,
        "bytes": f.bytes,
        "body_not_supplied": true,
        "opened_sha256": opened_sha256,
        "stale_on_disk": stale_on_disk,
        "deleted_on_disk": deleted_on_disk,
        "current_disk_sha256": current_disk_sha256,
        "current_disk_bytes": current_disk_bytes,
        "note": note,
    });
    if let Some(err) = disk_check_error {
        stub["disk_check_error"] = json!(err);
    }
    if f.ranged {
        stub["selected_range"] = json!({"start": f.start, "end": f.end});
    }
    stub
}

fn missing_object_stub(
    db: &Connection,
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
) -> Result<Value> {
    let loss_kind = if store::is_explicitly_deleted(db, opened_sha256)? {
        "explicitly_deleted"
    } else {
        "accidental_source_loss"
    };
    let deleted_on_disk = matches!(freshness, DiskFreshness::Deleted);
    let note = match (deleted_on_disk, loss_kind) {
        (true, "explicitly_deleted") => {
            "Retained source object was explicitly deleted (cannot be reconstructed from hash) and the file was deleted on disk; call workspace.open with an updated paths list (or paths: []) to close this entry."
        }
        (true, _) => {
            "Retained source object is missing from the store (accidental source loss; cannot be reconstructed from hash) and the file was deleted on disk; call workspace.open with an updated paths list (or paths: []) to close this entry."
        }
        (false, "explicitly_deleted") => {
            "Retained source object was explicitly deleted from the store and cannot be reconstructed from its SHA-256 hash; call workspace.open to re-capture from disk or close this entry."
        }
        (false, _) => {
            "Retained source object is missing from the store (accidental source loss; raw bytes cannot be reconstructed from its SHA-256 hash); call workspace.open to re-capture from disk or close this entry."
        }
    };
    let mut stub = base_stub(f, opened_sha256, freshness, note);
    stub["object_missing"] = json!(true);
    stub["source_loss_kind"] = json!(loss_kind);
    stub["bytes_reconstructible_from_hash"] = json!(false);
    Ok(stub)
}

fn read_error_stub(
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
    err: &crate::neural::Error,
) -> Value {
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    let detail = crate::secret_hygiene::redact_text(&err.to_string(), &live).text;
    let mut stub = base_stub(
        f,
        opened_sha256,
        freshness,
        "Retained source object is present in the store, but reading it failed (not source loss); inspect the error or call workspace.open to reopen or close this entry.",
    );
    stub["object_missing"] = json!(false);
    stub["read_error"] = json!(true);
    stub["error"] = json!(detail);
    stub
}

fn handle_resource_error(
    db: &Connection,
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
    err: crate::neural::Error,
    missing_object_count: &mut usize,
    read_error_count: &mut usize,
) -> Result<Value> {
    if !object_exists_in_store(db, &f.reference)? {
        *missing_object_count += 1;
        missing_object_stub(db, f, opened_sha256, freshness)
    } else {
        *read_error_count += 1;
        Ok(read_error_stub(f, opened_sha256, freshness, &err))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DiskProbeResult {
    Present { sha256: String, bytes: u64 },
    NotFound,
    Unreadable(String),
}

pub(crate) type DiskProbeCache =
    std::collections::BTreeMap<(std::path::PathBuf, String), DiskProbeResult>;

pub(crate) fn probe_disk_file(dir: &Path, path: &str) -> DiskProbeResult {
    match hash_file_streaming(dir, path) {
        Ok((sha256, bytes)) => DiskProbeResult::Present { sha256, bytes },
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            DiskProbeResult::NotFound
        }
        Err(err) => DiskProbeResult::Unreadable(err.to_string()),
    }
}

pub(crate) fn supply_with_freshness(
    db: &Connection,
    work: &str,
    actor: &str,
    working_dir: Option<&Path>,
    recovery: bool,
    selected: &mut Vec<Value>,
    disk_cache: &mut DiskProbeCache,
    allow_disk_io: bool,
) -> Result<Option<Value>> {
    let Some(view) = store::head(db, "project_view", &format!("{work}/{actor}"))? else {
        return Ok(None);
    };
    let edition = view.reference.handle();
    let files: Vec<OpenedFile> = serde_json::from_value(view.body["files"].clone())?;
    let live_dir = working_dir.or_else(|| {
        view.body["directory"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(Path::new)
    });
    let mut stale_count = 0usize;
    let mut deleted_count = 0usize;
    let mut missing_object_count = 0usize;
    let mut read_error_count = 0usize;
    for f in &files {
        let opened_sha256 = if !f.sha256.is_empty() {
            f.sha256.as_str()
        } else {
            f.reference.strip_prefix("object:").unwrap_or("")
        };
        let freshness = if let Some(dir) = live_dir {
            let key = (dir.to_path_buf(), f.path.clone());
            let probe = if let Some(cached) = disk_cache.get(&key) {
                Some(cached.clone())
            } else if allow_disk_io {
                let res = probe_disk_file(dir, &f.path);
                disk_cache.insert(key, res.clone());
                Some(res)
            } else {
                None
            };
            match probe {
                Some(DiskProbeResult::Present { sha256, bytes }) => {
                    if opened_sha256.is_empty() {
                        DiskFreshness::Unreadable(
                            "Opened file record is missing its SHA-256 digest; cannot verify disk freshness"
                                .to_owned(),
                        )
                    } else if sha256 != opened_sha256 {
                        DiskFreshness::Modified { sha256, bytes }
                    } else {
                        DiskFreshness::Fresh
                    }
                }
                Some(DiskProbeResult::NotFound) => DiskFreshness::Deleted,
                Some(DiskProbeResult::Unreadable(msg)) => DiskFreshness::Unreadable(msg),
                None => DiskFreshness::Unchecked,
            }
        } else {
            DiskFreshness::Unchecked
        };
        let is_stale = matches!(
            freshness,
            DiskFreshness::Modified { .. } | DiskFreshness::Deleted | DiskFreshness::Unreadable(_)
        );
        if is_stale {
            stale_count += 1;
        }
        if matches!(freshness, DiskFreshness::Deleted) {
            deleted_count += 1;
        }
        let object_present = object_exists_in_store(db, &f.reference)?;
        let mut resource = if !object_present {
            missing_object_count += 1;
            missing_object_stub(db, f, opened_sha256, &freshness)?
        } else if is_stale {
            match context::reference_metadata(db, &f.reference) {
                Ok(mut metadata) => {
                    if f.ranged {
                        metadata["selected_range"] = json!({"start": f.start, "end": f.end});
                    }
                    metadata["stale_on_disk"] = json!(true);
                    metadata["opened_sha256"] = json!(opened_sha256);
                    match &freshness {
                        DiskFreshness::Deleted => {
                            metadata["deleted_on_disk"] = json!(true);
                            metadata["current_disk_sha256"] = Value::Null;
                            metadata["current_disk_bytes"] = Value::Null;
                            metadata["note"] = json!(
                                "File was deleted on disk since you opened it; call workspace.open with an updated paths list (or paths: []) to close this entry."
                            );
                        }
                        DiskFreshness::Modified { sha256, bytes } => {
                            metadata["deleted_on_disk"] = json!(false);
                            metadata["current_disk_sha256"] = json!(sha256);
                            metadata["current_disk_bytes"] = json!(bytes);
                            metadata["note"] = json!(
                                "File changed on disk since you opened it; call workspace.open to inspect the current revision."
                            );
                        }
                        DiskFreshness::Unreadable(err_msg) => {
                            metadata["deleted_on_disk"] = json!(false);
                            metadata["current_disk_sha256"] = Value::Null;
                            metadata["current_disk_bytes"] = Value::Null;
                            metadata["disk_check_error"] = json!(err_msg);
                            metadata["note"] = json!(
                                "File could not be verified on disk since you opened it; call workspace.open to reopen or close this entry."
                            );
                        }
                        DiskFreshness::Fresh | DiskFreshness::Unchecked => unreachable!(),
                    }
                    metadata
                }
                Err(err) => handle_resource_error(
                    db,
                    f,
                    opened_sha256,
                    &freshness,
                    err,
                    &mut missing_object_count,
                    &mut read_error_count,
                )?,
            }
        } else if recovery {
            match context::reference_metadata(db, &f.reference) {
                Ok(mut metadata) => {
                    if f.ranged {
                        metadata["selected_range"] = json!({"start": f.start, "end": f.end});
                    }
                    metadata["opened_sha256"] = json!(opened_sha256);
                    metadata["stale_on_disk"] = json!(false);
                    metadata["deleted_on_disk"] = json!(false);
                    metadata
                }
                Err(err) => handle_resource_error(
                    db,
                    f,
                    opened_sha256,
                    &freshness,
                    err,
                    &mut missing_object_count,
                    &mut read_error_count,
                )?,
            }
        } else {
            let (read_start, read_end) = if f.ranged {
                (Some(f.start), Some(f.end))
            } else {
                (None, None)
            };
            match context::read_for(db, Some(actor), &f.reference, read_start, read_end) {
                Ok(mut read) => {
                    read["opened_sha256"] = json!(opened_sha256);
                    read["stale_on_disk"] = json!(false);
                    read["deleted_on_disk"] = json!(false);
                    read
                }
                Err(err) => handle_resource_error(
                    db,
                    f,
                    opened_sha256,
                    &freshness,
                    err,
                    &mut missing_object_count,
                    &mut read_error_count,
                )?,
            }
        };
        resource["workspace_path"] = json!(f.path);
        resource["opened_from"] = json!(edition);
        selected.push(resource);
    }
    let mut summary = json!({
        "edition": edition,
        "count": files.len(),
        "change_with": "workspace.open",
        "meaning": "Your last successful selection here. Frozen bytes, verified against disk freshness on each turn."
    });
    if stale_count > 0 {
        summary["stale_count"] = json!(stale_count);
    }
    if deleted_count > 0 {
        summary["deleted_count"] = json!(deleted_count);
    }
    if missing_object_count > 0 {
        summary["missing_object_count"] = json!(missing_object_count);
    }
    if read_error_count > 0 {
        summary["read_error_count"] = json!(read_error_count);
    }
    Ok(Some(summary))
}
