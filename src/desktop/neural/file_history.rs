//! Read-only history of an exact retained file, with independent drill-downs.
use super::*;
use crate::desktop::renderers::{
    diff::DiffView, probe_stat, FileProbe, ProbeConfidence, ProvenanceBadge, RenderInput,
    RenderOutcome, RenderProfile, RendererGroup, RendererRegistry, ShellChrome, ViewerShell,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::Path;

mod compare;
mod deliveries;
mod view;

const PAGE: usize = 25;
const INLINE_PREVIEW_MAX_BYTES: u64 = 24 * 1024 * 1024;
const INLINE_PREVIEW_PROFILE: RenderProfile = RenderProfile::InlineBounded {
    max_bytes: INLINE_PREVIEW_MAX_BYTES,
};
const PREVIEW_LRU_CAP: usize = 4;

const PUBLIC_FIELDS: &[&str] = &[
    "blob",
    "created_by",
    "cues",
    "last_content_author",
    "organization_reason",
    "organized_by",
    "organized_in_work",
    "origin_decision",
    "origin_operation",
    "owner",
    "path",
    "pegboard",
    "previous_revision",
    "qualifications",
    "resource",
    "retired",
    "work",
];

pub(super) fn open_readonly(root: &Path) -> Result<Connection, String> {
    let db = crate::desktop::sqlite_ro::open_readonly_db(&root.join("neural.sqlite"))
        .map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    db.execute_batch(
        "PRAGMA cache_size=-2048;
         PRAGMA mmap_size=0;",
    )
    .map_err(|e| e.to_string())?;
    let format: String = db
        .query_row("SELECT value FROM metadata WHERE key='format'", [], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    if format != "neural-runtime-v3" {
        return Err("Unsupported workspace format".into());
    }
    Ok(db)
}

fn parse_asset_ref(reference: &str) -> Result<(&str, i64), String> {
    let Some((id, rev)) = reference
        .strip_prefix("asset:")
        .and_then(|r| r.rsplit_once('@'))
    else {
        return Err("Select an exact shared asset revision".into());
    };
    let number: i64 = rev
        .parse()
        .map_err(|_| "Select a canonical shared asset revision".to_owned())?;
    if id.is_empty() || number < 1 || number.to_string() != rev {
        return Err("Select a canonical shared asset revision".into());
    }
    Ok((id, number))
}

fn decode_meta_json(digest: &str, bytes: Option<&[u8]>) -> Option<Value> {
    let bytes = bytes?;
    if ai_personas::store::sha256_bytes(bytes) != digest {
        return None;
    }
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
}

struct VersionRow {
    reference: String,
    revision: i64,
    created: i64,
    created_utc: Option<String>,
    body: Value,
    call: Option<String>,
    work: Option<String>,
    actor: Option<String>,
}

struct InvocationWrite {
    seq: i64,
    tool: String,
    result: Value,
}

struct ResolvedWrite {
    tool: String,
    participant: Value,
}

struct PageResolver<'a> {
    db: &'a Connection,
    id: &'a str,
    versions: HashMap<i64, Option<VersionRow>>,
    blobs: HashMap<String, Option<(u64, String)>>,
    invocation_writes: HashMap<(String, String, String), Vec<InvocationWrite>>,
    snapshots: HashMap<String, Option<Value>>,
}

impl<'a> PageResolver<'a> {
    fn version(&mut self, rev: i64) -> Option<&VersionRow> {
        if !self.versions.contains_key(&rev) {
            let loaded = load_version_row(self.db, self.id, rev).ok().flatten();
            self.versions.insert(rev, loaded);
        }
        self.versions.get(&rev).and_then(Option::as_ref)
    }

    fn blob_meta(&mut self, body: &Value) -> Option<(u64, String)> {
        let digest = body["blob"].as_str()?;
        if let Some(cached) = self.blobs.get(digest) {
            return cached.clone();
        }
        let meta = self
            .db
            .prepare_cached("SELECT length(bytes), media FROM objects WHERE digest=?1")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row([digest], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .optional()
                .ok()
                .flatten()
            })
            .and_then(|(len, media)| u64::try_from(len).ok().map(|sz| (sz, media)));
        self.blobs.insert(digest.to_owned(), meta.clone());
        meta
    }

    fn load_invocation_writes(
        &mut self,
        call: &str,
        actor: &str,
        work: &str,
    ) -> &[InvocationWrite] {
        let key = (call.to_owned(), actor.to_owned(), work.to_owned());
        if !self.invocation_writes.contains_key(&key) {
            let mut found = Vec::new();
            if let Ok(mut stmt) = self.db.prepare_cached(
                "SELECT e.seq, o.bytes
                 FROM events e
                 JOIN objects o ON o.digest = e.digest
                 WHERE e.invocation = ?1 AND e.kind = 'tool_result'
                   AND e.actor = ?2 AND e.target = ?2 AND e.work = ?3",
            ) {
                if let Ok(mut rows) = stmt.query(rusqlite::params![call, actor, work]) {
                    while let Ok(Some(row)) = rows.next() {
                        let Ok(seq) = row.get::<_, i64>(0) else {
                            continue;
                        };
                        let Ok(ev_bytes) = row.get::<_, Vec<u8>>(1) else {
                            continue;
                        };
                        let Ok(event) = serde_json::from_slice::<Value>(&ev_bytes) else {
                            continue;
                        };
                        let Some(tool) = event["tool"].as_str() else {
                            continue;
                        };
                        if !matches!(
                            tool,
                            "asset.save" | "asset.register" | "asset.import" | "asset.organize"
                        ) {
                            continue;
                        }
                        let Some(res_digest) = event["result"]
                            .as_str()
                            .and_then(|r| r.strip_prefix("object:"))
                        else {
                            continue;
                        };
                        let res_bytes: Option<Vec<u8>> = self
                            .db
                            .prepare_cached("SELECT bytes FROM objects WHERE digest=?1")
                            .ok()
                            .and_then(|mut s| {
                                s.query_row([res_digest], |r| r.get::<_, Vec<u8>>(0))
                                    .optional()
                                    .ok()
                                    .flatten()
                            });
                        let Some(result) = decode_meta_json(res_digest, res_bytes.as_deref())
                        else {
                            continue;
                        };
                        found.push(InvocationWrite {
                            seq,
                            tool: tool.to_owned(),
                            result,
                        });
                    }
                }
            }
            self.invocation_writes.insert(key.clone(), found);
        }
        self.invocation_writes
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn find_observed_capture(
        &mut self,
        call: &str,
        actor: &str,
        registered_from: &str,
        expected_size: u64,
    ) -> Option<Value> {
        if !self.snapshots.contains_key(call) {
            let snap = self
                .db
                .prepare_cached(
                    "SELECT o.bytes
                     FROM invocations i
                     JOIN objects o ON o.digest = i.snapshot
                     WHERE i.id = ?1",
                )
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_row([call], |r| r.get::<_, Vec<u8>>(0))
                        .optional()
                        .ok()
                        .flatten()
                })
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            self.snapshots.insert(call.to_owned(), snap);
        }
        let snapshot = self.snapshots.get(call)?.as_ref()?;
        if snapshot["model"].is_null()
            || !snapshot["data"]["tray_4_receipt"]["context_recovery"].is_null()
        {
            return None;
        }
        let new_events = snapshot["data"]["tray_2_commission"]["new_events"].as_array();
        for e in new_events.into_iter().flatten() {
            let body = &e["body"];
            let tool = body["tool"].as_str();
            if e["kind"] != "tool_result"
                || e["actor"] != actor
                || e["target"] != actor
                || body["context"] != "complete"
                || !matches!(tool, Some("command.local" | "command.run"))
            {
                continue;
            }
            let supplied = &e["supplied_result"];
            let Some((path, file)) = supplied["result"]["outputs"]
                .as_object()
                .into_iter()
                .flatten()
                .find(|(_, f)| f["object"] == registered_from)
            else {
                continue;
            };
            let Some(receipt) = supplied["receipt"].as_str() else {
                continue;
            };
            if file["bytes"].as_u64() != Some(expected_size) {
                continue;
            }
            return Some(json!({
                "seen_in": format!("experience:{call}@1"),
                "event": e["experience"],
                "command_receipt": receipt,
                "path": path,
                "object": registered_from,
                "bytes": expected_size,
            }));
        }
        None
    }

    fn resolve_write_for_rev(&mut self, rev: i64, expected_size: u64) -> Option<ResolvedWrite> {
        let (reference, call, work, actor, blob, body_ok) = {
            let row = self.version(rev)?;
            let call = row.call.clone()?;
            let work = row.work.clone()?;
            let actor = row.actor.clone()?;
            let blob = row.body["blob"].as_str()?.to_owned();
            if !row.body["path"].is_string() {
                return None;
            }
            let body_ok = row.body["owner"].as_str() == Some(actor.as_str())
                && row
                    .body
                    .get("origin_decision")
                    .is_none_or(|v| v.as_str() == Some(call.as_str()))
                && row
                    .body
                    .get("last_content_author")
                    .is_none_or(|v| v.as_str() == Some(actor.as_str()))
                && row
                    .body
                    .get("work")
                    .is_none_or(|v| v.as_str() == Some(work.as_str()));
            (row.reference.clone(), call, work, actor, blob, body_ok)
        };

        let matched = {
            let writes = self.load_invocation_writes(&call, &actor, &work);
            let mut found: Option<(i64, String, Value)> = None;
            for w in writes {
                if w.result["reference"].as_str() == Some(reference.as_str()) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((w.seq, w.tool.clone(), w.result.clone()));
                }
            }
            found?
        };
        let (seq, tool, result) = matched;
        if tool == "asset.organize" {
            if rev <= 1 {
                return None;
            }
        } else {
            if !body_ok
                || result["blob"].as_str() != Some(blob.as_str())
                || result["bytes"].as_u64() != Some(expected_size)
            {
                return None;
            }
        }

        let mut participant = json!({
            "reference": reference,
            "person": actor,
            "work": work,
            "decision": format!("experience:{call}@1"),
            "receipt": format!("experience:event-{seq}@1"),
            "tool": tool,
        });
        if tool == "asset.register" {
            let capture = result
                .get("previous_capture")
                .filter(|v| v.is_object())
                .cloned()
                .or_else(|| {
                    let reg_from = result["registered_from"].as_str()?;
                    self.find_observed_capture(&call, &actor, reg_from, expected_size)
                });
            if let Some(witness) = capture {
                participant["command_capture"] = witness;
            }
        }
        Some(ResolvedWrite { tool, participant })
    }

    fn walk_organize_origin(
        &mut self,
        start_rev: i64,
        expected_blob: &str,
        expected_size: u64,
    ) -> Value {
        for r in (1..=start_rev).rev() {
            let matches_blob = self
                .version(r)
                .is_some_and(|v| v.body["blob"].as_str() == Some(expected_blob));
            if !matches_blob {
                return Value::Null;
            }
            let Some(write) = self.resolve_write_for_rev(r, expected_size) else {
                return Value::Null;
            };
            if write.tool != "asset.organize" {
                return write.participant;
            }
        }
        Value::Null
    }
}

