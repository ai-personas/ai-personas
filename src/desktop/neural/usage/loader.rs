//! Fast two-phase SQLite loaders for selected activity usage telemetry and
//! workspace storage breakdown (with lock-free `STORAGE_BREAKDOWN_CACHE` reuse).

use super::{
    stats::{
        call_kind_from_data, file_len_mtime, is_abandoned_state, ActivityStats, CallData, CallKind,
        CompactCompletion, CompactContextResource, CompactOpenedFile, CompactReceipt,
        CompactTextEntry, CompactToolObj, KindStats, Measure, ResolvedTextAsset,
    },
    UsageProgress,
};
use eframe::egui;
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex, OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

const PHASE1_CALL_LIMIT: usize = 250;
const MAX_UNRANGED_READ_BYTES: u64 = 32_768;
const MAX_MODE_PROBES_PER_ACTOR: usize = 16;

pub(super) fn tune_read_connection(db: &Connection) {
    // data::open starts a deferred read transaction; end it so PRAGMAs like
    // temp_store and mmap_size apply cleanly, then re-pin a snapshot.
    let _ = db.execute_batch("COMMIT");
    for pragma in [
        "PRAGMA query_only = ON;",
        "PRAGMA temp_store = MEMORY;",
        "PRAGMA mmap_size = 0;",
        "PRAGMA cache_size = -2048;",
    ] {
        let _ = db.execute_batch(pragma);
    }
    let _ = db.execute_batch("BEGIN DEFERRED");
}

fn text_col<'a>(row: &'a Row<'_>, idx: usize) -> Option<&'a str> {
    match row.get_ref_unwrap(idx) {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok(),
        _ => None,
    }
}

fn blob_col<'a>(row: &'a Row<'_>, idx: usize) -> Option<&'a [u8]> {
    match row.get_ref_unwrap(idx) {
        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Some(bytes),
        _ => None,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- Fast 2-Phase Workspace Storage Loader ---

fn measured_file(path: &Path) -> Value {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => json!({"path": path, "state": "present", "bytes": meta.len()}),
        Ok(_) => json!({"path": path, "state": "not_regular_file", "bytes": null}),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            json!({"path": path, "state": "absent", "bytes": 0})
        }
        Err(e) => {
            json!({"path": path, "state": "unavailable", "bytes": null, "reason": e.to_string()})
        }
    }
}

fn staging_files(path: &Path, found: &mut Vec<Value>) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => {
            found.push(json!({
                "path": path,
                "state": "unavailable",
                "bytes": null,
                "reason": e.to_string()
            }));
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(entry) => match entry.file_type() {
                Ok(t) if t.is_dir() => staging_files(&entry.path(), found),
                Ok(t) if t.is_file() => found.push(measured_file(&entry.path())),
                Ok(_) => found.push(json!({
                    "path": entry.path(),
                    "state": "other_file_type",
                    "bytes": null
                })),
                Err(e) => found.push(json!({
                    "path": entry.path(),
                    "state": "unavailable",
                    "bytes": null,
                    "reason": e.to_string()
                })),
            },
            Err(e) => found.push(json!({
                "path": path,
                "state": "unavailable",
                "bytes": null,
                "reason": e.to_string()
            })),
        }
    }
}

fn collect_workspace_files(root: &Path) -> Result<(Vec<Value>, u64, usize), String> {
    let mut files: Vec<Value> = [
        "neural.sqlite",
        "neural.sqlite-wal",
        "neural.sqlite-shm",
        "neural.sqlite-journal",
        "runner.lock",
        ".runner-session.json",
        ".runner-workers.json",
    ]
    .iter()
    .map(|name| measured_file(&root.join(name)))
    .collect();
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if name
            .strip_prefix(".stream-")
            .is_some_and(|suffix| suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            files.push(measured_file(&entry.path()));
        }
        if (name.starts_with(".personas-init-") || name.starts_with(".personas-restore-"))
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            staging_files(&entry.path(), &mut files);
        }
    }
    let known_bytes: u64 = files.iter().filter_map(|f| f["bytes"].as_u64()).sum();
    let unknown_files = files.iter().filter(|f| f["bytes"].is_null()).count();
    Ok((files, known_bytes, unknown_files))
}

fn query_private_provider_output(db: &Connection) -> Result<Value, String> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_outputs')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let (receipts, payload_bytes): (i64, i64) = if exists {
        db.query_row(
            "SELECT count(*), coalesce(sum(length(bytes)), 0) FROM provider_outputs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?
    } else {
        (0, 0)
    };
    Ok(json!({
        "receipts": receipts,
        "payload_bytes": payload_bytes
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StorageBreakdownStamp {
    schema_version: i64,
    object_count: i64,
    object_max_rowid: i64,
    page_count: i64,
    free_pages: i64,
    sqlite_len: u64,
    sqlite_mtime: u64,
    wal_len: u64,
    wal_mtime: u64,
}

fn capture_storage_breakdown_stamp(db: &Connection, root: &Path) -> StorageBreakdownStamp {
    let page_count: i64 = db.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
    let free_pages: i64 = db
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    let schema_version: i64 = db
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .unwrap_or(0);
    let (object_count, object_max_rowid): (i64, i64) = db
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM objects",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));
    let (sqlite_len, sqlite_mtime) = file_len_mtime(&root.join("neural.sqlite"));
    let (wal_len, wal_mtime) = file_len_mtime(&root.join("neural.sqlite-wal"));
    StorageBreakdownStamp {
        schema_version,
        object_count,
        object_max_rowid,
        page_count,
        free_pages,
        sqlite_len,
        sqlite_mtime,
        wal_len,
        wal_mtime,
    }
}

#[derive(Clone)]
struct CachedStorageBreakdown {
    stamp: StorageBreakdownStamp,
    distinct_object_payload: Value,
    overlapping_payload_roles: Value,
}

static STORAGE_BREAKDOWN_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedStorageBreakdown>>> =
    OnceLock::new();

fn query_storage_role_sql(db: &Connection, sql: &str) -> Result<(u64, u64), String> {
    let (objs, bytes): (i64, i64) = db
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?;
    Ok((objs.max(0) as u64, bytes.max(0) as u64))
}

pub(super) fn load_storage_2phase(
    db: &Connection,
    root: &Path,
    sender: &Sender<UsageProgress>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    // Phase 1 (< 10 ms): disk file stats + private_provider_output + SQLite header pragmas
    let (files, known_bytes, unknown_files) = collect_workspace_files(root)?;
    let private_output = query_private_provider_output(db)?;
    let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap_or(0);
    let breakdown_stamp = capture_storage_breakdown_stamp(db, root);
    let page_count = breakdown_stamp.page_count;
    let free_pages = breakdown_stamp.free_pages;
    let observed_at = now_unix_secs();

    let mut report = json!({
        "observed_at_unix": observed_at,
        "workspace": root,
        "database_files_and_observed_staging": files,
        "known_workspace_file_bytes": known_bytes,
        "workspace_files_with_unknown_size": unknown_files,
        "sqlite_page_size": page_size,
        "sqlite_pages": page_count,
        "sqlite_free_pages": free_pages,
        "sqlite_object_page_bytes": Value::Null,
        "distinct_object_payload": Value::Null,
        "private_provider_output": private_output,
        "overlapping_payload_roles": Value::Null,
        "selected_external_files": [],
        "unmeasured": [
            "unlisted backups, exports and other copies",
            "previous peak temporary storage",
            "external working directory and caches",
            "provider-side storage"
        ]
    });

    // Fast path: reuse SQLite-aggregated storage breakdown when schema/object & file stamps match.
    let cache = STORAGE_BREAKDOWN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached_breakdown = cache.lock().ok().and_then(|guard| {
        guard
            .get(root)
            .filter(|c| c.stamp == breakdown_stamp)
            .map(|hit| {
                (
                    hit.distinct_object_payload.clone(),
                    hit.overlapping_payload_roles.clone(),
                )
            })
    });
    if let Some((distinct_object_payload, overlapping_payload_roles)) = cached_breakdown {
        report["distinct_object_payload"] = distinct_object_payload;
        report["overlapping_payload_roles"] = overlapping_payload_roles;
        if !cancel.load(Ordering::Acquire)
            && sender
                .send(UsageProgress::Complete(Arc::new(report), None))
                .is_ok()
        {
            ctx.request_repaint();
        }
        return Ok(());
    }

    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    if sender
        .send(UsageProgress::Phase1(Arc::new(report.clone()), None))
        .is_err()
    {
        return Ok(());
    }
    ctx.request_repaint();

    // Phase 2: Aggregate distinct objects & 7 role payload totals natively inside SQLite
    // (zero Rust HashMap<String, u8> allocations across large object tables).
    let (all_objects, all_bytes) =
        query_storage_role_sql(db, "SELECT COUNT(*), COALESCE(SUM(length(bytes)), 0) FROM objects")?;
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }

    const ROLE_QUERIES: [(&str, &str); 7] = [
        (
            "head_asset_content",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o2.digest, length(o2.bytes) AS len \
                FROM heads h \
                JOIN objects meta ON meta.digest = h.digest \
                JOIN objects o2 ON o2.digest = CASE WHEN json_valid(CAST(meta.bytes AS TEXT)) \
                    THEN json_extract(CAST(meta.bytes AS TEXT), '$.blob') END \
                WHERE h.kind = 'asset' \
             )",
        ),
        (
            "all_retained_asset_content",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o2.digest, length(o2.bytes) AS len \
                FROM versions v \
                JOIN objects meta ON meta.digest = v.digest \
                JOIN objects o2 ON o2.digest = CASE WHEN json_valid(CAST(meta.bytes AS TEXT)) \
                    THEN json_extract(CAST(meta.bytes AS TEXT), '$.blob') END \
                WHERE v.kind = 'asset' \
             )",
        ),
        (
            "asset_revision_metadata",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o.digest, length(o.bytes) AS len \
                FROM versions v \
                JOIN objects o ON o.digest = v.digest \
                WHERE v.kind = 'asset' \
             )",
        ),
        (
            "request_snapshots",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o.digest, length(o.bytes) AS len \
                FROM invocations i \
                JOIN objects o ON o.digest = i.snapshot \
             )",
        ),
        (
            "provider_responses",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o.digest, length(o.bytes) AS len \
                FROM invocations i \
                JOIN objects o ON o.digest = i.response \
                WHERE i.response IS NOT NULL \
             )",
        ),
        (
            "provider_receipts",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o.digest, length(o.bytes) AS len \
                FROM invocations i \
                JOIN objects o ON o.digest = i.receipt \
                WHERE i.receipt IS NOT NULL \
             )",
        ),
        (
            "event_records",
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM ( \
                SELECT DISTINCT o.digest, length(o.bytes) AS len \
                FROM events e \
                JOIN objects o ON o.digest = e.digest \
                WHERE e.digest IS NOT NULL \
             )",
        ),
    ];

    let mut roles = serde_json::Map::new();
    for (name, sql) in ROLE_QUERIES {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let (objs, bytes) = query_storage_role_sql(db, sql)?;
        roles.insert(
            name.to_owned(),
            json!({
                "distinct_objects": objs,
                "payload_bytes": bytes
            }),
        );
    }

    let distinct_payload = json!({
        "distinct_objects": all_objects,
        "payload_bytes": all_bytes
    });
    let roles_val = Value::Object(roles);

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 16 && !guard.contains_key(root) {
            guard.clear();
        }
        guard.insert(
            root.to_path_buf(),
            CachedStorageBreakdown {
                stamp: breakdown_stamp,
                distinct_object_payload: distinct_payload.clone(),
                overlapping_payload_roles: roles_val.clone(),
            },
        );
    }

    report["distinct_object_payload"] = distinct_payload;
    report["overlapping_payload_roles"] = roles_val;

    if !cancel.load(Ordering::Acquire)
        && sender
            .send(UsageProgress::Complete(Arc::new(report), None))
            .is_ok()
    {
        ctx.request_repaint();
    }
    Ok(())
}

