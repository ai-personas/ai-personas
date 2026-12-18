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

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenedFile {
    pub path: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub bytes: usize,
    pub start: usize,
    pub end: usize,
    #[serde(default = "default_true")]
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
        let objects = captured
            .iter()
            .map(|(path, data)| {
                store::put_bytes(db, "application/octet-stream", data)
                    .map(|digest| (path.clone(), digest))
            })
            .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
        let files = sources
            .iter()
            .map(|(path, start, end, ranged)| {
                let sha256 = objects[path].clone();
                OpenedFile {
                    path: path.clone(),
                    reference: format!("object:{sha256}"),
                    sha256: Some(sha256),
                    bytes: captured[path].len(),
                    start: *start,
                    end: *end,
                    ranged: *ranged,
                }
            })
            .collect::<Vec<_>>();
        // Check the same view preparation will use (including protected
        // historical provider metadata) before replacing the last good set.
        for f in &files {
            let (read_start, read_end) = if f.ranged {
                (Some(f.start), Some(f.end))
            } else {
                (None, None)
            };
            if !context::read_for(db, Some(actor), &f.reference, read_start, read_end)?
                ["text"]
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

fn is_explicitly_deleted_object(db: &Connection, digest: &str) -> bool {
    if digest.is_empty() {
        return false;
    }
    if store::is_explicitly_deleted(db, digest).unwrap_or(false) {
        return true;
    }
    if store::head(db, "object_deletion", digest)
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    db.prepare_cached(
        "SELECT 1 FROM events WHERE kind IN ('object_deleted', 'object_purged') AND digest=?1 LIMIT 1",
    )
    .and_then(|mut stmt| stmt.exists([digest]))
    .unwrap_or(false)
}

fn missing_object_stub(
    db: &Connection,
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
) -> Value {
    let loss_kind = if is_explicitly_deleted_object(db, opened_sha256) {
        "explicitly_deleted"
    } else {
        "accidental_source_loss"
    };
    let deleted_on_disk = matches!(freshness, DiskFreshness::Deleted);
    let stale_on_disk = !matches!(freshness, DiskFreshness::Fresh | DiskFreshness::Unchecked);
    let (current_disk_sha256, current_disk_bytes, disk_check_error) = match freshness {
        DiskFreshness::Modified { sha256, bytes } => (Some(sha256.as_str()), Some(*bytes), None),
        DiskFreshness::Unreadable(err) => (None, None, Some(err.as_str())),
        DiskFreshness::Fresh | DiskFreshness::Deleted | DiskFreshness::Unchecked => {
            (None, None, None)
        }
    };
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
    let mut stub = json!({
        "reference": f.reference,
        "content_object": f.reference,
        "bytes": f.bytes,
        "body_not_supplied": true,
        "object_missing": true,
        "source_loss_kind": loss_kind,
        "bytes_reconstructible_from_hash": false,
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

fn read_error_stub(
    f: &OpenedFile,
    opened_sha256: &str,
    freshness: &DiskFreshness,
    err: &crate::neural::Error,
) -> Value {
    let deleted_on_disk = matches!(freshness, DiskFreshness::Deleted);
    let stale_on_disk = !matches!(freshness, DiskFreshness::Fresh | DiskFreshness::Unchecked);
    let (current_disk_sha256, current_disk_bytes, disk_check_error) = match freshness {
        DiskFreshness::Modified { sha256, bytes } => (Some(sha256.as_str()), Some(*bytes), None),
        DiskFreshness::Unreadable(msg) => (None, None, Some(msg.as_str())),
        DiskFreshness::Fresh | DiskFreshness::Deleted | DiskFreshness::Unchecked => {
            (None, None, None)
        }
    };
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    let detail = crate::secret_hygiene::redact_text(&err.to_string(), &live).text;
    let mut stub = json!({
        "reference": f.reference,
        "content_object": f.reference,
        "bytes": f.bytes,
        "body_not_supplied": true,
        "object_missing": false,
        "read_error": true,
        "error": detail,
        "opened_sha256": opened_sha256,
        "stale_on_disk": stale_on_disk,
        "deleted_on_disk": deleted_on_disk,
        "current_disk_sha256": current_disk_sha256,
        "current_disk_bytes": current_disk_bytes,
        "note": "Retained source object is present in the store, but reading it failed (not source loss); inspect the error or call workspace.open to reopen or close this entry.",
    });
    if let Some(disk_err) = disk_check_error {
        stub["disk_check_error"] = json!(disk_err);
    }
    if f.ranged {
        stub["selected_range"] = json!({"start": f.start, "end": f.end});
    }
    stub
}

pub(crate) fn supply_with_freshness(
    db: &Connection,
    work: &str,
    actor: &str,
    working_dir: Option<&Path>,
    recovery: bool,
    selected: &mut Vec<Value>,
) -> Result<Option<Value>> {
    let Some(view) = store::head(db, "project_view", &format!("{work}/{actor}"))? else {
        return Ok(None);
    };
    let edition = view.reference.handle();
    let files: Vec<OpenedFile> = serde_json::from_value(view.body["files"].clone())?;
    let live_dir = working_dir
        .or_else(|| view.body["directory"].as_str().map(Path::new))
        .filter(|dir| dir.is_dir());
    let mut stale_count = 0usize;
    let mut deleted_count = 0usize;
    let mut missing_object_count = 0usize;
    let mut read_error_count = 0usize;
    for f in &files {
        let opened_sha256 = f
            .sha256
            .as_deref()
            .or_else(|| f.reference.strip_prefix("object:"))
            .unwrap_or("");
        let freshness = if let Some(dir) = live_dir {
            match hash_file_streaming(dir, &f.path) {
                Ok((current_sha, current_len)) => {
                    if !opened_sha256.is_empty() && current_sha != opened_sha256 {
                        DiskFreshness::Modified {
                            sha256: current_sha,
                            bytes: current_len,
                        }
                    } else {
                        DiskFreshness::Fresh
                    }
                }
                Err(err)
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
                {
                    DiskFreshness::Deleted
                }
                Err(err) => DiskFreshness::Unreadable(err.to_string()),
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
            missing_object_stub(db, f, opened_sha256, &freshness)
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
                Err(err) => {
                    if !object_exists_in_store(db, &f.reference).unwrap_or(true) {
                        missing_object_count += 1;
                        missing_object_stub(db, f, opened_sha256, &freshness)
                    } else {
                        read_error_count += 1;
                        read_error_stub(f, opened_sha256, &freshness, &err)
                    }
                }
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
                Err(err) => {
                    if !object_exists_in_store(db, &f.reference).unwrap_or(true) {
                        missing_object_count += 1;
                        missing_object_stub(db, f, opened_sha256, &freshness)
                    } else {
                        read_error_count += 1;
                        read_error_stub(f, opened_sha256, &freshness, &err)
                    }
                }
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
                Err(err) => {
                    if !object_exists_in_store(db, &f.reference).unwrap_or(true) {
                        missing_object_count += 1;
                        missing_object_stub(db, f, opened_sha256, &freshness)
                    } else {
                        read_error_count += 1;
                        read_error_stub(f, opened_sha256, &freshness, &err)
                    }
                }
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