fn load_version_row(db: &Connection, id: &str, rev: i64) -> Result<Option<VersionRow>, String> {
    let mut stmt = db
        .prepare_cached(
            "SELECT v.revision,
                    v.digest,
                    v.created,
                    strftime('%Y-%m-%d %H:%M:%S UTC', v.created, 'unixepoch'),
                    o.bytes,
                    i.id,
                    i.work,
                    i.actor
             FROM versions v
             LEFT JOIN objects o ON o.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation AND i.state = 'accepted'
             WHERE v.kind = 'asset' AND v.id = ?1 AND v.revision = ?2",
        )
        .map_err(|e| e.to_string())?;
    stmt.query_row(rusqlite::params![id, rev], |r| {
        let revision: i64 = r.get(0)?;
        let digest: String = r.get(1)?;
        let created: i64 = r.get(2)?;
        let created_utc: Option<String> = r.get(3)?;
        let bytes: Option<Vec<u8>> = r.get(4)?;
        let call: Option<String> = r.get(5)?;
        let work: Option<String> = r.get(6)?;
        let actor: Option<String> = r.get(7)?;
        let body = decode_meta_json(&digest, bytes.as_deref()).unwrap_or(Value::Null);
        Ok(VersionRow {
            reference: format!("asset:{id}@{revision}"),
            revision,
            created,
            created_utc,
            body,
            call,
            work,
            actor,
        })
    })
    .optional()
    .map_err(|e| e.to_string())
}