// --- Fast 2-Phase Selected Activity Loader ---

#[derive(Default)]
struct Coverage {
    path: Option<String>,
    supplied: u64,
    appearances: usize,
    whole: usize,
    ranges: Vec<(u64, u64)>,
}

impl Coverage {
    fn add_many(&mut self, start: u64, end: u64, whole: bool, count: usize) {
        if count == 0 || end < start {
            return;
        }
        let span = end - start;
        self.supplied = self.supplied.saturating_add(span.saturating_mul(count as u64));
        self.appearances = self.appearances.saturating_add(count);
        if whole {
            self.whole = self.whole.saturating_add(count);
        }
        self.ranges.push((start, end));
    }

    fn report(mut self, reference: String) -> Value {
        self.ranges.sort_unstable();
        self.ranges.dedup();
        let mut unique_bytes = 0_u64;
        let mut covered_to = 0_u64;
        for &(start, end) in &self.ranges {
            unique_bytes = unique_bytes.saturating_add(end.saturating_sub(start.max(covered_to)));
            covered_to = covered_to.max(end);
        }
        json!({
            "reference": reference,
            "path": self.path,
            "appearances": self.appearances,
            "whole": self.whole,
            "distinct_ranges": self.ranges.len(),
            "text_bytes_with_repeats": self.supplied,
            "unique_covered_bytes": unique_bytes
        })
    }
}

fn initial_call_mode(id: &str, state: &str) -> &'static str {
    if id.starts_with("probe-") || state.starts_with("probe_") {
        "blind_twin"
    } else {
        "decision"
    }
}

fn expected_disposition(state: &str) -> Option<&str> {
    match state {
        "accepted" | "rejected" | "responded" | "interrupted" => Some("responded"),
        "probe_invalid" => Some("probe_complete"),
        "probe_complete" | "probe_canceled" | "canceled_response" | "unverified_response" => {
            Some(state)
        }
        _ => None,
    }
}

fn build_totals(calls: &[CallData]) -> serde_json::Map<String, Value> {
    let mut prompt_bytes = Measure::default();
    let mut request_bytes = Measure::default();
    let mut response_schema_bytes = Measure::default();
    let mut elapsed_ms = Measure::default();
    let mut input_tokens = Measure::default();
    let mut cached_input_tokens = Measure::default();
    let mut cache_write_input_tokens = Measure::default();
    let mut cache_write_30m_input_tokens = Measure::default();
    let mut cache_write_12h_input_tokens = Measure::default();
    let mut output_tokens = Measure::default();
    let mut reasoning_tokens = Measure::default();
    let mut total_tokens = Measure::default();
    let mut actual_cost_microusd = Measure::default();

    let mut ordinary_turns = KindStats::default();
    let mut birth_init = KindStats::default();
    let mut blind_twin = KindStats::default();

    for c in calls {
        if !c.is_failed_connect {
            prompt_bytes.observe(c.prompt_bytes);
            request_bytes.observe(c.request_bytes);
            response_schema_bytes.observe(c.schema_bytes);
        }
        elapsed_ms.observe(c.elapsed_ms);
        if let Some(u) = &c.usage {
            input_tokens.observe(u.input_tokens);
            cached_input_tokens.observe(u.cached_input_tokens);
            cache_write_input_tokens.observe(u.cache_write_input_tokens);
            cache_write_30m_input_tokens.observe(u.cache_write_30m_input_tokens);
            cache_write_12h_input_tokens.observe(u.cache_write_12h_input_tokens);
            output_tokens.observe(u.output_tokens);
            reasoning_tokens.observe(u.reasoning_tokens);
            total_tokens.observe(u.total_tokens);
            actual_cost_microusd.observe(u.actual_cost_microusd);
        } else {
            input_tokens.observe(None);
            cached_input_tokens.observe(None);
            cache_write_input_tokens.observe(None);
            cache_write_30m_input_tokens.observe(None);
            cache_write_12h_input_tokens.observe(None);
            output_tokens.observe(None);
            reasoning_tokens.observe(None);
            total_tokens.observe(None);
            actual_cost_microusd.observe(None);
        }
        match call_kind_from_data(c) {
            CallKind::OrdinaryTurn => ordinary_turns.observe(c),
            CallKind::BirthInit => birth_init.observe(c),
            CallKind::BlindTwin => blind_twin.observe(c),
        }
    }

    let mut by_kind = serde_json::Map::new();
    by_kind.insert("ordinary_turns".to_owned(), ordinary_turns.to_json());
    by_kind.insert("birth_init".to_owned(), birth_init.to_json());
    by_kind.insert("blind_twin".to_owned(), blind_twin.to_json());

    let mut totals = serde_json::Map::with_capacity(14);
    totals.insert("prompt_bytes".to_owned(), prompt_bytes.report());
    totals.insert("request_bytes".to_owned(), request_bytes.report());
    totals.insert(
        "response_schema_bytes".to_owned(),
        response_schema_bytes.report(),
    );
    totals.insert("elapsed_ms".to_owned(), elapsed_ms.report());
    totals.insert("input_tokens".to_owned(), input_tokens.report());
    totals.insert(
        "cached_input_tokens".to_owned(),
        cached_input_tokens.report(),
    );
    totals.insert(
        "cache_write_input_tokens".to_owned(),
        cache_write_input_tokens.report(),
    );
    totals.insert(
        "cache_write_30m_input_tokens".to_owned(),
        cache_write_30m_input_tokens.report(),
    );
    totals.insert(
        "cache_write_12h_input_tokens".to_owned(),
        cache_write_12h_input_tokens.report(),
    );
    totals.insert("output_tokens".to_owned(), output_tokens.report());
    totals.insert("reasoning_tokens".to_owned(), reasoning_tokens.report());
    totals.insert("total_tokens".to_owned(), total_tokens.report());
    totals.insert(
        "actual_cost_microusd".to_owned(),
        actual_cost_microusd.report(),
    );
    totals.insert("by_kind".to_owned(), Value::Object(by_kind));
    totals
}

type ReasoningReceiptKey<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);

fn build_reasoning_receipts(calls: &[CallData], include_pending: bool) -> Vec<Value> {
    let mut groups: BTreeMap<ReasoningReceiptKey<'_>, (usize, &CallData)> = BTreeMap::new();
    for call in calls.iter().filter(|c| {
        c.state == "accepted"
            && c.receipt_problem.is_none()
            && (c.input_evidence == "verified_completed_input"
                || (include_pending && c.input_evidence == "pending_verification"))
    }) {
        let key = (
            call.actor.as_str(),
            call.transport_profile.as_deref(),
            call.reported_model.as_deref(),
            call.reported_effort.as_deref(),
        );
        let entry = groups.entry(key).or_insert((0, call));
        entry.0 += 1;
        entry.1 = call;
    }
    groups
        .into_iter()
        .map(|((actor, transport, model, effort), (count, last))| {
            let last_receipt = last
                .receipt_digest
                .as_ref()
                .filter(|_| last.receipt_problem.is_none())
                .map(|d| format!("object:{d}"));
            json!({
                "actor": actor,
                "transport_profile": transport,
                "reported_model": model,
                "reported_effort": effort,
                "calls": count,
                "last_invocation": last.id,
                "last_receipt": last_receipt,
            })
        })
        .collect()
}

fn is_binary_magic(head: &[u8]) -> bool {
    head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(&[0xff, 0xd8, 0xff])
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || (head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP"))
        || head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"%PDF-")
        || head.contains(&0)
}

fn resolve_text_asset(
    db: &Connection,
    reference: &str,
    cache: &mut HashMap<String, Option<ResolvedTextAsset>>,
) -> Option<ResolvedTextAsset> {
    if let Some(cached) = cache.get(reference) {
        return cached.clone();
    }
    let resolved = (|| -> Option<ResolvedTextAsset> {
        let (blob, path) = if let Some(digest) = reference.strip_prefix("object:") {
            (digest.to_owned(), None)
        } else if let Some(rest) = reference.strip_prefix("asset:") {
            let (id, rev_str) = rest.rsplit_once('@')?;
            let rev: i64 = rev_str.parse().ok()?;
            let row: Option<(Option<String>, Option<String>)> = db
                .query_row(
                    "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.blob') END, \
                     CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.path') END \
                     FROM versions v JOIN objects o ON o.digest = v.digest \
                     WHERE v.kind = 'asset' AND v.id = ?1 AND v.revision = ?2",
                    rusqlite::params![id, rev],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            let (blob_opt, path_opt) = row?;
            (blob_opt?, path_opt)
        } else {
            return None;
        };
        let meta: Option<(String, i64, Vec<u8>)> = db
            .query_row(
                "SELECT media, length(bytes), substr(bytes, 1, 16) FROM objects WHERE digest = ?1",
                [&blob],
                |r| {
                    let media: String = r.get(0)?;
                    let len: i64 = r.get(1)?;
                    let head = blob_col(r, 2).map(|b| b.to_vec()).unwrap_or_default();
                    Ok((media, len, head))
                },
            )
            .optional()
            .ok()
            .flatten();
        let (media, len, head) = meta?;
        if media.starts_with("image/")
            || media == "application/zip"
            || media == "application/pdf"
            || is_binary_magic(&head)
        {
            return None;
        }
        Some(ResolvedTextAsset {
            path,
            bytes: len.max(0) as u64,
        })
    })();
    cache.insert(reference.to_owned(), resolved.clone());
    resolved
}

fn elapsed_seconds(started: Option<i64>, finished: Option<i64>) -> Option<u64> {
    match (started, finished) {
        (Some(s), Some(f)) if f >= s => Some((f - s) as u64),
        _ => None,
    }
}

fn observe_inline_excerpt(
    reference: Option<&str>,
    excerpt: Option<&str>,
    total_bytes: Option<u64>,
    path: Option<&str>,
    coverage: &mut BTreeMap<String, Coverage>,
) {
    let (Some(reference), Some(excerpt)) = (reference, excerpt) else {
        return;
    };
    if excerpt.is_empty() {
        return;
    }
    let end = excerpt.len() as u64;
    let whole = total_bytes == Some(end);
    let cov = coverage.entry(reference.to_owned()).or_default();
    if cov.path.is_none() {
        cov.path = path.map(str::to_owned);
    }
    cov.add_many(0, end, whole, 1);
}

fn observe_text_entry(
    entry: &CompactTextEntry,
    fallback_path: Option<&str>,
    coverage: &mut BTreeMap<String, Coverage>,
) {
    if !entry.text.0 {
        return;
    }
    let (Some(reference), Some([start, end])) = (entry.reference.as_deref(), entry.range) else {
        return;
    };
    if end < start {
        return;
    }
    let whole = start == 0 && entry.bytes == Some(end);
    let cov = coverage.entry(reference.to_owned()).or_default();
    if cov.path.is_none() {
        cov.path = fallback_path
            .map(str::to_owned)
            .or_else(|| entry.metadata.as_ref().and_then(|m| m.path.clone()));
    }
    cov.add_many(start, end, whole, 1);
}

fn matches_object_ref(field: Option<&str>, digest: Option<&str>) -> bool {
    match (field, digest) {
        (Some(raw), Some(d)) => raw.strip_prefix("object:") == Some(d),
        (None, None) => true,
        _ => false,
    }
}

fn parse_invocation_row(row: &Row<'_>) -> Result<(CallData, i64), String> {
    let id: String = row.get(0).map_err(|e| e.to_string())?;
    let actor: String = row.get(1).map_err(|e| e.to_string())?;
    let state: String = row.get(2).map_err(|e| e.to_string())?;
    let snapshot_digest: String = row.get(3).map_err(|e| e.to_string())?;
    let response_digest: Option<String> = row.get(4).map_err(|e| e.to_string())?;
    let receipt_digest: Option<String> = row.get(5).map_err(|e| e.to_string())?;
    let created: i64 = row.get(6).map_err(|e| e.to_string())?;
    let updated: i64 = row.get(7).map_err(|e| e.to_string())?;
    let receipt_bytes = blob_col(row, 8);
    let rowid: i64 = row.get(9).map_err(|e| e.to_string())?;

    let mode = initial_call_mode(&id, &state);
    let is_abandoned = is_abandoned_state(&state);
    let mut call = CallData {
        id,
        actor,
        state,
        mode,
        snapshot_digest,
        response_digest,
        receipt_digest,
        created,
        updated,
        transport_profile: None,
        reported_model: None,
        reported_effort: None,
        usage: None,
        prompt_bytes: None,
        request_bytes: None,
        schema_bytes: None,
        elapsed_ms: None,
        prompt_sha256: None,
        response_completed: false,
        is_failed_connect: false,
        is_abandoned,
        http_status: None,
        is_colab_disconnect: false,
        is_local_acp_pacing: false,
        is_local_acp_velocity_pacing: false,
        receipt_problem: None,
        input_evidence: "completion_unconfirmed",
        images: Vec::new(),
    };

    match (call.receipt_digest.as_deref(), receipt_bytes) {
        (None, _) => {
            if matches!(
                call.state.as_str(),
                "prepared" | "probe_prepared" | "abandoned_preparation" | "interrupted"
            ) && call.response_digest.is_none()
            {
                call.input_evidence = "completion_unconfirmed";
            } else {
                call.mark_receipt_problem("Missing receipt for this call");
            }
        }
        (Some(digest), None) => {
            let msg = format!("Missing retained object: object:{digest}");
            call.mark_receipt_problem(msg);
        }
        (Some(_), Some(bytes)) => match serde_json::from_slice::<CompactReceipt>(bytes) {
            Err(e) => {
                call.mark_receipt_problem(e.to_string());
            }
            Ok(parsed) => match (call.state.as_str(), call.response_digest.as_deref()) {
                ("provider_failed", None) => {
                    let err_is_colab_dc = parsed.http_status == Some(502)
                        || parsed.error.as_deref().is_some_and(|e| {
                            let low = e.to_ascii_lowercase();
                            (low.contains("colab")
                                && (low.contains("disconnect")
                                    || low.contains("tunnel")
                                    || low.contains("bridge")
                                    || low.contains("502")))
                                || (low.contains("502") && low.contains("bad gateway"))
                        });
                    let stream_progress = parsed.stream_progress.as_ref().filter(|v| !v.is_null());
                    let is_local_acp_pacing =
                        ai_personas::provider::acp::is_local_acp_concurrency_pacing_backoff(
                            parsed.http_status,
                            stream_progress,
                        );
                    let is_local_acp_velocity_pacing = is_local_acp_pacing
                        && crate::desktop::llm_tracker::store::stream_progress_has_velocity_pacing(
                            stream_progress,
                        );
                    call.http_status = parsed.http_status;
                    call.is_colab_disconnect = err_is_colab_dc;
                    call.is_local_acp_pacing = is_local_acp_pacing;
                    call.is_local_acp_velocity_pacing = is_local_acp_velocity_pacing;
                    if parsed.audit.is_none()
                        && parsed.dispatch_observation.is_some()
                        && parsed.error.is_some()
                    {
                        call.input_evidence = "completion_unconfirmed";
                    } else if parsed
                        .audit
                        .as_ref()
                        .and_then(|a| a.invocation_id.as_deref())
                        != Some(call.id.as_str())
                    {
                        call.mark_receipt_problem("The receipt does not identify this invocation");
                    } else {
                        call.is_failed_connect = parsed.http_status.is_none()
                            && parsed.stream_bytes_observed.unwrap_or(0) == 0;
                        if let Some(a) = parsed.audit {
                            call.transport_profile = a.transport_profile;
                            call.prompt_bytes = a.prompt_bytes;
                            call.request_bytes = a.request_bytes;
                            call.schema_bytes = a.schema_bytes;
                            call.prompt_sha256 = a.prompt_sha256;
                        }
                        call.reported_model = parsed.reported_model;
                        call.reported_effort = parsed.reported_effort;
                        call.usage = parsed
                            .usage
                            .map(|u| u.normalize_for_transport(call.transport_profile.as_deref()));
                        call.elapsed_ms = parsed.elapsed_ms;
                        call.response_completed = parsed.response_completed == Some(true);
                        call.input_evidence = if call.response_completed {
                            "pending_verification"
                        } else {
                            "completion_unconfirmed"
                        };
                    }
                }
                (
                    "dispatched" | "probe_dispatched" | "uncertain" | "interrupted"
                    | "abandoned_preparation",
                    None,
                ) => {
                    if parsed.request_sha256.is_none()
                        || parsed.prompt_sha256.is_none()
                        || parsed.audit.is_some()
                    {
                        call.mark_receipt_problem(
                            "Expected the request audit, not a provider response",
                        );
                    } else if parsed.invocation_id.as_deref() != Some(call.id.as_str()) {
                        call.mark_receipt_problem("The receipt does not identify this invocation");
                    } else {
                        call.transport_profile = parsed.transport_profile;
                        call.prompt_bytes = parsed.prompt_bytes;
                        call.request_bytes = parsed.request_bytes;
                        call.schema_bytes = parsed.schema_bytes;
                        call.prompt_sha256 = parsed.prompt_sha256;
                        call.input_evidence = "completion_unconfirmed";
                    }
                }
                (state, Some(_)) => {
                    if expected_disposition(state).is_none() {
                        call.mark_receipt_problem(
                            "Call state does not identify a provider completion",
                        );
                    } else if parsed.response_completed != Some(true) {
                        call.mark_receipt_problem("Missing completed provider receipt");
                    } else if parsed
                        .audit
                        .as_ref()
                        .and_then(|a| a.invocation_id.as_deref())
                        != Some(call.id.as_str())
                    {
                        call.mark_receipt_problem("The receipt does not identify this invocation");
                    } else {
                        if let Some(a) = parsed.audit {
                            call.transport_profile = a.transport_profile;
                            call.prompt_bytes = a.prompt_bytes;
                            call.request_bytes = a.request_bytes;
                            call.schema_bytes = a.schema_bytes;
                            call.prompt_sha256 = a.prompt_sha256;
                        }
                        call.reported_model = parsed.reported_model;
                        call.reported_effort = parsed.reported_effort;
                        call.usage = parsed
                            .usage
                            .map(|u| u.normalize_for_transport(call.transport_profile.as_deref()));
                        call.elapsed_ms = parsed.elapsed_ms;
                        call.response_completed = true;
                        call.input_evidence = "pending_verification";
                    }
                }
                _ => {
                    call.mark_receipt_problem("Receipt does not match the recorded call state");
                }
            },
        },
    }

    Ok((call, rowid))
}

pub(super) fn load_activity_2phase(
    db: &Connection,
    work: &str,
    sender: &Sender<UsageProgress>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    // Phase 1 (< 120 ms even in debug): exact total count + newest 250 invocations + worker-side ActivityStats.
    let work_rev: i64 = db
        .query_row(
            "SELECT revision FROM heads WHERE kind = 'work' AND id = ?1",
            [work],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("missing work:{work}"))?;
    let work_reference = format!("work:{work}@{work_rev}");

    let total_call_count: u64 = db
        .query_row(
            "SELECT count(*) FROM invocations WHERE work = ?1",
            [work],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())?
        .max(0) as u64;

    let mut recent_calls: Vec<CallData> =
        Vec::with_capacity((total_call_count as usize).min(PHASE1_CALL_LIMIT));
    let mut oldest_recent: Option<(i64, i64)> = None;
    if total_call_count > 0 {
        let mut stmt = db
            .prepare(
                "SELECT i.id, i.actor, i.state, i.snapshot, i.response, i.receipt, \
                 i.created, i.updated, r.bytes, i.rowid \
                 FROM invocations i \
                 LEFT JOIN objects r ON r.digest = i.receipt \
                 WHERE i.work = ?1 \
                 ORDER BY i.created DESC, i.rowid DESC \
                 LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![work, PHASE1_CALL_LIMIT as i64])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let (call, rowid) = parse_invocation_row(row)?;
            oldest_recent = Some((call.created, rowid));
            recent_calls.push(call);
        }
        recent_calls.reverse();
    }

    let mut p1_states: BTreeMap<String, usize> = BTreeMap::new();
    let mut p1_actors: BTreeMap<String, usize> = BTreeMap::new();
    let mut p1_first: Option<i64> = None;
    let mut p1_last: Option<i64> = None;
    for c in &recent_calls {
        p1_first.get_or_insert(c.created);
        p1_last = Some(p1_last.map_or(c.updated, |n| n.max(c.updated)));
        if let Some(count) = p1_states.get_mut(&c.state) {
            *count += 1;
        } else {
            p1_states.insert(c.state.clone(), 1);
        }
        if let Some(count) = p1_actors.get_mut(&c.actor) {
            *count += 1;
        } else {
            p1_actors.insert(c.actor.clone(), 1);
        }
    }

    let phase1_totals_val = Value::Object(build_totals(&recent_calls));
    let phase1_stats = Arc::new(ActivityStats::from_calls(&recent_calls, total_call_count));
    let phase1_receipts = build_reasoning_receipts(&recent_calls, true);
    let phase1_calls: Vec<Value> = recent_calls.iter().map(CallData::to_json).collect();
    let p1_span = p1_last.zip(p1_first).map(|(b, a)| b - a);

    let phase1_report = Arc::new(json!({
        "work": work,
        "work_reference": work_reference,
        "call_count": total_call_count,
        "states": p1_states,
        "actors": p1_actors,
        "verified_completed_inputs": Value::Null,
        "calls_without_verified_input": 0,
        "first_call_created": p1_first,
        "last_call_updated": p1_last,
        "recorded_call_span_seconds": p1_span,
        "events_by_kind": {},
        "effects_by_state": {},
        "decision_revisions_by_kind": {},
        "totals": phase1_totals_val,
        "tool_results": {},
        "verified_component_json_bytes": {},
        "verified_tray_measures": {},
        "verified_image_bytes": Measure::default().report(),
        "text_sources": [],
        "reasoning_receipts": phase1_receipts,
        "calls": phase1_calls,
    }));

    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    if sender
        .send(UsageProgress::Phase1(phase1_report, Some(phase1_stats)))
        .is_err()
    {
        return Ok(());
    }
    ctx.request_repaint();

    // Phase 2: Load remaining older invocations (reusing Phase 1's newest <=250) + full verification + worker-side ActivityStats.
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut calls = if (recent_calls.len() as u64) >= total_call_count {
        recent_calls
    } else if let Some((oldest_created, oldest_rowid)) = oldest_recent {
        let mut all_calls = Vec::with_capacity(total_call_count as usize);
        let mut stmt = db
            .prepare(
                "SELECT i.id, i.actor, i.state, i.snapshot, i.response, i.receipt, \
                 i.created, i.updated, r.bytes, i.rowid \
                 FROM invocations i \
                 LEFT JOIN objects r ON r.digest = i.receipt \
                 WHERE i.work = ?1 AND i.created <= ?2 \
                 ORDER BY i.created, i.rowid",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![work, oldest_created])
            .map_err(|e| e.to_string())?;
        let mut row_iter = 0usize;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            row_iter += 1;
            if row_iter & 0xFF == 0 && cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            let created: i64 = row.get(6).map_err(|e| e.to_string())?;
            let rowid: i64 = row.get(9).map_err(|e| e.to_string())?;
            if created > oldest_created || (created == oldest_created && rowid >= oldest_rowid) {
                break;
            }
            let (call, _) = parse_invocation_row(row)?;
            all_calls.push(call);
        }
        all_calls.extend(recent_calls);
        all_calls
    } else {
        recent_calls
    };
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }

    let mut states: BTreeMap<String, usize> = BTreeMap::new();
    let mut actors: BTreeMap<String, usize> = BTreeMap::new();
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    for c in &calls {
        first.get_or_insert(c.created);
        last = Some(last.map_or(c.updated, |n| n.max(c.updated)));
        if let Some(count) = states.get_mut(&c.state) {
            *count += 1;
        } else {
            states.insert(c.state.clone(), 1);
        }
        if let Some(count) = actors.get_mut(&c.actor) {
            *count += 1;
        } else {
            actors.insert(c.actor.clone(), 1);
        }
    }
    let span = last.zip(first).map(|(b, a)| b - a);

    let mut call_index: HashMap<String, usize> = HashMap::with_capacity(calls.len());
    for (idx, c) in calls.iter().enumerate() {
        call_index.insert(c.id.clone(), idx);
    }

    // 2a. Verify provider_completion records in one indexed join.
    let mut completion_ok: Vec<Option<Option<String>>> = vec![None; calls.len()];
    {
        let mut stmt = db
            .prepare(
                "SELECT i.id, v.invocation, o.bytes \
                 FROM invocations i \
                 JOIN versions v ON v.kind = 'provider_completion' AND v.id = i.id AND v.revision = 1 \
                 JOIN objects o ON o.digest = v.digest \
                 WHERE i.work = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([work]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let Some(id) = text_col(row, 0) else {
                continue;
            };
            let Some(&idx) = call_index.get(id) else {
                continue;
            };
            let writer = text_col(row, 1);
            let Some(bytes) = blob_col(row, 2) else {
                continue;
            };
            let c = &calls[idx];
            if writer != Some(c.id.as_str()) {
                completion_ok[idx] = Some(Some(
                    "Missing original completion record written for this invocation".to_owned(),
                ));
                continue;
            }
            let Ok(pc) = serde_json::from_slice::<CompactCompletion>(bytes) else {
                completion_ok[idx] = Some(Some(
                    "The retained decision, input or receipt differs from the observed provider completion".to_owned(),
                ));
                continue;
            };
            let expected_disp = expected_disposition(&c.state);
            let matches_binding = pc.invocation.as_deref() == Some(c.id.as_str())
                && pc.work.as_deref() == Some(work)
                && pc.actor.as_deref() == Some(c.actor.as_str())
                && matches_object_ref(pc.snapshot.as_deref(), Some(c.snapshot_digest.as_str()))
                && matches_object_ref(pc.response.as_deref(), c.response_digest.as_deref())
                && matches_object_ref(pc.receipt.as_deref(), c.receipt_digest.as_deref())
                && pc.disposition.as_deref() == expected_disp;
            if !matches_binding {
                completion_ok[idx] = Some(Some(
                    "The retained decision, input or receipt differs from the observed provider completion".to_owned(),
                ));
            } else if pc.prompt_sha256.is_some()
                && c.prompt_sha256.is_some()
                && pc.prompt_sha256 != c.prompt_sha256
            {
                completion_ok[idx] = Some(Some("prompt_mismatch".to_owned()));
            } else {
                completion_ok[idx] = Some(None);
            }
        }
    }

    for (idx, c) in calls.iter_mut().enumerate() {
        if c.receipt_problem.is_some() {
            c.input_evidence = "receipt_unavailable";
            continue;
        }
        if c.response_digest.is_some() && c.response_completed {
            match completion_ok[idx].as_ref() {
                Some(None) => {
                    c.input_evidence = "verified_completed_input";
                }
                Some(Some(tag)) if tag == "prompt_mismatch" => {
                    c.input_evidence = "prompt_mismatch";
                }
                Some(Some(reason)) => {
                    c.mark_receipt_problem(reason.clone());
                }
                None => {
                    c.mark_receipt_problem(
                        "Missing original completion record written for this invocation",
                    );
                }
            }
        } else if c.input_evidence == "pending_verification" {
            c.input_evidence = "completion_unconfirmed";
        }
    }

    // 2b. Verify provider_failure notices only when provider_failed calls exist.
    let has_provider_failed = calls.iter().any(|c| {
        c.state == "provider_failed"
            && c.response_digest.is_none()
            && c.receipt_digest.is_some()
            && c.receipt_problem.is_none()
    });
    if has_provider_failed {
        type FailureNoticeRow = (Option<String>, Option<String>, Option<String>);
        let mut notices: HashMap<usize, Vec<FailureNoticeRow>> = HashMap::new();
        let mut stmt = db
            .prepare(
                "SELECT e.invocation, e.target, \
                 CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.invocation') END, \
                 CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.receipt') END \
                 FROM events e JOIN objects o ON o.digest = e.digest \
                 WHERE e.work = ?1 AND e.actor = 'runtime' AND e.kind = 'provider_failure' \
                 AND e.invocation IS NOT NULL",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([work]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            if let Some(inv_id) = text_col(row, 0) {
                if let Some(&idx) = call_index.get(inv_id) {
                    notices.entry(idx).or_default().push((
                        text_col(row, 1).map(str::to_owned),
                        text_col(row, 2).map(str::to_owned),
                        text_col(row, 3).map(str::to_owned),
                    ));
                }
            }
        }
        for (idx, c) in calls.iter_mut().enumerate() {
            if c.state != "provider_failed"
                || c.response_digest.is_some()
                || c.receipt_problem.is_some()
            {
                continue;
            }
            let Some(digest) = c.receipt_digest.as_deref() else {
                continue;
            };
            let matching: Vec<_> = notices
                .get(&idx)
                .map(|v| {
                    v.iter()
                        .filter(|(target, _, _)| target.as_deref() == Some(c.actor.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            if matching.is_empty() {
                c.mark_receipt_problem("Missing failure notice for this call");
            } else if matching.len() > 1 {
                c.mark_receipt_problem("More than one failure notice names this call");
            } else {
                let (_, notice_inv, notice_rcpt) = matching[0];
                let expected_rcpt = format!("object:{digest}");
                if notice_inv.as_deref() != Some(c.id.as_str())
                    || notice_rcpt.as_deref() != Some(expected_rcpt.as_str())
                {
                    c.mark_receipt_problem(
                        "The receipt in the call index differs from the recorded failure notice",
                    );
                }
            }
        }
    }

    // 2c. Lightweight `character_use` scan for active-decision identification + image byte lengths.
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut has_char_use = vec![false; calls.len()];
    let mut first_char_use_idx: HashMap<String, usize> = HashMap::new();
    let mut pending_images: Vec<(usize, Vec<(String, String)>)> = Vec::new();
    {
        let mut stmt = db
            .prepare(
                "SELECT i.id, CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.image_inputs') END \
                 FROM invocations i \
                 JOIN versions v ON v.kind = 'character_use' AND v.id = i.id AND v.revision = 1 \
                 JOIN objects o ON o.digest = v.digest \
                 WHERE i.work = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([work]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let Some(id) = text_col(row, 0) else {
                continue;
            };
            let Some(&idx) = call_index.get(id) else {
                continue;
            };
            has_char_use[idx] = true;
            let actor = &calls[idx].actor;
            first_char_use_idx
                .entry(actor.clone())
                .and_modify(|e| *e = (*e).min(idx))
                .or_insert(idx);
            if let Some(imgs_json) = text_col(row, 1) {
                if imgs_json.len() > 2 {
                    if let Ok(list) = serde_json::from_str::<Vec<(String, String)>>(imgs_json) {
                        if !list.is_empty() {
                            pending_images.push((idx, list));
                        }
                    }
                }
            }
        }
    }

    // Also inspect image_blobs on verified blind-twin rehearsal calls (if any).
    let assessment_indices: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            (c.mode == "blind_twin" || c.mode == "assessment")
                && c.input_evidence == "verified_completed_input"
        })
        .map(|(idx, _)| idx)
        .collect();
    if !assessment_indices.is_empty() {
        let mut stmt = db
            .prepare(
                "SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) \
                 THEN json_extract(CAST(bytes AS TEXT), '$.image_blobs') END \
                 FROM objects WHERE digest = ?1",
            )
            .map_err(|e| e.to_string())?;
        for idx in assessment_indices {
            if let Ok(Some(imgs_json)) = stmt
                .query_row([&calls[idx].snapshot_digest], |r| r.get::<_, Option<String>>(0))
                .optional()
                .map(Option::flatten)
            {
                if imgs_json.len() > 2 {
                    if let Ok(list) = serde_json::from_str::<Vec<(String, String)>>(&imgs_json) {
                        if !list.is_empty() {
                            pending_images.push((idx, list));
                        }
                    }
                }
            }
        }
    }

    // Resolve image blob lengths once per unique digest using length(bytes) (zero Base64!).
    // Missing blobs remain None/null rather than being coerced to 0 bytes.
    let mut verified_image_bytes = Measure::default();
    if !pending_images.is_empty() {
        let mut img_len_cache: HashMap<String, Option<u64>> = HashMap::new();
        let mut len_stmt = db
            .prepare("SELECT length(bytes) FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        for (idx, list) in pending_images {
            if calls[idx].input_evidence != "verified_completed_input" {
                continue;
            }
            for (digest, mime) in list {
                let bytes = if let Some(&cached) = img_len_cache.get(&digest) {
                    cached
                } else {
                    let measured = len_stmt
                        .query_row([&digest], |r| r.get::<_, Option<i64>>(0))
                        .optional()
                        .ok()
                        .flatten()
                        .flatten()
                        .and_then(|n| u64::try_from(n).ok());
                    img_len_cache.insert(digest.clone(), measured);
                    measured
                };
                verified_image_bytes.observe(bytes);
                calls[idx].images.push(json!({
                    "reference": format!("object:{digest}"),
                    "mime": mime,
                    "bytes": bytes
                }));
            }
        }
    }

    // 2d. Refine `mode` ONLY for ordinary calls before each actor's first `character_use`.
    {
        let mut probe_stmt = db
            .prepare(
                "SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) \
                 THEN json_extract(CAST(bytes AS TEXT), '$.purpose') END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) \
                 THEN json_type(CAST(bytes AS TEXT), '$.model') END \
                 FROM objects WHERE digest = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut probes_per_actor: HashMap<String, usize> = HashMap::new();
        for (idx, c) in calls.iter_mut().enumerate() {
            if c.mode != "decision" || has_char_use[idx] {
                continue;
            }
            if first_char_use_idx
                .get(&c.actor)
                .is_some_and(|&first_idx| idx > first_idx)
            {
                continue;
            }
            let count = probes_per_actor.entry(c.actor.clone()).or_default();
            if *count >= MAX_MODE_PROBES_PER_ACTOR {
                continue;
            }
            *count += 1;
            if let Ok(Some((purpose, model_type))) = probe_stmt
                .query_row([&c.snapshot_digest], |r| {
                    Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .optional()
            {
                if matches!(
                    purpose.as_deref(),
                    Some("isolated_character_assessment" | "blind_twin" | "blind_twin_rehearsal")
                ) {
                    c.mode = "blind_twin";
                } else if matches!(model_type.as_deref(), None | Some("null")) {
                    c.mode = "initialization";
                }
            }
        }
    }

    // Compute verified counts and per-actor verified-decision prefix positions.
    let mut verified_count = 0usize;
    let mut max_verified_time_by_actor: HashMap<&str, i64> = HashMap::new();
    let mut actor_call_pos: HashMap<&str, usize> = HashMap::with_capacity(calls.len());
    let mut actor_call_times: HashMap<&str, Vec<(i64, usize)>> = HashMap::new();
    let mut actor_total_verified_decisions: HashMap<&str, usize> = HashMap::new();
    for c in &calls {
        let is_verified = c.input_evidence == "verified_completed_input";
        if is_verified {
            verified_count += 1;
            max_verified_time_by_actor
                .entry(c.actor.as_str())
                .and_modify(|t| *t = (*t).max(c.created))
                .or_insert(c.created);
        }
        let running = actor_total_verified_decisions
            .entry(c.actor.as_str())
            .or_default();
        actor_call_times
            .entry(c.actor.as_str())
            .or_default()
            .push((c.created, *running));
        if is_verified && c.mode == "decision" {
            *running += 1;
        }
        actor_call_pos.insert(c.id.as_str(), *running);
    }

    // 2d-2. Populate `verified_component_json_bytes` & per-tray `Measure`s from verified calls' snapshots:
    // prefer `tray_4_receipt.tray_bytes`, falling back to direct byte measurement of
    // `$.data.tray_1_compass`..`$.data.tray_4_receipt`.
    const CANONICAL_TRAY_KEYS: [&str; 5] = [
        "tray_1_compass",
        "tray_2_commission",
        "tray_3_chosen_pages",
        "tray_4_receipt",
        "developer_prefix_bytes",
    ];
    let mut verified_component_json_bytes: BTreeMap<String, u64> = BTreeMap::new();
    let mut tray_measures: BTreeMap<&'static str, Measure> = CANONICAL_TRAY_KEYS
        .iter()
        .map(|&k| (k, Measure::default()))
        .collect();
    if verified_count > 0 {
        let mut comp_cache: HashMap<String, BTreeMap<String, u64>> = HashMap::new();
        let mut comp_stmt = db
            .prepare(
                "SELECT \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) \
                 THEN json_extract(CAST(bytes AS TEXT), '$.data.tray_4_receipt.tray_bytes') END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) \
                 THEN json_extract(CAST(bytes AS TEXT), '$.data.tray_4_receipt.developer_prefix_bytes') END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) AND json_type(CAST(bytes AS TEXT), '$.data.tray_1_compass') IS NOT NULL \
                 THEN length(CAST(json_extract(CAST(bytes AS TEXT), '$.data.tray_1_compass') AS BLOB)) END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) AND json_type(CAST(bytes AS TEXT), '$.data.tray_2_commission') IS NOT NULL \
                 THEN length(CAST(json_extract(CAST(bytes AS TEXT), '$.data.tray_2_commission') AS BLOB)) END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) AND json_type(CAST(bytes AS TEXT), '$.data.tray_3_chosen_pages') IS NOT NULL \
                 THEN length(CAST(json_extract(CAST(bytes AS TEXT), '$.data.tray_3_chosen_pages') AS BLOB)) END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) AND json_type(CAST(bytes AS TEXT), '$.data.tray_4_receipt') IS NOT NULL \
                 THEN length(CAST(json_extract(CAST(bytes AS TEXT), '$.data.tray_4_receipt') AS BLOB)) END, \
                 CASE WHEN json_valid(CAST(bytes AS TEXT)) AND json_type(CAST(bytes AS TEXT), '$.data_refs') = 'object' \
                 THEN 1 ELSE 0 END \
                 FROM objects WHERE digest = ?1",
            )
            .map_err(|e| e.to_string())?;
        for (idx, c) in calls.iter().enumerate() {
            if idx & 0xFF == 0 && cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            if c.input_evidence != "verified_completed_input" {
                continue;
            }
            if !comp_cache.contains_key(&c.snapshot_digest) {
                let mut map: BTreeMap<String, u64> = BTreeMap::new();
                if let Ok(Some((
                    tray_bytes_json,
                    tray_dev_prefix,
                    t1_direct,
                    t2_direct,
                    t3_direct,
                    t4_direct,
                    has_data_refs,
                ))) = comp_stmt
                    .query_row([&c.snapshot_digest], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                            r.get::<_, i64>(6)? != 0,
                        ))
                    })
                    .optional()
                {
                    if let Some(raw_tray) = tray_bytes_json.as_deref() {
                        if let Ok(parsed) = serde_json::from_str::<BTreeMap<String, u64>>(raw_tray)
                        {
                            map.extend(parsed);
                        } else if let Ok(Value::Object(obj)) =
                            serde_json::from_str::<Value>(raw_tray)
                        {
                            for (k, v) in obj {
                                if let Some(n) = v.as_u64() {
                                    map.insert(k, n);
                                }
                            }
                        }
                    }
                    // When `tray_4_receipt.tray_bytes` is absent (or omits any tray) and the
                    // snapshot has externalized `data_refs` written by `store::put`, rehydrate
                    // via `store::object` instead of measuring stripped inline JSON (which
                    // undercounts `tray_2_commission` and `tray_3_chosen_pages`).
                    let has_all_trays = [
                        "tray_1_compass",
                        "tray_2_commission",
                        "tray_3_chosen_pages",
                        "tray_4_receipt",
                    ]
                    .iter()
                    .all(|k| map.contains_key(*k));
                    let needs_dev_prefix = !map.contains_key("developer_prefix_bytes")
                        && tray_dev_prefix.is_none();
                    if has_data_refs && (!has_all_trays || needs_dev_prefix) {
                        if let Ok(rehydrated) =
                            ai_personas::neural::store::object::<Value>(db, &c.snapshot_digest)
                        {
                            if let Some(data) = rehydrated.get("data").and_then(Value::as_object) {
                                if let Some(tb) = data
                                    .get("tray_4_receipt")
                                    .and_then(|v| v.get("tray_bytes"))
                                    .and_then(Value::as_object)
                                {
                                    for (k, v) in tb {
                                        if !map.contains_key(k) {
                                            if let Some(n) = v.as_u64() {
                                                map.insert(k.clone(), n);
                                            }
                                        }
                                    }
                                }
                                for tray_key in [
                                    "tray_1_compass",
                                    "tray_2_commission",
                                    "tray_3_chosen_pages",
                                    "tray_4_receipt",
                                ] {
                                    if !map.contains_key(tray_key) {
                                        if let Some(tray_val) =
                                            data.get(tray_key).filter(|v| !v.is_null())
                                        {
                                            if let Ok(bytes) = serde_json::to_vec(tray_val) {
                                                map.insert(
                                                    tray_key.to_owned(),
                                                    bytes.len() as u64,
                                                );
                                            }
                                        }
                                    }
                                }
                                if !map.contains_key("developer_prefix_bytes") {
                                    if let Some(prefix_bytes) = data
                                        .get("tray_4_receipt")
                                        .and_then(|v| v.get("developer_prefix_bytes"))
                                        .and_then(Value::as_u64)
                                    {
                                        map.insert(
                                            "developer_prefix_bytes".to_owned(),
                                            prefix_bytes,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    // Direct measurement fallback for `$.data.tray_1_compass`..`$.data.tray_4_receipt`
                    // whenever `tray_bytes` is absent or omits a tray.
                    for (tray_key, direct_len) in [
                        ("tray_1_compass", t1_direct),
                        ("tray_2_commission", t2_direct),
                        ("tray_3_chosen_pages", t3_direct),
                        ("tray_4_receipt", t4_direct),
                    ] {
                        if !map.contains_key(tray_key) {
                            if let Some(bytes) = direct_len.and_then(|n| u64::try_from(n).ok()) {
                                map.insert(tray_key.to_owned(), bytes);
                            }
                        }
                    }
                    if !map.contains_key("developer_prefix_bytes") {
                        if let Some(prefix_bytes) =
                            tray_dev_prefix.and_then(|n| u64::try_from(n).ok())
                        {
                            map.insert("developer_prefix_bytes".to_owned(), prefix_bytes);
                        }
                    }
                }
                comp_cache.insert(c.snapshot_digest.clone(), map);
            }
            if let Some(entries) = comp_cache.get(&c.snapshot_digest) {
                for (key, bytes) in entries {
                    let slot = verified_component_json_bytes
                        .entry(key.clone())
                        .or_default();
                    *slot = slot.saturating_add(*bytes);
                }
                for &tray_key in &CANONICAL_TRAY_KEYS {
                    if let Some(measure) = tray_measures.get_mut(tray_key) {
                        measure.observe(entries.get(tray_key).copied());
                    }
                }
            }
        }
    }
    let verified_tray_measures: serde_json::Map<String, Value> = tray_measures
        .into_iter()
        .map(|(k, m)| (k.to_owned(), m.report()))
        .collect();

    // 2e. Fast `tool_results` + text source coverage from tool_result events.
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut tool_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut find_scans = Measure::default();
    let mut search_revisions = Measure::default();
    let mut web_search_results = Measure::default();
    let mut web_search_bytes = Measure::default();
    let mut web_search_elapsed_s = Measure::default();
    let mut web_browse_text_bytes = Measure::default();
    let mut web_browse_links = Measure::default();
    let mut web_browse_screenshot_bytes = Measure::default();
    let mut web_browse_elapsed_s = Measure::default();
    let mut web_fetch_bytes = Measure::default();
    let mut web_fetch_elapsed_s = Measure::default();
    let mut ws_find_files = Measure::default();
    let mut ws_find_matches = Measure::default();
    let mut ws_find_bytes = Measure::default();
    let mut ws_list_entries = Measure::default();
    let mut ws_list_bytes = Measure::default();
    let mut cmd_local_output_bytes = Measure::default();
    let mut cmd_local_elapsed_s = Measure::default();
    let mut coverage: BTreeMap<String, Coverage> = BTreeMap::new();
    {
        let mut obj_cache: HashMap<String, Option<(CompactToolObj, u64)>> = HashMap::new();
        let mut obj_stmt = db
            .prepare("SELECT bytes FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        let mut stmt = db
            .prepare(
                "SELECT e.actor, e.created, \
                 CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.tool') END, \
                 CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.context') END, \
                 CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                 THEN json_extract(CAST(o.bytes AS TEXT), '$.result') END \
                 FROM events e JOIN objects o ON o.digest = e.digest \
                 WHERE e.work = ?1 AND e.kind = 'tool_result' \
                 ORDER BY e.seq",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([work]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let Some(tool) = text_col(row, 2) else {
                continue;
            };
            if let Some(count) = tool_counts.get_mut(tool) {
                *count += 1;
            } else {
                tool_counts.insert(tool.to_owned(), 1);
            }

            let need_obj = matches!(
                tool,
                "asset.find"
                    | "asset.search"
                    | "asset.read"
                    | "command.local"
                    | "web.search"
                    | "web.browse"
                    | "web.fetch"
                    | "workspace.find"
                    | "workspace.list"
            );
            if !need_obj {
                continue;
            }
            let event_actor = text_col(row, 0).unwrap_or("");
            let event_created: i64 = row.get(1).unwrap_or(0);
            let ctx_mode = text_col(row, 3).unwrap_or("");
            let result_digest = text_col(row, 4).and_then(|r| r.strip_prefix("object:"));

            let should_collect_text = verified_count > 0
                && ctx_mode != "reference"
                && max_verified_time_by_actor
                    .get(event_actor)
                    .is_some_and(|&max_t| max_t >= event_created);

            let metered_tool = matches!(
                tool,
                "asset.find"
                    | "asset.search"
                    | "command.local"
                    | "web.search"
                    | "web.browse"
                    | "web.fetch"
                    | "workspace.find"
                    | "workspace.list"
            );
            if !metered_tool && !should_collect_text {
                continue;
            }

            let cached_obj: Option<&(CompactToolObj, u64)> = if let Some(digest) = result_digest {
                if !obj_cache.contains_key(digest) {
                    let loaded = obj_stmt
                        .query_row([digest], |r| {
                            Ok(blob_col(r, 0).and_then(|b| {
                                let raw_len = b.len() as u64;
                                serde_json::from_slice::<CompactToolObj>(b)
                                    .ok()
                                    .map(|obj| (obj, raw_len))
                            }))
                        })
                        .optional()
                        .ok()
                        .flatten()
                        .flatten();
                    obj_cache.insert(digest.to_owned(), loaded);
                }
                obj_cache.get(digest).and_then(Option::as_ref)
            } else {
                None
            };
            let parsed_obj = cached_obj.map(|(obj, _)| obj);
            let raw_obj_bytes = cached_obj.map(|(_, len)| *len);

            if tool == "asset.find" {
                find_scans.observe(parsed_obj.and_then(|o| o.scanned_text_bytes));
                if should_collect_text {
                    if let Some(obj) = parsed_obj {
                        let shared_path = obj.metadata.as_ref().and_then(|m| m.path.as_deref());
                        for ex in &obj.supplied_excerpts {
                            observe_text_entry(ex, shared_path, &mut coverage);
                        }
                    }
                }
            } else if tool == "asset.search" {
                search_revisions.observe(parsed_obj.and_then(|o| o.scanned_revisions));
            } else if tool == "asset.read" && should_collect_text {
                if let Some(obj) = parsed_obj {
                    if obj.text.0 {
                        if let (Some(reference), Some([start, end])) =
                            (obj.reference.as_deref(), obj.range)
                        {
                            if end >= start {
                                let whole = start == 0 && obj.bytes == Some(end);
                                let cov = coverage.entry(reference.to_owned()).or_default();
                                if cov.path.is_none() {
                                    cov.path = obj.metadata.as_ref().and_then(|m| m.path.clone());
                                }
                                cov.add_many(start, end, whole, 1);
                            }
                        }
                    }
                }
            } else if tool == "web.search" {
                web_search_results.observe(parsed_obj.and_then(|o| o.result_count));
                web_search_bytes.observe(raw_obj_bytes);
                web_search_elapsed_s.observe(
                    parsed_obj.and_then(|o| elapsed_seconds(o.started, o.finished)),
                );
            } else if tool == "web.browse" {
                web_browse_text_bytes.observe(parsed_obj.and_then(|o| o.text_bytes));
                web_browse_links.observe(parsed_obj.and_then(|o| o.link_count));
                if let Some(sb) = parsed_obj.and_then(|o| o.screenshot_bytes) {
                    web_browse_screenshot_bytes.observe(Some(sb));
                }
                web_browse_elapsed_s.observe(
                    parsed_obj.and_then(|o| elapsed_seconds(o.started, o.finished)),
                );
                if should_collect_text {
                    if let Some(obj) = parsed_obj {
                        observe_inline_excerpt(
                            obj.reference.as_deref(),
                            obj.text_excerpt.as_deref(),
                            obj.text_bytes,
                            obj.final_url.as_deref(),
                            &mut coverage,
                        );
                    }
                }
            } else if tool == "web.fetch" {
                web_fetch_bytes.observe(parsed_obj.and_then(|o| o.received_bytes));
                web_fetch_elapsed_s.observe(
                    parsed_obj.and_then(|o| elapsed_seconds(o.started, o.finished)),
                );
                if should_collect_text {
                    if let Some(obj) = parsed_obj {
                        observe_inline_excerpt(
                            obj.reference.as_deref(),
                            obj.text_excerpt.as_deref(),
                            obj.received_bytes,
                            obj.final_url.as_deref(),
                            &mut coverage,
                        );
                    }
                }
            } else if tool == "workspace.find" {
                ws_find_files.observe(parsed_obj.and_then(|o| o.files_searched));
                ws_find_matches.observe(parsed_obj.and_then(|o| o.match_count));
                ws_find_bytes.observe(
                    parsed_obj
                        .and_then(|o| o.scanned_text_bytes)
                        .or(raw_obj_bytes),
                );
            } else if tool == "workspace.list" {
                ws_list_entries.observe(parsed_obj.and_then(|o| o.total));
                ws_list_bytes.observe(raw_obj_bytes);
            } else if tool == "command.local" {
                let streams = parsed_obj.and_then(|o| o.result.as_ref());
                let out_bytes = streams.and_then(|r| {
                    let out = r.stdout.as_ref().and_then(|s| s.bytes);
                    let err = r.stderr.as_ref().and_then(|s| s.bytes);
                    match (out, err) {
                        (Some(a), Some(b)) => Some(a.saturating_add(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                });
                cmd_local_output_bytes.observe(out_bytes);
                cmd_local_elapsed_s
                    .observe(streams.and_then(|r| elapsed_seconds(r.started, r.finished)));
                if should_collect_text {
                    if let Some(streams) = streams {
                        if let Some(out) = &streams.stdout {
                            observe_text_entry(out, None, &mut coverage);
                        }
                        if let Some(err) = &streams.stderr {
                            observe_text_entry(err, None, &mut coverage);
                        }
                    }
                }
            }
        }
    }

    // 2f. Lightweight `participation` & `project_view` PK range scans for selected/opened text sources.
    if verified_count > 0 {
        let range_lo = format!("{work}/");
        let range_hi = format!("{work}0");
        let mut asset_cache: HashMap<String, Option<ResolvedTextAsset>> = HashMap::new();

        let resolve_pos = |actor: &str, inv: Option<&str>, created: i64| -> usize {
            if let Some(inv_id) = inv {
                if let Some(&pos) = actor_call_pos.get(inv_id) {
                    return pos;
                }
            }
            if let Some(times) = actor_call_times.get(actor) {
                let idx = times.partition_point(|&(t, _)| t < created);
                if idx < times.len() {
                    times[idx].1
                } else {
                    actor_total_verified_decisions.get(actor).copied().unwrap_or(0)
                }
            } else {
                0
            }
        };

        // Selected resources from `versions(kind = 'participation')`
        {
            let mut per_actor: HashMap<String, Vec<(usize, String)>> = HashMap::new();
            let mut stmt = db
                .prepare(
                    "SELECT v.id, v.invocation, v.created, \
                     CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.context') END \
                     FROM versions v JOIN objects o ON o.digest = v.digest \
                     WHERE v.kind = 'participation' AND v.id >= ?1 AND v.id < ?2 \
                     ORDER BY v.id, v.revision",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![&range_lo, &range_hi])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let Some(vid) = text_col(row, 0) else {
                    continue;
                };
                let Some(actor) = vid.strip_prefix(&range_lo) else {
                    continue;
                };
                let inv = text_col(row, 1);
                let created: i64 = row.get(2).unwrap_or(0);
                let ctx_json = text_col(row, 3).unwrap_or("[]").to_owned();
                let pos = resolve_pos(actor, inv, created);
                let entry = per_actor.entry(actor.to_owned()).or_default();
                let clamped = entry.last().map_or(pos, |&(prev, _)| pos.max(prev));
                entry.push((clamped, ctx_json));
            }
            for (actor, revisions) in per_actor {
                let total = actor_total_verified_decisions
                    .get(actor.as_str())
                    .copied()
                    .unwrap_or(0);
                for (i, (start_pos, ctx_json)) in revisions.iter().enumerate() {
                    if ctx_json.len() <= 2 {
                        continue;
                    }
                    let end_pos = revisions.get(i + 1).map_or(total, |&(next, _)| next);
                    let count = end_pos.saturating_sub(*start_pos);
                    if count == 0 {
                        continue;
                    }
                    let Ok(items) = serde_json::from_str::<Vec<CompactContextResource>>(ctx_json)
                    else {
                        continue;
                    };
                    for item in items {
                        let (reference, range) = match item {
                            CompactContextResource::Full(r) => (r, None),
                            CompactContextResource::Excerpt {
                                reference,
                                start,
                                end,
                            } => (reference, Some((start, end))),
                            CompactContextResource::Other(_) => {
                                continue;
                            }
                        };
                        if !reference.starts_with("asset:") && !reference.starts_with("object:") {
                            continue;
                        }
                        let Some(asset) = resolve_text_asset(db, &reference, &mut asset_cache)
                        else {
                            continue;
                        };
                        let (start, end) = match range {
                            Some((s, e)) => (s.min(asset.bytes), e.min(asset.bytes)),
                            None => (0, asset.bytes.min(MAX_UNRANGED_READ_BYTES)),
                        };
                        if end < start {
                            continue;
                        }
                        let whole = start == 0 && end == asset.bytes;
                        let cov = coverage.entry(reference).or_default();
                        if cov.path.is_none() {
                            cov.path = asset.path;
                        }
                        cov.add_many(start, end, whole, count);
                    }
                }
            }
        }

        // Open workspace files from `versions(kind = 'project_view')`
        {
            let mut per_actor: HashMap<String, Vec<(usize, String)>> = HashMap::new();
            let mut stmt = db
                .prepare(
                    "SELECT v.id, v.invocation, v.created, \
                     CASE WHEN json_valid(CAST(o.bytes AS TEXT)) \
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.files') END \
                     FROM versions v JOIN objects o ON o.digest = v.digest \
                     WHERE v.kind = 'project_view' AND v.id >= ?1 AND v.id < ?2 \
                     ORDER BY v.id, v.revision",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![&range_lo, &range_hi])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let Some(vid) = text_col(row, 0) else {
                    continue;
                };
                let Some(actor) = vid.strip_prefix(&range_lo) else {
                    continue;
                };
                let inv = text_col(row, 1);
                let created: i64 = row.get(2).unwrap_or(0);
                let files_json = text_col(row, 3).unwrap_or("[]").to_owned();
                let pos = resolve_pos(actor, inv, created);
                let entry = per_actor.entry(actor.to_owned()).or_default();
                let clamped = entry.last().map_or(pos, |&(prev, _)| pos.max(prev));
                entry.push((clamped, files_json));
            }
            for (actor, revisions) in per_actor {
                let total = actor_total_verified_decisions
                    .get(actor.as_str())
                    .copied()
                    .unwrap_or(0);
                for (i, (start_pos, files_json)) in revisions.iter().enumerate() {
                    if files_json.len() <= 2 {
                        continue;
                    }
                    let end_pos = revisions.get(i + 1).map_or(total, |&(next, _)| next);
                    let count = end_pos.saturating_sub(*start_pos);
                    if count == 0 {
                        continue;
                    }
                    let Ok(files) = serde_json::from_str::<Vec<CompactOpenedFile>>(files_json)
                    else {
                        continue;
                    };
                    for f in files {
                        if f.end < f.start {
                            continue;
                        }
                        let whole = f.start == 0 && f.end == f.bytes;
                        let cov = coverage.entry(f.reference).or_default();
                        if cov.path.is_none() {
                            cov.path = Some(f.path);
                        }
                        cov.add_many(f.start, f.end, whole, count);
                    }
                }
            }
        }
    }

    let mut tool_results_map = serde_json::Map::new();
    for (tool, count) in tool_counts {
        let mut entry = json!({ "results": count });
        match tool.as_str() {
            "asset.find" => {
                entry["scanned_text_bytes"] = find_scans.report();
            }
            "asset.search" => {
                entry["scanned_revisions"] = search_revisions.report();
            }
            "web.search" => {
                entry["results_returned"] = web_search_results.report();
                entry["result_bytes"] = web_search_bytes.report();
                entry["elapsed_seconds"] = web_search_elapsed_s.report();
            }
            "web.browse" => {
                entry["retrieved_text_bytes"] = web_browse_text_bytes.report();
                entry["links_extracted"] = web_browse_links.report();
                if web_browse_screenshot_bytes.reported > 0 {
                    entry["screenshot_bytes"] = web_browse_screenshot_bytes.report();
                }
                entry["elapsed_seconds"] = web_browse_elapsed_s.report();
            }
            "web.fetch" => {
                entry["retrieved_bytes"] = web_fetch_bytes.report();
                entry["elapsed_seconds"] = web_fetch_elapsed_s.report();
            }
            "workspace.find" => {
                entry["files_searched"] = ws_find_files.report();
                entry["matches_returned"] = ws_find_matches.report();
                entry["result_bytes"] = ws_find_bytes.report();
            }
            "workspace.list" => {
                entry["entries_listed"] = ws_list_entries.report();
                entry["result_bytes"] = ws_list_bytes.report();
            }
            "command.local" => {
                entry["output_bytes"] = cmd_local_output_bytes.report();
                entry["elapsed_seconds"] = cmd_local_elapsed_s.report();
            }
            _ => {}
        }
        tool_results_map.insert(tool, entry);
    }

    let final_totals_val = Value::Object(build_totals(&calls));
    let final_stats = Arc::new(ActivityStats::from_calls(&calls, calls.len() as u64));
    let final_receipts = build_reasoning_receipts(&calls, false);
    let final_calls: Vec<Value> = calls.iter().map(CallData::to_json).collect();
    let sources: Vec<Value> = coverage
        .into_iter()
        .map(|(reference, ranges)| ranges.report(reference))
        .collect();

    let complete_report = Arc::new(json!({
        "work": work,
        "work_reference": work_reference,
        "call_count": calls.len(),
        "states": states,
        "actors": actors,
        "verified_completed_inputs": verified_count,
        "calls_without_verified_input": calls.len().saturating_sub(verified_count),
        "first_call_created": first,
        "last_call_updated": last,
        "recorded_call_span_seconds": span,
        "events_by_kind": {},
        "effects_by_state": {},
        "decision_revisions_by_kind": {},
        "totals": final_totals_val,
        "tool_results": Value::Object(tool_results_map),
        "verified_component_json_bytes": verified_component_json_bytes,
        "verified_tray_measures": Value::Object(verified_tray_measures),
        "verified_image_bytes": verified_image_bytes.report(),
        "text_sources": sources,
        "reasoning_receipts": final_receipts,
        "calls": final_calls,
    }));

    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    if sender
        .send(UsageProgress::Complete(complete_report, Some(final_stats)))
        .is_ok()
    {
        ctx.request_repaint();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_breakdown_stamp_detects_object_and_schema_changes_across_fresh_connections() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let db_path = dir.path().join("neural.sqlite");
        {
            let writer = Connection::open(&db_path).expect("open sqlite writer");
            writer
                .execute_batch(
                    "PRAGMA journal_mode=WAL;
                     CREATE TABLE objects (digest TEXT PRIMARY KEY, bytes BLOB);",
                )
                .expect("init schema");
            writer
                .execute(
                    "INSERT INTO objects(digest, bytes) VALUES ('d1', X'0102')",
                    [],
                )
                .expect("insert object 1");
        }

        // Two brand-new read connections on an unchanged DB produce identical stamps.
        let r1 = Connection::open(&db_path).expect("open reader 1");
        let r2 = Connection::open(&db_path).expect("open reader 2");
        let s1 = capture_storage_breakdown_stamp(&r1, dir.path());
        let s2 = capture_storage_breakdown_stamp(&r2, dir.path());
        assert_eq!(s1, s2);
        assert_eq!(s1.object_count, 1);
        assert_eq!(s1.object_max_rowid, 1);

        // Inserting a second object must change the stamp on a fresh connection even if
        // file length/mtime granularity is unchanged (e.g. same-second WAL commit).
        {
            let writer = Connection::open(&db_path).expect("reopen writer");
            writer
                .execute(
                    "INSERT INTO objects(digest, bytes) VALUES ('d2', X'0304')",
                    [],
                )
                .expect("insert object 2");
        }
        let r3 = Connection::open(&db_path).expect("open reader 3");
        let s3 = capture_storage_breakdown_stamp(&r3, dir.path());
        assert_ne!(s1, s3);
        assert_eq!(s3.object_count, 2);
        assert_eq!(s3.object_max_rowid, 2);

        // Replacing an object (keeping object_count identical!) still bumps object_max_rowid.
        {
            let writer = Connection::open(&db_path).expect("reopen writer 2");
            writer
                .execute("DELETE FROM objects WHERE digest = 'd1'", [])
                .expect("delete object 1");
            writer
                .execute(
                    "INSERT INTO objects(digest, bytes) VALUES ('d3', X'0506')",
                    [],
                )
                .expect("insert object 3");
        }
        let r4 = Connection::open(&db_path).expect("open reader 4");
        let s4 = capture_storage_breakdown_stamp(&r4, dir.path());
        assert_eq!(s4.object_count, s3.object_count);
        assert_ne!(s3, s4);
        assert!(s4.object_max_rowid > s3.object_max_rowid);

        // Schema alteration bumps schema_version.
        {
            let writer = Connection::open(&db_path).expect("reopen writer 3");
            writer
                .execute("CREATE TABLE extra_check (id INTEGER PRIMARY KEY)", [])
                .expect("alter schema");
        }
        let r5 = Connection::open(&db_path).expect("open reader 5");
        let s5 = capture_storage_breakdown_stamp(&r5, dir.path());
        assert_ne!(s4.schema_version, s5.schema_version);
        assert_ne!(s4, s5);
    }
}