fn read_history_page(
    db: &Connection,
    focus: &str,
    offset: Option<usize>,
    page_size: usize,
) -> Result<Value, String> {
    if page_size == 0 {
        return Err("Use a positive file history page size".into());
    }
    let (id, focus_rev) = parse_asset_ref(focus)?;

    // 1. Single upfront count + offset query (computes exact page_offset before fetching rows).
    let (total, selected_offset, found): (i64, i64, i64) = db
        .query_row(
            "SELECT count(*),
                    count(CASE WHEN revision > ?2 THEN 1 END),
                    coalesce(max(CASE WHEN revision = ?2 THEN 1 ELSE 0 END), 0)
             FROM versions
             WHERE kind = 'asset' AND id = ?1",
            rusqlite::params![id, focus_rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    if found == 0 {
        return Err("This exact shared file revision is unavailable".into());
    }
    let page_offset = match offset {
        Some(o) => o,
        None => (selected_offset.max(0) as usize / page_size) * page_size,
    };

    // 2. Single indexed PK head lookup.
    let head: Option<String> = db
        .query_row(
            "SELECT h.revision, h.digest, o.bytes
             FROM heads h
             JOIN versions v
               ON v.kind = h.kind AND v.id = h.id AND v.revision = h.revision AND v.digest = h.digest
             LEFT JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'asset' AND h.id = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM versions newer
                   WHERE newer.kind = h.kind AND newer.id = h.id AND newer.revision > v.revision
               )",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?
        .and_then(|(rev, digest, bytes)| {
            decode_meta_json(&digest, bytes.as_deref()).map(|_| format!("asset:{id}@{rev}"))
        });

    // 3. Fetch the page rows (with UTC timestamp + accepted invocation) in ONE query.
    let mut page_stmt = db
        .prepare(
            "SELECT v.revision,
                    v.digest,
                    v.created,
                    strftime('%Y-%m-%d %H:%M:%S UTC', v.created, 'unixepoch'),
                    o.bytes,
                    i.id,
                    i.work,
                    i.actor
             FROM versions v
             LEFT JOIN objects o ON o.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation AND i.state = 'accepted'
             WHERE v.kind = 'asset' AND v.id = ?1
             ORDER BY v.revision DESC
             LIMIT ?2 OFFSET ?3",
        )
        .map_err(|e| e.to_string())?;
    let fetched: Vec<VersionRow> = page_stmt
        .query_map(
            rusqlite::params![
                id,
                i64::try_from(page_size).unwrap_or(i64::MAX),
                i64::try_from(page_offset).unwrap_or(i64::MAX),
            ],
            |r| {
                let revision: i64 = r.get(0)?;
                let digest: String = r.get(1)?;
                let created: i64 = r.get(2)?;
                let created_utc: Option<String> = r.get(3)?;
                let bytes: Option<Vec<u8>> = r.get(4)?;
                let call: Option<String> = r.get(5)?;
                let work: Option<String> = r.get(6)?;
                let actor: Option<String> = r.get(7)?;
                let body = decode_meta_json(&digest, bytes.as_deref()).unwrap_or(Value::Null);
                Ok(VersionRow {
                    reference: format!("asset:{id}@{revision}"),
                    revision,
                    created,
                    created_utc,
                    body,
                    call,
                    work,
                    actor,
                })
            },
        )
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;

    let page_revs: Vec<i64> = fetched.iter().map(|r| r.revision).collect();
    let min_rev = page_revs.last().copied();
    let mut versions: HashMap<i64, Option<VersionRow>> = HashMap::with_capacity(fetched.len() + 1);
    for row in fetched {
        versions.insert(row.revision, Some(row));
    }
    if let Some(min_r) = min_rev.filter(|&r| r > 1) {
        if let std::collections::hash_map::Entry::Vacant(slot) = versions.entry(min_r - 1) {
            let pred = load_version_row(db, id, min_r - 1)?;
            slot.insert(pred);
        }
    }

    let mut resolver = PageResolver {
        db,
        id,
        versions,
        blobs: HashMap::new(),
        invocation_writes: HashMap::new(),
        snapshots: HashMap::new(),
    };

    // Walk page ascending so contiguous asset.organize chains inherit content_origin in O(1).
    let mut out_rows = Vec::with_capacity(page_revs.len());
    let mut last_rev: Option<i64> = None;
    let mut last_blob: Option<String> = None;
    let mut last_origin = Value::Null;

    for &rev in page_revs.iter().rev() {
        let _ = resolver.version(rev);
        if rev > 1 {
            let _ = resolver.version(rev - 1);
        }
        let Some(file_body) = resolver
            .versions
            .get(&rev)
            .and_then(Option::as_ref)
            .map(|f| f.body.clone())
        else {
            // Gracefully emit a missing-revision node instead of panicking on missing/corrupt gaps.
            let prior = (rev > 1)
                .then(|| resolver.versions.get(&(rev - 1)).and_then(Option::as_ref))
                .flatten();
            let prior_ref = prior.map(|p| p.reference.clone());
            let prior_path = prior.and_then(|p| p.body["path"].as_str().map(str::to_owned));
            let reference = format!("asset:{id}@{rev}");
            last_rev = None;
            last_blob = None;
            last_origin = Value::Null;
            out_rows.push(json!({
                "reference": reference,
                "revision": rev,
                "selected": rev == focus_rev,
                "current": false,
                "current_reference": head,
                "created": 0,
                "created_utc": Value::Null,
                "path": Value::Null,
                "retired": false,
                "record_verified": false,
                "bytes_verified": false,
                "bytes": Value::Null,
                "sha256": Value::Null,
                "media": Value::Null,
                "tool": Value::Null,
                "editor": Value::Null,
                "content_origin": Value::Null,
                "previous": prior_ref,
                "missing": true,
                "changes": {
                    "content": "unknown",
                    "previous_path": prior_path,
                    "previous_bytes": Value::Null,
                    "bytes_delta": Value::Null,
                    "fields": [],
                },
            }));
            continue;
        };
        let (
            reference,
            created,
            created_utc,
            body_is_object,
            path,
            retired,
            blob,
            blob_meta,
            prior_ref,
            prior_path,
            prior_blob,
            prior_size,
            changed_fields,
        ) = {
            let blob_meta = resolver.blob_meta(&file_body);
            let prior_body = (rev > 1)
                .then(|| {
                    resolver
                        .versions
                        .get(&(rev - 1))
                        .and_then(Option::as_ref)
                        .map(|p| p.body.clone())
                })
                .flatten();
            let prior_size = prior_body
                .as_ref()
                .and_then(|pb| resolver.blob_meta(pb).map(|(sz, _)| sz));
            let Some(file) = resolver.versions.get(&rev).and_then(Option::as_ref) else {
                continue;
            };
            let prior = (rev > 1)
                .then(|| resolver.versions.get(&(rev - 1)).and_then(Option::as_ref))
                .flatten();
            let is_empty_meta = |v: Option<&Value>| -> bool {
                match v {
                    None | Some(Value::Null) => true,
                    Some(Value::String(s)) => s.trim().is_empty(),
                    Some(Value::Array(a)) => a.is_empty(),
                    Some(Value::Object(m)) => m.is_empty(),
                    _ => false,
                }
            };
            let changed_fields: Vec<&'static str> = prior
                .filter(|p| p.body.is_object() && file.body.is_object())
                .map(|p| {
                    PUBLIC_FIELDS
                        .iter()
                        .copied()
                        .filter(|key| {
                            let a = p.body.get(*key);
                            let b = file.body.get(*key);
                            if is_empty_meta(a) && is_empty_meta(b) {
                                false
                            } else {
                                a != b
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            (
                file.reference.clone(),
                file.created,
                file.created_utc.clone(),
                file.body.is_object(),
                file.body["path"].as_str().map(str::to_owned),
                file.body["retired"].as_bool().unwrap_or(false),
                file.body["blob"].as_str().map(str::to_owned),
                blob_meta,
                prior.map(|p| p.reference.clone()),
                prior.and_then(|p| p.body["path"].as_str().map(str::to_owned)),
                prior.and_then(|p| p.body["blob"].as_str().map(str::to_owned)),
                prior_size,
                changed_fields,
            )
        };

        let size = blob_meta.as_ref().map(|(sz, _)| *sz);
        let media = blob_meta.as_ref().map(|(_, m)| m.as_str());
        let changes_content = match (size, prior_ref.is_some(), prior_size) {
            (Some(_), false, _) if rev == 1 => "created",
            (Some(_), true, Some(_)) if prior_blob.is_some() && prior_blob == blob => "unchanged",
            (Some(_), true, Some(_)) => "changed",
            _ => "unknown",
        };

        let mut editor = Value::Null;
        let mut origin = Value::Null;
        if let Some(sz) = size {
            if let Some(write) = resolver.resolve_write_for_rev(rev, sz) {
                if write.tool == "asset.organize" {
                    editor = write.participant;
                    let same_blob_as_last = last_rev == Some(rev - 1) && last_blob == blob;
                    if same_blob_as_last {
                        origin = last_origin.clone();
                    } else if let Some(b) = blob.as_deref() {
                        origin = resolver.walk_organize_origin(rev - 1, b, sz);
                    }
                } else {
                    origin = write.participant;
                    editor = origin.clone();
                }
            }
        }
        last_rev = Some(rev);
        last_blob = blob.clone();
        last_origin = origin.clone();

        let pegboard = file_body
            .get("pegboard")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(Value::Null);
        let bytes_delta: Option<i64> = match (size, prior_size) {
            (Some(cur), Some(prev)) => i64::try_from(i128::from(cur) - i128::from(prev)).ok(),
            _ => None,
        };
        out_rows.push(json!({
            "reference": reference,
            "revision": rev,
            "selected": rev == focus_rev,
            "current": head.as_deref() == Some(reference.as_str()),
            "current_reference": head,
            "created": created,
            "created_utc": created_utc,
            "path": path,
            "retired": retired,
            "pegboard": pegboard,
            "record_verified": body_is_object,
            "bytes_verified": size.is_some(),
            "bytes": size,
            "sha256": size.and(blob.as_deref()),
            "media": media,
            "tool": editor["tool"],
            "editor": editor,
            "content_origin": origin,
            "previous": prior_ref,
            "changes": {
                "content": changes_content,
                "previous_path": prior_path,
                "previous_bytes": prior_size,
                "bytes_delta": bytes_delta,
                "fields": changed_fields,
            },
        }));
    }
    out_rows.reverse();

    let active_warnings = ai_personas::neural::asset_feedback::active_warnings(db, id)
        .unwrap_or_default();

    Ok(json!({
        "reference": focus,
        "current_reference": head,
        "selected_offset": selected_offset,
        "total": total,
        "offset": page_offset,
        "page_size": page_size,
        "active_warnings": active_warnings,
        "rows": out_rows,
    }))
}

struct Read<T> {
    pending: Option<mpsc::Receiver<Result<T, String>>>,
    result: Option<Result<Arc<T>, String>>,
}
impl<T> Default for Read<T> {
    fn default() -> Self {
        Self {
            pending: None,
            result: None,
        }
    }
}
impl<T: Send + 'static> Read<T> {
    fn start(
        &mut self,
        ctx: &egui::Context,
        read: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read());
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(v) => v,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("The file history reader stopped.".into()),
        };
        self.pending = None;
        self.result = Some(result.map(Arc::new));
        true
    }
}

#[derive(Clone)]
enum Target {
    File(String),
    Activity(String),
    Delivery(String),
}

#[derive(Clone)]
struct Origin {
    editor: Option<Tool>,
    asset: String,
    person: String,
    work: String,
    profile: people::ProfileView,
    edition: Option<String>,
    package: Option<delivery_desk::ReturnTo>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    #[default]
    Changes,
    Preview,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PreviewSide {
    #[default]
    Selected,
    Previous,
}

struct PreparedPreview {
    reference: String,
    input: RenderInput,
    rendered: Result<RenderOutcome, String>,
    provenance: Option<ProvenanceBadge>,
}

struct CachedPreview {
    input: RenderInput,
    outcome: RenderOutcome,
    provenance: Option<ProvenanceBadge>,
}

type PendingPreviewRx = (u64, mpsc::Receiver<(u64, Result<PreparedPreview, String>)>);

#[derive(Default)]
struct PreviewSlot {
    target_ref: String,
    loaded_ref: String,
    serial: u64,
    pending: Option<PendingPreviewRx>,
    error: Option<String>,
    lru: VecDeque<(String, CachedPreview)>,
}

impl PreviewSlot {
    fn stash(&mut self, reference: String, cached: CachedPreview) {
        if reference.is_empty() {
            return;
        }
        self.lru.retain(|(k, _)| k != &reference);
        while self.lru.len() >= PREVIEW_LRU_CAP {
            self.lru.pop_front();
        }
        self.lru.push_back((reference, cached));
    }

    fn take_cached(&mut self, reference: &str) -> Option<CachedPreview> {
        let pos = self.lru.iter().position(|(k, _)| k == reference)?;
        self.lru.remove(pos).map(|(_, v)| v)
    }

    fn poll(&mut self) -> Option<Result<PreparedPreview, String>> {
        let (expected_serial, rx) = self.pending.as_ref()?;
        let expected_serial = *expected_serial;
        match rx.try_recv() {
            Ok((serial, res)) => {
                self.pending = None;
                if serial == expected_serial {
                    Some(res)
                } else {
                    None
                }
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                Some(Err("The inline preview worker stopped.".into()))
            }
        }
    }
}

struct DiffPanelState {
    view: DiffView,
    query: String,
    copied_until: f64,
}

impl DiffPanelState {
    fn new(view: DiffView) -> Self {
        Self {
            view,
            query: String::new(),
            copied_until: 0.0_f64,
        }
    }
}

pub(super) struct History {
    visible: bool,
    opened: String,
    opened_path: String,
    selected: String,
    origin: Option<Origin>,
    target: Option<Target>,
    page: Read<Value>,
    generation: u64,
    comparison: compare::ComparisonSlot,
    diff_view: Option<(String, String, DiffPanelState)>,
    detail_tab: DetailTab,
    tab_user_chosen: bool,
    default_tab_applied_for: String,
    preview_side: PreviewSide,
    preview: PreviewSlot,
    preview_shell: ViewerShell,
    show_list: bool,
    uses: deliveries::Uses,
}

impl Default for History {
    fn default() -> Self {
        Self {
            visible: false,
            opened: String::new(),
            opened_path: String::new(),
            selected: String::new(),
            origin: None,
            target: None,
            page: Default::default(),
            generation: 0,
            comparison: Default::default(),
            diff_view: None,
            detail_tab: DetailTab::default(),
            tab_user_chosen: false,
            default_tab_applied_for: String::new(),
            preview_side: PreviewSide::default(),
            preview: Default::default(),
            preview_shell: ViewerShell::new()
                .with_id_salt("file-history-inline-preview")
                .with_deferred_switch(true)
                .with_chrome(ShellChrome::BodyOnly),
            show_list: false,
            uses: Default::default(),
        }
    }
}

fn probe_for_preview_default(path: &str, media: Option<&str>) -> FileProbe {
    let mut probe = probe_stat(path, 0, media);
    if matches!(
        probe.confidence,
        ProbeConfidence::TextFallback | ProbeConfidence::BinaryFallback
    ) && !probe.ext.is_empty()
    {
        probe.format_id = probe.ext.clone();
    }
    probe
}

fn has_rich_inline_offer(probe: &FileProbe) -> bool {
    RendererRegistry::standard()
        .match_all(probe, INLINE_PREVIEW_PROFILE)
        .first()
        .is_some_and(|offer| {
            matches!(
                offer.group,
                RendererGroup::Primary | RendererGroup::Visual | RendererGroup::Structured
            )
        })
}

fn is_preview_first_path(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "md" | "markdown"
            | "mdx"
            | "mdown"
            | "html"
            | "htm"
            | "xhtml"
            | "ipynb"
            | "pdf"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "epub"
    ) || is_visual_media_path(path)
    {
        return true;
    }
    has_rich_inline_offer(&probe_for_preview_default(path, None))
}

fn is_visual_media_path(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "svg"
    )
}

fn is_binary_media(path: &str, media: Option<&str>) -> bool {
    let probe = probe_stat(path, 0, media);
    if !probe.is_text
        || matches!(
            probe.ext.as_str(),
            "dst"
                | "dwg"
                | "xls"
                | "doc"
                | "ppt"
                | "exr"
                | "jxl"
                | "jp2"
                | "tga"
                | "iso"
                | "deb"
                | "rpm"
                | "cab"
                | "lz"
                | "lzma"
        )
    {
        return true;
    }
    let Some(m) = media else {
        return false;
    };
    let base = m
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    (base.starts_with("image/") && !base.ends_with("+xml"))
        || base.starts_with("audio/")
        || base.starts_with("video/")
        || base.starts_with("font/")
        || matches!(
            base.as_str(),
            "application/pdf"
                | "application/zip"
                | "application/wasm"
                | "application/gzip"
                | "application/x-gzip"
                | "application/x-tar"
                | "application/zstd"
                | "application/x-bzip2"
                | "application/x-xz"
                | "application/x-7z-compressed"
                | "application/vnd.rar"
                | "application/x-rar-compressed"
                | "application/vnd.sqlite3"
                | "application/x-sqlite3"
                | "application/epub+zip"
        )
}

enum Action {
    Select(String),
    Page(usize),
    Open(Target),
    Print { reference: String, path: String },
    Preview(PreviewSide),
    RetryHistory,
    RetryComparison,
    RetryPreview,
}

fn load_and_render_revision(
    root: &Path,
    reference: &str,
    preferred_id: Option<String>,
) -> Result<PreparedPreview, String> {
    let db = open_readonly(root)?;
    let record = ai_personas::neural::store::exact(&db, reference).map_err(|e| e.to_string())?;
    if record.reference.kind != "asset" || record.reference.handle() != reference {
        return Err("An exact retained file revision is required.".into());
    }
    let path = record.body["path"].as_str().unwrap_or(reference);
    let digest = record.body["blob"]
        .as_str()
        .ok_or_else(|| "This revision has no retained byte reference.".to_owned())?;
    let (byte_len, media): (i64, String) = db
        .query_row(
            "SELECT length(bytes), media FROM objects WHERE digest=?1",
            [digest],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "The retained bytes for this revision are unavailable.".to_owned())?;
    let byte_len = u64::try_from(byte_len).unwrap_or(0);
    if byte_len > INLINE_PREVIEW_MAX_BYTES {
        return Err(format!(
            "This revision is {} (inline preview is bounded at {}). Open the exact file in the full viewer to inspect it.",
            size(byte_len),
            size(INLINE_PREVIEW_MAX_BYTES),
        ));
    }
    let (bytes, _projected) = data::preview_bytes(&db, digest).map_err(|e| e.to_string())?;
    let display_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
        .to_owned();
    let input = RenderInput::from_bytes(
        display_name,
        bytes,
        (!media.is_empty()).then_some(media.as_str()),
    );
    let rendered = RendererRegistry::standard().render_with_fallback(
        &input,
        preferred_id.as_deref(),
        INLINE_PREVIEW_PROFILE,
    );
    Ok(PreparedPreview {
        reference: reference.to_owned(),
        input,
        rendered,
        provenance: Some(ProvenanceBadge::verified(digest)),
    })
}

impl History {
    fn read_page(&mut self, ctx: &egui::Context, root: &Path, offset: Option<usize>) {
        let focus = if offset.is_some() {
            &self.opened
        } else {
            &self.selected
        }
        .clone();
        let root = root.to_owned();
        self.page.start(ctx, move || {
            let db = open_readonly(&root)?;
            read_history_page(&db, &focus, offset, PAGE)
        });
    }

    fn sync_diff_view(&mut self) {
        let Some(Ok(comp)) = &self.comparison.result else {
            return;
        };
        let key_matches = self
            .diff_view
            .as_ref()
            .is_some_and(|(a, b, _)| *a == comp.before.reference && *b == comp.after.reference);
        if key_matches {
            return;
        }
        if let compare::Content::Lines { rows, .. } = &comp.content {
            let diff = DiffView::from_aligned_lines(
                comp.after.path.clone(),
                rows.iter().map(|l| (l.old, l.new, l.text.clone(), l.gap)),
            )
            .with_toolbar(false)
            .with_single_file_header(false)
            // Content::Lines compares complete files within INLINE_BYTES (1 MiB), never a 16 MiB
            // byte-prefix truncated diff; per-line shortening (`shortened`) has its own muted note.
            .with_truncated(false)
            .with_id_salt(format!(
                "file-history-diff-{}-{}",
                comp.before.reference, comp.after.reference
            ));
            self.diff_view = Some((
                comp.before.reference.clone(),
                comp.after.reference.clone(),
                DiffPanelState::new(diff),
            ));
        } else {
            self.diff_view = None;
        }
    }

    fn poll_inline_preview(&mut self) {
        let Some(res) = self.preview.poll() else {
            return;
        };
        match res {
            Ok(prepared) => {
                self.preview_shell.open_prepared(
                    prepared.input,
                    prepared.rendered,
                    INLINE_PREVIEW_PROFILE,
                );
                self.preview_shell.set_provenance(prepared.provenance);
                self.preview.loaded_ref = prepared.reference;
                self.preview.error = None;
            }
            Err(err) => {
                self.preview_shell.clear();
                self.preview.loaded_ref.clear();
                self.preview.error = Some(err);
            }
        }
    }

    fn sync_inline_preview(&mut self, ctx: &egui::Context, root: &Path) {
        self.poll_inline_preview();
        if self.detail_tab != DetailTab::Preview {
            return;
        }
        let prev_ref: Option<String> = self
            .page
            .result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|p| rows(p).iter().find(|r| r["reference"] == self.selected))
            .and_then(|r| r["previous"].as_str().map(str::to_owned));
        let target_ref = match self.preview_side {
            PreviewSide::Previous => prev_ref.unwrap_or_else(|| self.selected.clone()),
            PreviewSide::Selected => self.selected.clone(),
        };
        if target_ref.is_empty() || self.preview.target_ref == target_ref {
            return;
        }

        if !self.preview.loaded_ref.is_empty() && self.preview.loaded_ref != target_ref {
            if let Some((input, outcome, provenance)) = self.preview_shell.take_prepared() {
                let old_ref = std::mem::take(&mut self.preview.loaded_ref);
                self.preview.stash(
                    old_ref,
                    CachedPreview {
                        input,
                        outcome,
                        provenance,
                    },
                );
            } else {
                self.preview.loaded_ref.clear();
            }
        }

        if let Some(cached) = self.preview.take_cached(&target_ref) {
            self.preview.serial = self.preview.serial.wrapping_add(1);
            self.preview.pending = None;
            self.preview.error = None;
            self.preview.target_ref = target_ref.clone();
            self.preview.loaded_ref = target_ref;
            self.preview_shell.open_prepared(
                cached.input,
                Ok(cached.outcome),
                INLINE_PREVIEW_PROFILE,
            );
            self.preview_shell.set_provenance(cached.provenance);
            return;
        }

        self.preview.serial = self.preview.serial.wrapping_add(1);
        let serial = self.preview.serial;
        self.preview.target_ref = target_ref.clone();
        self.preview.loaded_ref.clear();
        self.preview.error = None;
        self.preview_shell.clear();

        let (tx, rx) = mpsc::channel();
        self.preview.pending = Some((serial, rx));
        let root_owned = root.to_owned();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let res = load_and_render_revision(&root_owned, &target_ref, None);
            let _ = tx.send((serial, res));
            ctx_clone.request_repaint();
        });
        ctx.request_repaint();
    }

    pub(super) fn switch_inline_preview_renderer(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        renderer_id: String,
    ) {
        let target_ref = if !self.preview.target_ref.is_empty() {
            self.preview.target_ref.clone()
        } else {
            self.selected.clone()
        };
        if target_ref.is_empty() {
            return;
        }
        self.preview.lru.retain(|(k, _)| k != &target_ref);
        let cached_input = self.preview_shell.input().cloned();
        let cached_prov = self.preview_shell.provenance.clone();

        self.preview.serial = self.preview.serial.wrapping_add(1);
        let serial = self.preview.serial;
        self.preview.target_ref = target_ref.clone();
        self.preview.loaded_ref.clear();
        self.preview.error = None;

        let (tx, rx) = mpsc::channel();
        self.preview.pending = Some((serial, rx));
        let root_owned = root.to_owned();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let res = match cached_input {
                Some(input) => {
                    let rendered = RendererRegistry::standard().render_with_fallback(
                        &input,
                        Some(renderer_id.as_str()),
                        INLINE_PREVIEW_PROFILE,
                    );
                    Ok(PreparedPreview {
                        reference: target_ref,
                        input,
                        rendered,
                        provenance: cached_prov,
                    })
                }
                None => load_and_render_revision(&root_owned, &target_ref, Some(renderer_id)),
            };
            let _ = tx.send((serial, res));
            ctx_clone.request_repaint();
        });
        ctx.request_repaint();
    }

    pub(super) fn is_open(&self) -> bool {
        self.visible
    }

    pub(super) fn find_is_open(&self) -> bool {
        self.visible && self.preview_shell.find_open
    }

    fn observe(&mut self, ctx: &egui::Context, root: &Path, assets: &[Value], generation: u64) {
        if self.page.poll() {
            if let Some(Ok(page)) = &self.page.result {
                let rows = page["rows"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if let Some(path) = rows
                    .iter()
                    .find(|r| r["reference"] == self.opened)
                    .and_then(|r| r["path"].as_str())
                {
                    self.opened_path = path.into();
                }
                if !rows.iter().any(|r| r["reference"] == self.selected) {
                    if let Some(first) = rows.first() {
                        self.selected = s(first, "reference").into();
                    }
                }
            }
        }
        if self.generation != generation && self.page.pending.is_none() {
            self.generation = generation;
            if let Some(Ok(page)) = &self.page.result {
                let current = s(page, "current_reference");
                // An unrelated activity update must not interrupt reading a difference.
                let logical = self.opened.rsplit_once('@').map(|(id, _)| id);
                if assets.iter().any(|a| {
                    a["current"] == true
                        && a["reference"] != current
                        && s(a, "reference").rsplit_once('@').map(|(id, _)| id) == logical
                }) {
                    self.read_page(ctx, root, None);
                }
            }
        }
        if self.comparison.poll() {
            self.sync_diff_view();
        }
        let row = self
            .page
            .result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|p| rows(p).iter().find(|r| r["reference"] == self.selected));
        let pair = row.and_then(|r| {
            Some((
                r["previous"].as_str()?.to_owned(),
                s(r, "reference").to_owned(),
            ))
        });
        let row_path = row
            .and_then(|r| r["path"].as_str())
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.opened_path)
            .to_owned();
        let row_media = row
            .and_then(|r| r["media"].as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        let has_row = row.is_some();
        let has_prev = pair.is_some();
        let change = row.map(|r| s(&r["changes"], "content").to_owned());

        // Default to Diff (`DetailTab::Changes`) whenever a revision has a predecessor
        // and changed content; keep Preview default only on Rev 1 or unchanged/binary revisions.
        if !self.tab_user_chosen
            && !self.selected.is_empty()
            && self.default_tab_applied_for != self.selected
            && has_row
        {
            self.default_tab_applied_for = self.selected.clone();
            let media_opt = row_media.as_deref();
            let has_changed_diff = has_prev && change.as_deref() == Some("changed");
            let preview_first = if has_changed_diff
                && (!is_binary_media(&row_path, media_opt) || is_visual_media_path(&row_path))
            {
                false
            } else {
                is_preview_first_path(&row_path)
                    || media_opt.is_some_and(|m| {
                        has_rich_inline_offer(&probe_for_preview_default(&row_path, Some(m)))
                    })
                    || (!has_prev && is_binary_media(&row_path, media_opt))
            };
            self.detail_tab = if preview_first {
                DetailTab::Preview
            } else {
                DetailTab::Changes
            };
        }

        let prev_comparing = self.comparison.comparing.clone();
        self.comparison.sync(ctx, root, pair, change);
        if self.comparison.comparing != prev_comparing {
            self.diff_view = None;
        }
        // When a binary/oversized comparison yields Content::Summary (no line diff and no
        // visual ImageDiff), automatically switch to Inline preview unless user opted out.
        if !self.tab_user_chosen && self.detail_tab == DetailTab::Changes {
            if let Some(Ok(comp)) = &self.comparison.result {
                if matches!(comp.content, compare::Content::Summary(_))
                    || (is_visual_media_path(&comp.after.path)
                        && matches!(comp.content, compare::Content::Identical))
                {
                    self.detail_tab = DetailTab::Preview;
                }
            }
        }
        self.sync_diff_view();
        self.sync_inline_preview(ctx, root);
    }
}

fn rows(page: &Value) -> &[Value] {
    page["rows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

impl App {
    pub(super) fn open_file_history(&mut self, ctx: &egui::Context, reference: &str) {
        self.print_preview = None;
        let package = match self.tool {
            Some(Tool::Delivery) => Some(delivery_desk::ReturnTo {
                package: self.layout.delivery.clone(),
                work: self.work.clone(),
                file: reference.into(),
            }),
            Some(Tool::Artifacts) => self.delivery_desk.return_for(&self.selected_reference),
            _ => None,
        };
        let origin = Origin {
            editor: self.tool,
            asset: self.selected_reference.clone(),
            person: self.persona.clone(),
            work: self.work.clone(),
            profile: self.profile_view,
            edition: match self.tool {
                Some(Tool::Delivery) => Some(self.layout.delivery.clone()),
                Some(Tool::Artifacts) if self.selected_reference == reference => {
                    self.preview_package.clone()
                }
                _ => None,
            },
            package,
        };
        self.file_history = History {
            visible: true,
            opened: reference.into(),
            selected: reference.into(),
            origin: Some(origin),
            generation: self.home_index.generation,
            preview_shell: ViewerShell::new()
                .with_id_salt("file-history-inline-preview")
                .with_deferred_switch(true)
                .with_chrome(ShellChrome::BodyOnly),
            ..Default::default()
        };
        self.file_history.read_page(ctx, &self.root, None);
    }

    pub(super) fn file_history_return(&mut self, ui: &mut Ui) {
        if self.file_history.visible {
            return;
        }
        let matches = match &self.file_history.target {
            Some(Target::File(r)) => {
                self.tool == Some(Tool::Artifacts) && self.selected_reference == *r
            }
            Some(Target::Activity(w)) => self.tool == Some(Tool::Activity) && self.work == *w,
            Some(Target::Delivery(r)) => {
                (self.tool == Some(Tool::Delivery) && self.layout.delivery == *r)
                    || (self.tool == Some(Tool::Artifacts) && self.selected_reference == *r)
            }
            None => return,
        };
        if !matches {
            self.file_history.target = None;
            return;
        }
        if !ui.link("← Back to file history").clicked() {
            return;
        }
        self.print_preview = None;
        let Some(origin) = self.file_history.origin.clone() else {
            return;
        };
        self.persona = origin.person;
        self.work = origin.work;
        self.tool = origin.editor;
        match origin.editor {
            Some(Tool::Delivery) => {
                if let Some(package) = &origin.package {
                    self.return_to_issued_file(package);
                }
            }
            Some(Tool::Artifacts) => {
                if self.selected_reference != origin.asset || self.preview_package != origin.edition
                {
                    let selected = origin
                        .edition
                        .map(|edition| self.issued_selection(edition, &origin.asset));
                    self.open_named_resource(ui.ctx(), origin.asset.clone(), selected);
                }
                self.delivery_desk.set_return(&origin.asset, origin.package);
            }
            Some(Tool::Profile) => self.profile_view = origin.profile,
            _ => {}
        }
        self.file_history.visible = true;
        self.file_history.target = None;
    }

    pub(super) fn file_history_window(&mut self, ctx: &egui::Context) {
        if !self.file_history.visible {
            return;
        }
        self.file_history.observe(
            ctx,
            &self.root,
            &self.snapshot.assets,
            self.home_index.generation,
        );
        let mut action = None;
        let id = egui::Id::new("retained-file-history");
        let scrim_id = id.with("scrim");
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let viewport = ctx.content_rect();
        let tight = viewport.width() < 420.0_f32 || viewport.height() < 360.0_f32;
        let margin: i8 = if tight { 8 } else { 16 };
        let outer_pad = if tight { 12.0_f32 } else { 44.0_f32 };
        let sheet_w = (viewport.width() - outer_pad).clamp(220.0_f32, 1220.0_f32);
        let sheet_h = (viewport.height() * 0.82_f32)
            .clamp(240.0_f32, (viewport.height() - 24.0_f32).max(240.0_f32));
        let inner_w = (sheet_w - 2.0_f32 * f32::from(margin)).max(180.0_f32);
        let inner_h = (sheet_h - 2.0_f32 * f32::from(margin)).max(180.0_f32);

        let scrim_layer = egui::LayerId::new(egui::Order::Foreground, scrim_id);
        let modal_layer = egui::LayerId::new(egui::Order::Foreground, id);
        let scrim = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(scrim_layer, modal_layer);
        // Keep the scrim+modal pair above any open Studio tool sheet (e.g., when
        // File History re-opens from an already-focused Files sheet on the same
        // frame the sheet moved to top) without stealing z-order from higher modals.
        let behind_tool_sheet = ctx.memory(|m| {
            let areas = m.areas();
            let mut seen_scrim = false;
            m.layer_ids().any(|layer| {
                if layer == scrim_layer {
                    seen_scrim = true;
                    false
                } else {
                    seen_scrim
                        && layer.order == egui::Order::Foreground
                        && areas.is_visible(&layer)
                        && [
                            "stage-tool-sheet",
                            "stage-tool-sheet-canvas",
                            "stage-tool-sheet-persona",
                            "stage-tool-sheet-usage",
                        ]
                        .into_iter()
                        .any(|sheet| layer.id == egui::Id::new(sheet))
                }
            })
        });
        if behind_tool_sheet {
            ctx.move_to_top(scrim_layer);
        }
        let p = theme::Palette::new(self.layout.dark);
        let dark = self.layout.dark;
        let mut closed = false;

        let modal_area = egui::Area::new(id)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .constrain_to(viewport.shrink(4.0_f32))
            .show(ctx, |ui| {
                let frame_resp = design::modal_frame(
                    p,
                    design::ModalSurface::Canvas,
                    10,
                    egui::Margin::same(margin),
                )
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    if self.file_history_contents(ui, inner_w, inner_h, &mut action) {
                        closed = true;
                    }
                })
                .response;
                design::specimen_card_chrome(
                    ui.painter(),
                    frame_resp.rect,
                    10.0_f32,
                    None,
                    p,
                    dark,
                );
                frame_resp.rect
            });
        let modal_rect = modal_area.inner.union(modal_area.response.rect);

        let operator_desk_open = ctx.memory(|m| {
            let desk_layer =
                egui::LayerId::new(egui::Order::Foreground, egui::Id::new("operator-desk"));
            m.areas().visible_layer_ids().contains(&desk_layer)
        });
        let scrim_dismiss = scrim.clicked()
            && ctx
                .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                .is_none_or(|pos| !modal_rect.contains(pos));
        // Escape check runs after ViewerShell so its Find bar consumes Escape first.
        if !closed
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && !self.workspace_find.open
            && self.dialog.is_none()
            && !self.command_bench.open
            && !operator_desk_open
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && (scrim_dismiss
                || (!ctx.wants_keyboard_input()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))))
        {
            closed = true;
        }
        if closed {
            self.file_history = Default::default();
            return;
        }

        match action {
            Some(Action::Select(r)) => {
                let here = self
                    .file_history
                    .page
                    .result
                    .as_ref()
                    .and_then(|p| p.as_ref().ok())
                    .is_some_and(|page| rows(page).iter().any(|row| row["reference"] == r));
                self.file_history.selected = r;
                self.file_history.preview_side = PreviewSide::Selected;
                self.file_history.tab_user_chosen = false;
                self.file_history.default_tab_applied_for.clear();
                self.file_history.show_list = false;
                if !here {
                    self.file_history.read_page(ctx, &self.root, None);
                } else if self.file_history.detail_tab == DetailTab::Preview {
                    self.file_history.sync_inline_preview(ctx, &self.root);
                }
                ctx.request_repaint();
            }
            Some(Action::Page(offset)) => {
                self.file_history.read_page(ctx, &self.root, Some(offset))
            }
            Some(Action::Preview(side)) => {
                self.file_history.detail_tab = DetailTab::Preview;
                self.file_history.tab_user_chosen = true;
                self.file_history.preview_side = side;
                self.file_history.sync_inline_preview(ctx, &self.root);
                ctx.request_repaint();
            }
            Some(Action::RetryHistory) => self.file_history.read_page(ctx, &self.root, None),
            Some(Action::RetryComparison) => {
                self.file_history.comparison.retry();
                self.file_history.diff_view = None;
                ctx.request_repaint();
            }
            Some(Action::RetryPreview) => {
                let target = self.file_history.preview.target_ref.clone();
                self.file_history.preview.lru.retain(|(k, _)| k != &target);
                self.file_history.preview.serial =
                    self.file_history.preview.serial.wrapping_add(1);
                self.file_history.preview.target_ref.clear();
                self.file_history.preview.loaded_ref.clear();
                self.file_history.preview.pending = None;
                self.file_history.preview.error = None;
                self.file_history.preview_shell.clear();
                self.file_history.sync_inline_preview(ctx, &self.root);
            }
            Some(Action::Print { reference, path }) => {
                self.file_history.visible = false;
                self.open_history_file(ctx, &reference);
                let package = self.preview_package.clone();
                self.open_print_preview(ctx, &reference, &path, package, None);
                self.file_history.target = Some(Target::File(reference));
            }
            Some(Action::Open(target)) => {
                self.file_history.visible = false;
                match &target {
                    Target::File(r) => self.open_history_file(ctx, r),
                    Target::Activity(work) => self.open_home_activity(work),
                    Target::Delivery(reference) => self.open_issued_package(ctx, reference),
                }
                self.file_history.target = Some(target);
            }
            None => {}
        }
    }

    fn open_history_file(&mut self, ctx: &egui::Context, reference: &str) {
        let target = self
            .file_history
            .origin
            .as_ref()
            .and_then(|o| o.package.clone());
        let selected = self
            .file_history
            .origin
            .as_ref()
            .filter(|_| self.file_history.opened == reference)
            .and_then(|o| o.edition.clone())
            .map(|edition| self.issued_selection(edition, reference));
        self.open_named_resource(ctx, reference.into(), selected);
        self.delivery_desk.set_return(reference, target);
    }
}
