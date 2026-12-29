use super::service::ByteLru;
use super::{
    revision_id_for_asset, revision_id_for_workspace, ChangeKind, FileRevision, FileRevisionLedger,
    FileSnapshotRef, RevisionSource,
};
use rusqlite::{params, Connection, InterruptHandle, OpenFlags, OptionalExtension};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const INVOCATION_META_CACHE_MAX: usize = 512;
const BLOB_STAT_CACHE_MAX: usize = 512;
const SHRINK_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const SHRINK_PERIODIC_INTERVAL: Duration = Duration::from_secs(60);

const PHASE1_TARGET_REVISIONS: usize = 150;
const PHASE1_ASSET_LIMIT: usize = 180;
const PHASE1_WS_TARGET: usize = 180;
const PHASE1_WS_MAX_SEQ_SCAN: i64 = 8_000;
const PHASE1_WS_CHUNK_SEQS: i64 = 2_000;
const PHASE1_WS_SOFT_BUDGET_MS: u64 = 18;
const PHASE1_DELIVERY_LIMIT: usize = 500;

const PHASE2_SLICE_BUDGET_MS: u64 = 12;
const PHASE2_ASSET_WINDOW_ROWS: i64 = 4_000;
const PHASE2_ASSET_CHUNK_LIMIT: usize = 120;
const PHASE2_DELIVERY_WINDOW_ROWS: i64 = 4_000;
const PHASE2_DELIVERY_CHUNK_LIMIT: usize = 200;
const PHASE2_WS_CHUNK_SEQS: i64 = 2_000;
const PHASE2_WS_CHUNK_LIMIT: usize = 120;

/// Short-lived WAL-safe read transaction guard. Always ends via `COMMIT` or
/// `ROLLBACK` on drop so an idle connection never pins a WAL snapshot.
struct ReadTxGuard<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> ReadTxGuard<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|e| format!("failed beginning read transaction: {e}"))?;
        Ok(Self { conn, active: true })
    }

    fn commit(mut self) -> Result<(), String> {
        self.active = false;
        if let Err(err) = self.conn.execute_batch("COMMIT") {
            let _ = self.conn.execute_batch("ROLLBACK");
            return Err(format!("failed committing read transaction: {err}"));
        }
        Ok(())
    }
}

impl Drop for ReadTxGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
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

fn read_data_version(conn: &Connection) -> Result<i64, rusqlite::Error> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
}

#[derive(Clone, Default)]
struct CachedInvocation {
    rationale: String,
    op_tools: HashMap<String, String>,
}

/// Bounded LRU single-pass streaming cache for invocation metadata (`rationale` + `op_id -> tool`).
/// Uses `serde::de::IgnoredAny` so huge `operations[*].input` file bodies are skipped
/// directly over the raw SQLite BLOB slice without heap allocation.
struct InvocationMetaCache {
    entries: ByteLru<String, CachedInvocation>,
}

impl Default for InvocationMetaCache {
    fn default() -> Self {
        Self {
            entries: ByteLru::new(usize::MAX, INVOCATION_META_CACHE_MAX),
        }
    }
}

impl InvocationMetaCache {
    fn get(&self, invocation_id: &str) -> Option<&CachedInvocation> {
        self.entries.peek(invocation_id)
    }

    fn ensure(
        &mut self,
        conn: &Connection,
        invocation_id: Option<&str>,
        response_digest: Option<&str>,
    ) -> Result<(), String> {
        let Some(inv_id) = invocation_id else {
            return Ok(());
        };
        if self.entries.get(inv_id).is_some() {
            return Ok(());
        }
        let mut entry = CachedInvocation::default();
        if let Some(digest) = response_digest {
            let mut stmt = conn
                .prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")
                .map_err(|e| format!("failed preparing invocation response query: {e}"))?;
            let parsed: Option<CachedInvocation> = stmt
                .query_row([digest], |r| {
                    let raw = r.get_ref(0)?.as_bytes()?;
                    Ok(parse_invocation_response_streaming(raw))
                })
                .optional()
                .map_err(|e| format!("failed querying invocation response object: {e}"))?;
            if let Some(meta) = parsed {
                entry = meta;
            }
        }
        self.entries.insert(inv_id.to_owned(), entry, 1);
        Ok(())
    }
}

fn parse_invocation_response_streaming(raw: &[u8]) -> CachedInvocation {
    let mut de = serde_json::Deserializer::from_slice(raw);
    InvResponseSeed
        .deserialize(&mut de)
        .unwrap_or_default()
}

/// Zero-allocation map key helper: borrows directly from the raw JSON slice for
/// normal unescaped keys and falls back to an owned `String` only if escaped.
struct JsonKey<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for JsonKey<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = JsonKey<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON object key")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(JsonKey(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(JsonKey(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(JsonKey(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

/// Permissive optional string: extracts `Some(String)` on JSON strings and
/// skips nulls or unexpected JSON types via `IgnoredAny` without failing.
struct PermissiveString(Option<String>);

impl<'de> Deserialize<'de> for PermissiveString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;
        impl<'de> Visitor<'de> for StrVisitor {
            type Value = PermissiveString;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional string")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(PermissiveString(Some(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(PermissiveString(Some(v)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PermissiveString(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(PermissiveString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(PermissiveString(None))
            }
        }
        deserializer.deserialize_any(StrVisitor)
    }
}

struct ReasonOnly(Option<String>);

impl<'de> Deserialize<'de> for ReasonOnly {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ReasonVisitor;
        impl<'de> Visitor<'de> for ReasonVisitor {
            type Value = ReasonOnly;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("object with optional reason")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut reason = None;
                while let Some(JsonKey(key)) = map.next_key::<JsonKey<'de>>()? {
                    if key.as_ref() == "reason" {
                        reason = map.next_value::<PermissiveString>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(ReasonOnly(reason))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ReasonOnly(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ReasonOnly(None))
            }
        }
        deserializer.deserialize_any(ReasonVisitor)
    }
}

struct MaintenanceReason(Option<String>);

impl<'de> Deserialize<'de> for MaintenanceReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaintVisitor;
        impl<'de> Visitor<'de> for MaintVisitor {
            type Value = MaintenanceReason;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unified maintenance value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut archive = None;
                let mut direct = None;
                let mut character = None;
                while let Some(JsonKey(key)) = map.next_key::<JsonKey<'de>>()? {
                    match key.as_ref() {
                        "archive" => archive = map.next_value::<ReasonOnly>()?.0,
                        "reason" => direct = map.next_value::<PermissiveString>()?.0,
                        "character" => character = map.next_value::<ReasonOnly>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let pick = |opt: Option<String>| opt.filter(|s| !s.trim().is_empty());
                Ok(MaintenanceReason(
                    pick(archive)
                        .or_else(|| pick(direct))
                        .or_else(|| pick(character)),
                ))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MaintenanceReason(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaintenanceReason(None))
            }
        }
        deserializer.deserialize_any(MaintVisitor)
    }
}

struct ContinuationOnly {
    purpose: Option<String>,
    reason: Option<String>,
}

impl<'de> Deserialize<'de> for ContinuationOnly {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContVisitor;
        impl<'de> Visitor<'de> for ContVisitor {
            type Value = ContinuationOnly;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("continuation object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut purpose = None;
                let mut reason = None;
                while let Some(JsonKey(key)) = map.next_key::<JsonKey<'de>>()? {
                    match key.as_ref() {
                        "purpose" => purpose = map.next_value::<PermissiveString>()?.0,
                        "reason" => reason = map.next_value::<PermissiveString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(ContinuationOnly { purpose, reason })
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ContinuationOnly {
                    purpose: None,
                    reason: None,
                })
            }
        }
        deserializer.deserialize_any(ContVisitor)
    }
}

struct OpIdTool(Option<String>, Option<String>);

impl<'de> Deserialize<'de> for OpIdTool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OpVisitor;
        impl<'de> Visitor<'de> for OpVisitor {
            type Value = OpIdTool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("operation object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id = None;
                let mut tool = None;
                while let Some(JsonKey(key)) = map.next_key::<JsonKey<'de>>()? {
                    match key.as_ref() {
                        "id" => id = map.next_value::<PermissiveString>()?.0,
                        "tool" => tool = map.next_value::<PermissiveString>()?.0,
                        // Explicitly skip `input` and all other fields via IgnoredAny
                        // so multi-megabyte file contents are never allocated.
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(OpIdTool(id, tool))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OpIdTool(None, None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OpIdTool(None, None))
            }
        }
        deserializer.deserialize_any(OpVisitor)
    }
}

struct OpToolsSeq(HashMap<String, String>);

impl<'de> Deserialize<'de> for OpToolsSeq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqVisitor;
        impl<'de> Visitor<'de> for SeqVisitor {
            type Value = OpToolsSeq;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("operations array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = HashMap::new();
                while let Some(OpIdTool(id, tool)) = seq.next_element::<OpIdTool>()? {
                    if let (Some(id), Some(tool)) = (id, tool) {
                        if !id.is_empty() && !tool.is_empty() {
                            out.insert(id, tool);
                        }
                    }
                }
                Ok(OpToolsSeq(out))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OpToolsSeq(HashMap::new()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OpToolsSeq(HashMap::new()))
            }
        }
        deserializer.deserialize_any(SeqVisitor)
    }
}

struct InvResponseSeed;

impl<'de> DeserializeSeed<'de> for InvResponseSeed {
    type Value = CachedInvocation;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct InvVisitor;
        impl<'de> Visitor<'de> for InvVisitor {
            type Value = CachedInvocation;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("invocation response object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut maint_reason: Option<String> = None;
                let mut work_reason: Option<String> = None;
                let mut cont_purpose: Option<String> = None;
                let mut cont_reason: Option<String> = None;
                let mut op_tools = HashMap::new();

                while let Some(JsonKey(key)) = map.next_key::<JsonKey<'de>>()? {
                    match key.as_ref() {
                        "maintenance" => {
                            if let Some(reason) = map.next_value::<MaintenanceReason>()?.0 {
                                maint_reason = Some(reason);
                            }
                        }
                        "work" => {
                            work_reason = map.next_value::<ReasonOnly>()?.0;
                        }
                        "continuation" => {
                            let c = map.next_value::<ContinuationOnly>()?;
                            cont_purpose = c.purpose;
                            cont_reason = c.reason;
                        }
                        "operations" => {
                            op_tools = map.next_value::<OpToolsSeq>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let rationale = non_empty_trimmed(maint_reason.as_deref())
                    .or_else(|| non_empty_trimmed(work_reason.as_deref()))
                    .or_else(|| non_empty_trimmed(cont_purpose.as_deref()))
                    .or_else(|| non_empty_trimmed(cont_reason.as_deref()))
                    .unwrap_or_default();

                Ok(CachedInvocation {
                    rationale,
                    op_tools,
                })
            }
        }
        deserializer.deserialize_any(InvVisitor)
    }
}

/// Bounded LRU deduplicated cache for `(length(bytes), media)` keyed by object digest.
struct BlobStatCache {
    entries: ByteLru<String, (Option<u64>, String)>,
}

impl Default for BlobStatCache {
    fn default() -> Self {
        Self {
            entries: ByteLru::new(usize::MAX, BLOB_STAT_CACHE_MAX),
        }
    }
}

impl BlobStatCache {
    fn get_or_fetch(
        &mut self,
        conn: &Connection,
        digest: &str,
    ) -> Result<(Option<u64>, String), String> {
        if let Some(hit) = self.entries.get(digest) {
            return Ok(hit.clone());
        }
        let mut stmt = conn
            .prepare_cached("SELECT length(bytes), media FROM objects WHERE digest = ?1")
            .map_err(|e| format!("failed preparing blob stat query: {e}"))?;
        let found: Option<(Option<i64>, String)> = stmt
            .query_row([digest], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(|e| format!("failed querying blob stat: {e}"))?;
        let stat = match found {
            Some((len_i64, media)) => (non_negative_u64(len_i64), media),
            None => (None, String::new()),
        };
        self.entries.insert(digest.to_owned(), stat.clone(), 1);
        Ok(stat)
    }
}

#[derive(Clone)]
struct LastAssetState {
    snapshot: FileSnapshotRef,
    origin_decision: Option<String>,
    origin_operation: Option<String>,
    retired: bool,
}

#[derive(Clone)]
struct LastPathState {
    snapshot: FileSnapshotRef,
    asset_id: Option<String>,
}

#[derive(Clone)]
struct PrefetchedAssetPrev {
    path: String,
    blob_digest: String,
    origin_decision: Option<String>,
    origin_operation: Option<String>,
    retired: bool,
}

#[derive(Deserialize)]
struct AssetBodyLite {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    blob: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    last_content_author: Option<String>,
    #[serde(default)]
    organized_by: Option<String>,
    #[serde(default)]
    organization_reason: Option<String>,
    #[serde(default)]
    organized_in_work: Option<String>,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    origin_decision: Option<String>,
    #[serde(default)]
    origin_operation: Option<String>,
    #[serde(default)]
    retired: bool,
    #[serde(default)]
    resource: Option<ResourceSummaryLite>,
}

#[derive(Deserialize)]
struct ResourceSummaryLite {
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Deserialize)]
struct DeliveryBodyLite {
    #[serde(default)]
    artifacts: Vec<String>,
}

#[derive(Deserialize)]
struct DeliveryEventLite {
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    record: Option<DeliveryBodyLite>,
}

#[derive(Deserialize)]
struct ToolEventLite {
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    result: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SuccessFlag {
    Bool(bool),
    Int(i64),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct ToolResultLite {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    replacements: Option<u64>,
    #[serde(default)]
    error: Option<IgnoredAny>,
    #[serde(default)]
    success: Option<SuccessFlag>,
}

#[derive(Clone)]
struct PendingAssetRow {
    rowid: i64,
    asset_id: String,
    revision: i64,
    created: i64,
    invocation_id: Option<String>,
    inv_rowid: Option<i64>,
    inv_actor: Option<String>,
    inv_work: Option<String>,
    inv_response_digest: Option<String>,
    path: String,
    blob_digest: String,
    owner: Option<String>,
    last_content_author: Option<String>,
    organized_by: Option<String>,
    organization_reason: Option<String>,
    organized_in_work: Option<String>,
    body_work: Option<String>,
    origin_decision: Option<String>,
    origin_operation: Option<String>,
    retired: bool,
    resource_summary: Option<String>,
    blob_bytes: Option<u64>,
    blob_media: String,
    blob_resolved: bool,
    prefetched_prev: Option<PrefetchedAssetPrev>,
}

#[derive(Clone)]
struct PendingWorkspaceRow {
    seq: i64,
    created: i64,
    work_id: String,
    actor: String,
    invocation_id: Option<String>,
    inv_rowid: Option<i64>,
    inv_response_digest: Option<String>,
    tool: String,
    path: String,
    blob_digest: String,
    bytes: Option<u64>,
    media: String,
    replacements: Option<u64>,
}

struct RawWorkspaceCandidate {
    seq: i64,
    created: i64,
    work_id: String,
    actor: String,
    invocation_id: Option<String>,
    inv_rowid: Option<i64>,
    inv_response_digest: Option<String>,
    tool: String,
    result_digest: String,
}

enum PendingEntry {
    Asset(Box<PendingAssetRow>),
    Workspace(Box<PendingWorkspaceRow>),
}

impl PendingEntry {
    fn sort_key(&self) -> (i64, i64, u8, i64) {
        match self {
            Self::Asset(a) => (a.created, a.inv_rowid.unwrap_or(0), 0, a.rowid),
            Self::Workspace(w) => (w.created, w.inv_rowid.unwrap_or(0), 1, w.seq),
        }
    }
}

struct BackfillState {
    partial_ver_floor: i64,
    partial_evt_floor: i64,
    deliveries_done: bool,
    delivery_cursor_rowid: i64,
    delivery_target_rowid: i64,
    assets_done: bool,
    asset_cursor_rowid: i64,
    workspace_done: bool,
    ws_cursor_seq: i64,
    hist_assets: Vec<PendingAssetRow>,
    hist_workspace: Vec<PendingWorkspaceRow>,
    tail_assets: Vec<PendingAssetRow>,
    tail_workspace: Vec<PendingWorkspaceRow>,
}

fn normalize_path_key(path: &str) -> String {
    let trimmed = path.trim();
    trimmed.strip_prefix("./").unwrap_or(trimmed).to_owned()
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn non_negative_u64(val: Option<i64>) -> Option<u64> {
    val.and_then(|n| u64::try_from(n).ok())
}

fn parse_delivery_handle(handle: &str) -> Option<(&str, i64)> {
    let rest = handle.strip_prefix("delivery:")?;
    let (id, rev_str) = rest.rsplit_once('@')?;
    let rev = rev_str.parse::<i64>().ok()?;
    if id.is_empty() {
        return None;
    }
    Some((id, rev))
}

fn insert_sorted_unique(vec: &mut Vec<usize>, idx: usize) {
    if vec.last().copied().is_none_or(|last| idx > last) {
        vec.push(idx);
        return;
    }
    if let Err(pos) = vec.binary_search(&idx) {
        vec.insert(pos, idx);
    }
}

fn row_bytes<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> Result<&'a [u8], String> {
    row.get_ref(idx)
        .map_err(|e| e.to_string())?
        .as_bytes()
        .map_err(|e| e.to_string())
}

fn row_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> Result<&'a str, String> {
    row.get_ref(idx)
        .map_err(|e| e.to_string())?
        .as_str()
        .map_err(|e| e.to_string())
}

fn parse_asset_row(
    row: &rusqlite::Row<'_>,
    has_prev_col: bool,
) -> Result<Option<PendingAssetRow>, String> {
    let raw_bytes = row_bytes(row, 9)?;
    let Ok(body) = serde_json::from_slice::<AssetBodyLite>(raw_bytes) else {
        return Ok(None);
    };
    let (Some(path), Some(blob_digest)) = (body.path, body.blob) else {
        return Ok(None);
    };
    if path.trim().is_empty() || blob_digest.trim().is_empty() {
        return Ok(None);
    }

    let prefetched_prev = if has_prev_col {
        match row.get_ref(10).ok().and_then(|v| v.as_bytes().ok()) {
            Some(prev_raw) => serde_json::from_slice::<AssetBodyLite>(prev_raw)
                .ok()
                .and_then(|pb| {
                    let prev_path = pb.path?;
                    let prev_blob = pb.blob?;
                    if prev_path.trim().is_empty() || prev_blob.trim().is_empty() {
                        return None;
                    }
                    Some(PrefetchedAssetPrev {
                        path: prev_path,
                        blob_digest: prev_blob,
                        origin_decision: pb.origin_decision,
                        origin_operation: pb.origin_operation,
                        retired: pb.retired,
                    })
                }),
            None => None,
        }
    } else {
        None
    };

    Ok(Some(PendingAssetRow {
        rowid: row.get(0).map_err(|e| e.to_string())?,
        asset_id: row.get(1).map_err(|e| e.to_string())?,
        revision: row.get(2).map_err(|e| e.to_string())?,
        created: row.get(3).map_err(|e| e.to_string())?,
        invocation_id: row.get(4).map_err(|e| e.to_string())?,
        inv_rowid: row.get(5).map_err(|e| e.to_string())?,
        inv_actor: row.get(6).map_err(|e| e.to_string())?,
        inv_work: row.get(7).map_err(|e| e.to_string())?,
        inv_response_digest: row.get(8).map_err(|e| e.to_string())?,
        path,
        blob_digest,
        owner: body.owner,
        last_content_author: body.last_content_author,
        organized_by: body.organized_by,
        organization_reason: body.organization_reason,
        organized_in_work: body.organized_in_work,
        body_work: body.work,
        origin_decision: body.origin_decision,
        origin_operation: body.origin_operation,
        retired: body.retired,
        resource_summary: body.resource.and_then(|r| r.summary),
        blob_bytes: None,
        blob_media: String::new(),
        blob_resolved: false,
        prefetched_prev,
    }))
}

fn parse_workspace_candidate(row: &rusqlite::Row<'_>) -> Result<Option<RawWorkspaceCandidate>, String> {
    let raw_bytes = row_bytes(row, 7)?;
    let Ok(ev) = serde_json::from_slice::<ToolEventLite>(raw_bytes) else {
        return Ok(None);
    };
    let Some(tool) = ev.tool else {
        return Ok(None);
    };
    if tool != "workspace.write" && tool != "workspace.edit" {
        return Ok(None);
    }
    let Some(result_digest) = ev
        .result
        .as_deref()
        .and_then(|r| r.strip_prefix("object:"))
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    Ok(Some(RawWorkspaceCandidate {
        seq: row.get(0).map_err(|e| e.to_string())?,
        created: row.get(1).map_err(|e| e.to_string())?,
        work_id: row.get(2).map_err(|e| e.to_string())?,
        actor: row.get(3).map_err(|e| e.to_string())?,
        invocation_id: row.get(4).map_err(|e| e.to_string())?,
        inv_rowid: row.get(5).map_err(|e| e.to_string())?,
        inv_response_digest: row.get(6).map_err(|e| e.to_string())?,
        tool,
        result_digest,
    }))
}

fn resolve_workspace_candidate(
    conn: &Connection,
    blob_cache: &mut BlobStatCache,
    cand: RawWorkspaceCandidate,
) -> Result<Option<PendingWorkspaceRow>, String> {
    let mut stmt = conn
        .prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")
        .map_err(|e| format!("failed preparing tool result lookup: {e}"))?;
    let parsed: Option<Option<ToolResultLite>> = stmt
        .query_row([cand.result_digest.as_str()], |r| {
            let raw = r.get_ref(0)?.as_bytes()?;
            Ok(serde_json::from_slice::<ToolResultLite>(raw).ok())
        })
        .optional()
        .map_err(|e| format!("failed querying tool result object: {e}"))?;
    let Some(Some(res)) = parsed else {
        return Ok(None);
    };
    let failed = res.error.is_some()
        || matches!(
            res.success,
            Some(SuccessFlag::Bool(false)) | Some(SuccessFlag::Int(0))
        );
    if failed {
        return Ok(None);
    }
    let (Some(path), Some(blob_digest)) = (res.path, res.sha256) else {
        return Ok(None);
    };
    if path.trim().is_empty() || blob_digest.trim().is_empty() {
        return Ok(None);
    }
    let (stat_bytes, media) = blob_cache.get_or_fetch(conn, &blob_digest)?;
    Ok(Some(PendingWorkspaceRow {
        seq: cand.seq,
        created: cand.created,
        work_id: cand.work_id,
        actor: cand.actor,
        invocation_id: cand.invocation_id,
        inv_rowid: cand.inv_rowid,
        inv_response_digest: cand.inv_response_digest,
        tool: cand.tool,
        path,
        blob_digest,
        bytes: res.bytes.or(stat_bytes),
        media,
        replacements: res.replacements,
    }))
}

/// Off-thread progressive & incremental tracker for file revisions across
/// retained library assets and workspace file edits. Never run on the UI thread.
pub struct LedgerTracker {
    initialized: bool,
    is_complete: bool,
    generation: u64,
    max_version_rowid: i64,
    max_event_seq: i64,
    next_sort_order: i64,
    revisions: Arc<Vec<FileRevision>>,
    by_id: Arc<HashMap<u64, usize>>,
    by_persona: BTreeMap<String, Vec<usize>>,
    by_path: BTreeMap<String, Vec<usize>>,
    by_work: BTreeMap<String, Vec<usize>>,
    by_asset_rev: HashMap<(String, i64), usize>,
    by_asset_handle: BTreeMap<String, usize>,
    by_delivery_ref: BTreeMap<String, Vec<usize>>,
    last_by_asset: HashMap<String, LastAssetState>,
    last_by_path: HashMap<String, LastPathState>,
    workspace_path_rev: HashMap<String, u32>,
    registered_keys: HashSet<(String, String, String)>,
    deliveries_by_asset: HashMap<String, Vec<String>>,
    seen_deliveries: HashSet<String>,
    invocation_cache: InvocationMetaCache,
    blob_stat_cache: BlobStatCache,
    backfill: Option<BackfillState>,
}

impl Default for LedgerTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LedgerTracker {
    pub fn new() -> Self {
        Self {
            initialized: false,
            is_complete: true,
            generation: 0,
            max_version_rowid: 0,
            max_event_seq: 0,
            next_sort_order: 1,
            revisions: Arc::new(Vec::new()),
            by_id: Arc::new(HashMap::new()),
            by_persona: BTreeMap::new(),
            by_path: BTreeMap::new(),
            by_work: BTreeMap::new(),
            by_asset_rev: HashMap::new(),
            by_asset_handle: BTreeMap::new(),
            by_delivery_ref: BTreeMap::new(),
            last_by_asset: HashMap::new(),
            last_by_path: HashMap::new(),
            workspace_path_rev: HashMap::new(),
            registered_keys: HashSet::new(),
            deliveries_by_asset: HashMap::new(),
            seen_deliveries: HashSet::new(),
            invocation_cache: InvocationMetaCache::default(),
            blob_stat_cache: BlobStatCache::default(),
            backfill: None,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn is_complete(&self) -> bool {
        self.is_complete
    }

    /// Phase 1 (`< 40ms` target): reverse-scans newest `<= 180` asset versions (with exact
    /// PK-joined `previous` snapshot) and bounded newest `<= 180` workspace edits, publishing
    /// up to the newest 150 revisions immediately (`is_complete = false` unless the whole DB fit).
    pub fn load_phase1(
        &mut self,
        conn: &Connection,
    ) -> Result<Option<Arc<FileRevisionLedger>>, String> {
        let (cur_max_ver, cur_max_evt) = read_cursors(conn)?;

        if cur_max_ver == 0 && cur_max_evt == 0 {
            self.max_version_rowid = 0;
            self.max_event_seq = 0;
            self.initialized = true;
            self.is_complete = true;
            self.backfill = None;
            return Ok(Some(self.publish()));
        }

        let deliveries_exhausted = self.load_phase1_deliveries(conn, cur_max_ver)?;
        let (mut phase1_assets, partial_ver_floor, assets_exhausted) =
            self.query_assets_phase1(conn, cur_max_ver)?;
        let (mut phase1_workspace, partial_evt_floor, workspace_exhausted) =
            self.query_workspace_phase1(conn, cur_max_evt)?;

        // Reverse from DESC scan order into chronological ASC order.
        phase1_assets.reverse();
        phase1_workspace.reverse();

        self.max_version_rowid = cur_max_ver;
        self.max_event_seq = cur_max_evt;
        self.initialized = true;

        let all_exhausted = deliveries_exhausted && assets_exhausted && workspace_exhausted;
        if all_exhausted {
            self.is_complete = true;
            self.backfill = None;
            self.ingest_batch(conn, phase1_assets, phase1_workspace)?;
            return Ok(Some(self.publish()));
        }

        // Save full Phase 1 raw rows for exact chronological RAM replay stitch in Phase 2.
        let bf = BackfillState {
            partial_ver_floor,
            partial_evt_floor,
            deliveries_done: deliveries_exhausted,
            delivery_cursor_rowid: 0,
            delivery_target_rowid: cur_max_ver,
            assets_done: assets_exhausted || partial_ver_floor <= 0,
            asset_cursor_rowid: 0,
            workspace_done: workspace_exhausted || partial_evt_floor <= 0,
            ws_cursor_seq: 0,
            hist_assets: Vec::new(),
            hist_workspace: Vec::new(),
            tail_assets: phase1_assets.clone(),
            tail_workspace: phase1_workspace.clone(),
        };
        self.backfill = Some(bf);
        self.is_complete = false;

        // Pre-record (invocation, path, sha256) for all Phase 1 assets so same-invocation
        // workspace writes are deduplicated on Frame 1.
        for a in &phase1_assets {
            if let Some(inv_id) = a.invocation_id.as_deref() {
                self.registered_keys.insert((
                    inv_id.to_owned(),
                    normalize_path_key(&a.path),
                    a.blob_digest.clone(),
                ));
            }
        }

        let mut entries = Vec::with_capacity(phase1_assets.len() + phase1_workspace.len());
        for a in phase1_assets {
            entries.push(PendingEntry::Asset(Box::new(a)));
        }
        for w in phase1_workspace {
            let dedup = w.invocation_id.as_deref().is_some_and(|inv_id| {
                self.registered_keys.contains(&(
                    inv_id.to_owned(),
                    normalize_path_key(&w.path),
                    w.blob_digest.clone(),
                ))
            });
            if !dedup {
                entries.push(PendingEntry::Workspace(Box::new(w)));
            }
        }
        entries.sort_by_key(PendingEntry::sort_key);

        let kept_entries = if entries.len() > PHASE1_TARGET_REVISIONS {
            let split = entries.len() - PHASE1_TARGET_REVISIONS;
            let tail = entries.split_off(split);

            // Seed `last_by_path` from the skipped prefix ONLY for paths that actually
            // appear in the newest 150 entries, so Frame 1 workspace edits get accurate
            // `previous` snapshots without extra SQLite reads on unreferenced paths.
            let mut needed_paths: HashSet<String> = HashSet::new();
            for entry in &tail {
                let p = match entry {
                    PendingEntry::Asset(a) => normalize_path_key(&a.path),
                    PendingEntry::Workspace(w) => normalize_path_key(&w.path),
                };
                needed_paths.insert(p);
            }
            struct PrefixLastRow {
                path: String,
                blob_digest: String,
                bytes: Option<u64>,
                media: String,
                reference: String,
                asset_id: Option<String>,
                resolved: bool,
            }
            let mut prefix_last: HashMap<String, PrefixLastRow> = HashMap::new();
            for entry in entries {
                match entry {
                    PendingEntry::Asset(a) => {
                        let a = *a;
                        let pk = normalize_path_key(&a.path);
                        if needed_paths.contains(&pk) {
                            let handle = format!("asset:{}@{}", a.asset_id, a.revision);
                            prefix_last.insert(
                                pk,
                                PrefixLastRow {
                                    path: a.path,
                                    blob_digest: a.blob_digest,
                                    bytes: a.blob_bytes,
                                    media: a.blob_media,
                                    reference: handle,
                                    asset_id: Some(a.asset_id),
                                    resolved: a.blob_resolved,
                                },
                            );
                        }
                    }
                    PendingEntry::Workspace(w) => {
                        let pk = normalize_path_key(&w.path);
                        if needed_paths.contains(&pk) {
                            let reference = format!("object:{}", w.blob_digest);
                            prefix_last.insert(
                                pk,
                                PrefixLastRow {
                                    path: w.path,
                                    blob_digest: w.blob_digest,
                                    bytes: w.bytes,
                                    media: w.media,
                                    reference,
                                    asset_id: None,
                                    resolved: true,
                                },
                            );
                        }
                    }
                }
            }
            for (pk, row) in prefix_last {
                let (bytes, media) = if row.resolved {
                    (row.bytes, row.media)
                } else {
                    self.blob_stat_cache.get_or_fetch(conn, &row.blob_digest)?
                };
                self.last_by_path.insert(
                    pk,
                    LastPathState {
                        snapshot: FileSnapshotRef {
                            path: row.path,
                            blob_digest: row.blob_digest,
                            bytes,
                            media,
                            reference: row.reference,
                        },
                        asset_id: row.asset_id,
                    },
                );
            }

            tail
        } else {
            entries
        };

        for entry in kept_entries {
            match entry {
                PendingEntry::Asset(a) => {
                    self.ingest_asset(conn, *a)?;
                }
                PendingEntry::Workspace(w) => {
                    let _ = self.ingest_workspace(conn, *w)?;
                }
            }
        }

        Ok(Some(self.publish()))
    }

    /// Live incremental tail update (`< 0.2ms` typical). Safe both during Phase 2
    /// backfill (records new rows into `BackfillState`'s tail buffer too) and after completion.
    pub fn refresh_live(
        &mut self,
        conn: &Connection,
    ) -> Result<Option<Arc<FileRevisionLedger>>, String> {
        let (cur_max_ver, cur_max_evt) = read_cursors(conn)?;
        if cur_max_ver <= self.max_version_rowid && cur_max_evt <= self.max_event_seq {
            return Ok(None);
        }

        let assets = if cur_max_ver > self.max_version_rowid {
            self.query_assets_incremental(conn, self.max_version_rowid, cur_max_ver)?
        } else {
            Vec::new()
        };

        let (workspace, deliveries_changed) = if cur_max_evt > self.max_event_seq {
            self.query_events_incremental(conn, self.max_event_seq, cur_max_evt)?
        } else {
            (Vec::new(), false)
        };

        self.max_version_rowid = self.max_version_rowid.max(cur_max_ver);
        self.max_event_seq = self.max_event_seq.max(cur_max_evt);

        if assets.is_empty() && workspace.is_empty() && !deliveries_changed {
            return Ok(None);
        }

        if let Some(bf) = self.backfill.as_mut() {
            bf.tail_assets.extend(assets.iter().cloned());
            bf.tail_workspace.extend(workspace.iter().cloned());
        }

        let ingested_any = self.ingest_batch(conn, assets, workspace)?;
        if !ingested_any && !deliveries_changed {
            return Ok(None);
        }

        Ok(Some(self.publish()))
    }

    /// Phase 2 preemptible backfill slice (`<= 12ms` soft budget).
    /// Advances historical deliveries, assets, and workspace cursors toward Phase 1's floors,
    /// warming `BlobStatCache` & `InvocationMetaCache` along the way. Once all historical
    /// ranges are complete, executes an exact chronological RAM replay stitch, flips
    /// `is_complete = true`, bumps `generation`, and returns the final complete ledger.
    pub fn step_backfill_slice(
        &mut self,
        conn: &Connection,
        budget: Duration,
    ) -> Result<Option<Arc<FileRevisionLedger>>, String> {
        let Some(mut bf) = self.backfill.take() else {
            self.is_complete = true;
            return Ok(None);
        };

        let slice_start = Instant::now();
        let outcome = self.advance_backfill_within_budget(conn, &mut bf, slice_start, budget);
        if let Err(err) = outcome {
            self.backfill = Some(bf);
            return Err(err);
        }

        if !bf.deliveries_done || !bf.assets_done || !bf.workspace_done {
            self.backfill = Some(bf);
            return Ok(None);
        }

        // Pre-warm caches for any un-warmed Phase 1 tail rows BEFORE clearing partial
        // ledger state, so a transient SQLite error leaves both `bf` and `self` intact.
        if let Err(err) = self.prewarm_tail_for_stitch(conn, &mut bf) {
            self.backfill = Some(bf);
            return Err(err);
        }

        // All rows & caches are warm in RAM — execute atomic chronological stitch!
        let ledger = self.finish_backfill_stitch(conn, bf)?;
        Ok(Some(ledger))
    }

    fn prewarm_tail_for_stitch(
        &mut self,
        conn: &Connection,
        bf: &mut BackfillState,
    ) -> Result<(), String> {
        for asset in &mut bf.tail_assets {
            if !asset.blob_resolved {
                let (bytes, media) = self
                    .blob_stat_cache
                    .get_or_fetch(conn, &asset.blob_digest)?;
                asset.blob_bytes = bytes;
                asset.blob_media = media;
                asset.blob_resolved = true;
            }
            asset.prefetched_prev = None;
            self.invocation_cache.ensure(
                conn,
                asset.invocation_id.as_deref(),
                asset.inv_response_digest.as_deref(),
            )?;
        }
        for ws in &bf.tail_workspace {
            self.invocation_cache.ensure(
                conn,
                ws.invocation_id.as_deref(),
                ws.inv_response_digest.as_deref(),
            )?;
        }
        Ok(())
    }

    fn advance_backfill_within_budget(
        &mut self,
        conn: &Connection,
        bf: &mut BackfillState,
        slice_start: Instant,
        budget: Duration,
    ) -> Result<(), String> {
        // 1. Historical deliveries (only when Phase 1 hit its 500-row cap)
        while !bf.deliveries_done && slice_start.elapsed() < budget {
            if bf.delivery_cursor_rowid >= bf.delivery_target_rowid {
                bf.deliveries_done = true;
                break;
            }
            let lo = bf.delivery_cursor_rowid;
            let hi = (lo + PHASE2_DELIVERY_WINDOW_ROWS).min(bf.delivery_target_rowid);
            let mut stmt = conn
                .prepare_cached(
                    "SELECT v.rowid, v.id, v.revision, vo.bytes
                     FROM versions v
                     CROSS JOIN objects vo ON vo.digest = v.digest
                     WHERE v.rowid > ?1 AND v.rowid <= ?2 AND +v.kind = 'delivery'
                     ORDER BY v.rowid ASC
                     LIMIT ?3",
                )
                .map_err(|e| format!("failed preparing backfill deliveries query: {e}"))?;
            let mut rows = stmt
                .query(params![lo, hi, PHASE2_DELIVERY_CHUNK_LIMIT as i64])
                .map_err(|e| format!("failed querying backfill deliveries: {e}"))?;

            let mut raw_count = 0usize;
            let mut last_rowid = lo;
            let mut batch: Vec<(String, Vec<String>)> = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("failed reading backfill delivery row: {e}"))?
            {
                raw_count += 1;
                last_rowid = row.get(0).map_err(|e| e.to_string())?;
                let id: String = row.get(1).map_err(|e| e.to_string())?;
                let rev: i64 = row.get(2).map_err(|e| e.to_string())?;
                let raw_bytes = row_bytes(row, 3)?;
                if let Ok(parsed) = serde_json::from_slice::<DeliveryBodyLite>(raw_bytes) {
                    batch.push((format!("delivery:{id}@{rev}"), parsed.artifacts));
                }
            }
            drop(rows);
            drop(stmt);

            for (dref, artifacts) in batch {
                let _ = self.record_delivery(&dref, artifacts);
            }

            bf.delivery_cursor_rowid = if raw_count >= PHASE2_DELIVERY_CHUNK_LIMIT {
                last_rowid
            } else {
                hi
            };
            if bf.delivery_cursor_rowid >= bf.delivery_target_rowid {
                bf.deliveries_done = true;
            }
        }

        // 2. Historical asset versions in (asset_cursor_rowid, partial_ver_floor]
        while !bf.assets_done && slice_start.elapsed() < budget {
            if bf.asset_cursor_rowid >= bf.partial_ver_floor {
                bf.assets_done = true;
                break;
            }
            let lo = bf.asset_cursor_rowid;
            let hi = (lo + PHASE2_ASSET_WINDOW_ROWS).min(bf.partial_ver_floor);

            let mut chunk: Vec<PendingAssetRow> = Vec::new();
            let mut raw_count = 0usize;
            let mut last_rowid = lo;
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT
                            v.rowid,
                            v.id,
                            v.revision,
                            v.created,
                            v.invocation,
                            i.rowid,
                            i.actor,
                            i.work,
                            i.response,
                            vo.bytes
                         FROM versions v
                         CROSS JOIN objects vo ON vo.digest = v.digest
                         LEFT JOIN invocations i ON i.id = v.invocation
                         WHERE v.rowid > ?1 AND v.rowid <= ?2 AND +v.kind = 'asset'
                         ORDER BY v.rowid ASC
                         LIMIT ?3",
                    )
                    .map_err(|e| format!("failed preparing backfill assets query: {e}"))?;
                let mut rows = stmt
                    .query(params![lo, hi, PHASE2_ASSET_CHUNK_LIMIT as i64])
                    .map_err(|e| format!("failed querying backfill assets: {e}"))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| format!("failed reading backfill asset row: {e}"))?
                {
                    raw_count += 1;
                    last_rowid = row.get(0).map_err(|e| e.to_string())?;
                    if let Some(asset) = parse_asset_row(row, false)? {
                        chunk.push(asset);
                    }
                }
            }

            // Pre-warm deduplicated blob stats & invocation metadata while inside slice.
            for asset in &mut chunk {
                let (bytes, media) = self
                    .blob_stat_cache
                    .get_or_fetch(conn, &asset.blob_digest)?;
                asset.blob_bytes = bytes;
                asset.blob_media = media;
                asset.blob_resolved = true;
                self.invocation_cache.ensure(
                    conn,
                    asset.invocation_id.as_deref(),
                    asset.inv_response_digest.as_deref(),
                )?;
            }

            bf.hist_assets.extend(chunk);
            bf.asset_cursor_rowid = if raw_count >= PHASE2_ASSET_CHUNK_LIMIT {
                last_rowid
            } else {
                hi
            };
            if bf.asset_cursor_rowid >= bf.partial_ver_floor {
                bf.assets_done = true;
            }
        }

        // 3. Historical workspace edits in (ws_cursor_seq, partial_evt_floor]
        while !bf.workspace_done && slice_start.elapsed() < budget {
            if bf.ws_cursor_seq >= bf.partial_evt_floor {
                bf.workspace_done = true;
                break;
            }
            let lo = bf.ws_cursor_seq;
            let hi = (lo + PHASE2_WS_CHUNK_SEQS).min(bf.partial_evt_floor);

            let mut candidates: Vec<RawWorkspaceCandidate> = Vec::new();
            let mut raw_count = 0usize;
            let mut last_seq = lo;
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT
                            e.seq,
                            e.created,
                            e.work,
                            e.actor,
                            e.invocation,
                            i.rowid,
                            i.response,
                            eo.bytes
                         FROM events e
                         CROSS JOIN objects eo ON eo.digest = e.digest
                         LEFT JOIN invocations i ON i.id = e.invocation
                         WHERE e.seq > ?1
                           AND e.seq <= ?2
                           AND e.kind = 'tool_result'
                           AND (
                               instr(eo.bytes, CAST('workspace.write' AS BLOB)) > 0
                               OR instr(eo.bytes, CAST('workspace.edit' AS BLOB)) > 0
                           )
                         ORDER BY e.seq ASC
                         LIMIT ?3",
                    )
                    .map_err(|e| format!("failed preparing backfill workspace query: {e}"))?;
                let mut rows = stmt
                    .query(params![lo, hi, PHASE2_WS_CHUNK_LIMIT as i64])
                    .map_err(|e| format!("failed querying backfill workspace events: {e}"))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| format!("failed reading backfill workspace row: {e}"))?
                {
                    raw_count += 1;
                    last_seq = row.get(0).map_err(|e| e.to_string())?;
                    if let Some(cand) = parse_workspace_candidate(row)? {
                        candidates.push(cand);
                    }
                }
            }

            for cand in candidates {
                if let Some(ws_row) =
                    resolve_workspace_candidate(conn, &mut self.blob_stat_cache, cand)?
                {
                    self.invocation_cache.ensure(
                        conn,
                        ws_row.invocation_id.as_deref(),
                        ws_row.inv_response_digest.as_deref(),
                    )?;
                    bf.hist_workspace.push(ws_row);
                }
            }

            bf.ws_cursor_seq = if raw_count >= PHASE2_WS_CHUNK_LIMIT {
                last_seq
            } else {
                hi
            };
            if bf.ws_cursor_seq >= bf.partial_evt_floor {
                bf.workspace_done = true;
            }
        }

        Ok(())
    }

    fn finish_backfill_stitch(
        &mut self,
        conn: &Connection,
        mut bf: BackfillState,
    ) -> Result<Arc<FileRevisionLedger>, String> {
        let mut all_assets = bf.hist_assets;
        all_assets.append(&mut bf.tail_assets);
        let mut all_workspace = bf.hist_workspace;
        all_workspace.append(&mut bf.tail_workspace);

        // Reset derived ledger state while preserving `generation`, cursors,
        // `deliveries_by_asset`, `seen_deliveries`, `invocation_cache`, and `blob_stat_cache`.
        let cap = all_assets.len() + all_workspace.len();
        self.revisions = Arc::new(Vec::with_capacity(cap));
        self.by_id = Arc::new(HashMap::with_capacity(cap));
        self.by_persona.clear();
        self.by_path.clear();
        self.by_work.clear();
        self.by_asset_rev.clear();
        self.by_asset_handle.clear();
        self.by_delivery_ref.clear();
        self.last_by_asset.clear();
        self.last_by_path.clear();
        self.workspace_path_rev.clear();
        self.registered_keys.clear();
        self.next_sort_order = 1;

        self.ingest_batch(conn, all_assets, all_workspace)?;
        self.is_complete = true;
        Ok(self.publish())
    }

    fn load_phase1_deliveries(
        &mut self,
        conn: &Connection,
        max_rowid: i64,
    ) -> Result<bool, String> {
        let mut batch: Vec<(i64, String, Vec<String>)> = Vec::new();
        let mut raw_count = 0usize;
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT v.rowid, v.id, v.revision, vo.bytes
                     FROM versions v
                     CROSS JOIN objects vo ON vo.digest = v.digest
                     WHERE v.kind = 'delivery' AND v.rowid <= ?1
                     LIMIT ?2",
                )
                .map_err(|e| format!("failed preparing phase1 deliveries query: {e}"))?;
            let mut rows = stmt
                .query(params![max_rowid, PHASE1_DELIVERY_LIMIT as i64])
                .map_err(|e| format!("failed querying phase1 deliveries: {e}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("failed reading phase1 delivery row: {e}"))?
            {
                raw_count += 1;
                let rowid: i64 = row.get(0).map_err(|e| e.to_string())?;
                let id: String = row.get(1).map_err(|e| e.to_string())?;
                let rev: i64 = row.get(2).map_err(|e| e.to_string())?;
                let raw_bytes = row_bytes(row, 3)?;
                if let Ok(parsed) = serde_json::from_slice::<DeliveryBodyLite>(raw_bytes) {
                    batch.push((rowid, format!("delivery:{id}@{rev}"), parsed.artifacts));
                }
            }
        }
        batch.sort_by_key(|(rowid, _, _)| *rowid);
        for (_, dref, artifacts) in batch {
            let _ = self.record_delivery(&dref, artifacts);
        }
        Ok(raw_count < PHASE1_DELIVERY_LIMIT)
    }

    fn record_delivery(&mut self, delivery_ref: &str, artifacts: Vec<String>) -> bool {
        if !self.seen_deliveries.insert(delivery_ref.to_owned()) {
            return false;
        }
        let mut mutated_existing = false;
        for asset_ref in artifacts {
            let refs = self
                .deliveries_by_asset
                .entry(asset_ref.clone())
                .or_default();
            if !refs.iter().any(|existing| existing == delivery_ref) {
                refs.push(delivery_ref.to_owned());
            }
            if let Some(&idx) = self.by_asset_handle.get(&asset_ref) {
                let revs = Arc::make_mut(&mut self.revisions);
                if let Some(rev) = revs.get_mut(idx) {
                    if !rev
                        .delivery_refs
                        .iter()
                        .any(|existing| existing == delivery_ref)
                    {
                        rev.delivery_refs.push(delivery_ref.to_owned());
                        mutated_existing = true;
                    }
                    insert_sorted_unique(
                        self.by_delivery_ref
                            .entry(delivery_ref.to_owned())
                            .or_default(),
                        idx,
                    );
                }
            }
        }
        mutated_existing
    }

    fn lookup_delivery_version(
        &mut self,
        conn: &Connection,
        delivery_ref: &str,
    ) -> Result<bool, String> {
        if self.seen_deliveries.contains(delivery_ref) {
            return Ok(false);
        }
        let Some((id, rev)) = parse_delivery_handle(delivery_ref) else {
            return Ok(false);
        };
        let parsed: Option<Option<DeliveryBodyLite>> = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT vo.bytes
                     FROM versions v
                     CROSS JOIN objects vo ON vo.digest = v.digest
                     WHERE v.kind = 'delivery' AND v.id = ?1 AND v.revision = ?2",
                )
                .map_err(|e| format!("failed preparing delivery lookup: {e}"))?;
            stmt.query_row(params![id, rev], |r| {
                let raw = r.get_ref(0)?.as_bytes()?;
                Ok(serde_json::from_slice::<DeliveryBodyLite>(raw).ok())
            })
            .optional()
            .map_err(|e| format!("failed looking up delivery version: {e}"))?
        };
        if let Some(Some(body)) = parsed {
            return Ok(self.record_delivery(delivery_ref, body.artifacts));
        }
        Ok(false)
    }

    /// Reverse-scans newest `<= 180` asset versions with PK-joined previous snapshot (`pv` + `pvo`).
    /// Returns `(rows_in_desc_order, partial_ver_floor, assets_exhausted)`.
    /// Invariant: every valid asset with `rowid > partial_ver_floor && rowid <= max_rowid`
    /// is returned; no asset with `rowid <= partial_ver_floor` is returned.
    fn query_assets_phase1(
        &self,
        conn: &Connection,
        max_rowid: i64,
    ) -> Result<(Vec<PendingAssetRow>, i64, bool), String> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT
                    v.rowid,
                    v.id,
                    v.revision,
                    v.created,
                    v.invocation,
                    i.rowid,
                    i.actor,
                    i.work,
                    i.response,
                    vo.bytes,
                    pvo.bytes
                 FROM versions v
                 CROSS JOIN objects vo ON vo.digest = v.digest
                 LEFT JOIN invocations i ON i.id = v.invocation
                 LEFT JOIN versions pv
                   ON v.revision > 1
                  AND pv.kind = 'asset'
                  AND pv.id = v.id
                  AND pv.revision = v.revision - 1
                 LEFT JOIN objects pvo ON pvo.digest = pv.digest
                 WHERE v.rowid <= ?1 AND +v.kind = 'asset'
                 ORDER BY v.rowid DESC
                 LIMIT ?2",
            )
            .map_err(|e| format!("failed preparing phase1 asset query: {e}"))?;
        let probe_limit = (PHASE1_ASSET_LIMIT + 1) as i64;
        let mut rows = stmt
            .query(params![max_rowid, probe_limit])
            .map_err(|e| format!("failed querying phase1 assets: {e}"))?;

        let mut out = Vec::with_capacity(PHASE1_ASSET_LIMIT);
        let mut raw_seen = 0usize;
        let mut last_kept_rowid = max_rowid;
        let mut has_older = false;

        while let Some(row) = rows
            .next()
            .map_err(|e| format!("failed reading phase1 asset row: {e}"))?
        {
            raw_seen += 1;
            if raw_seen > PHASE1_ASSET_LIMIT {
                has_older = true;
                break;
            }
            last_kept_rowid = row.get(0).map_err(|e| e.to_string())?;
            if let Some(asset) = parse_asset_row(row, true)? {
                out.push(asset);
            }
        }

        if has_older {
            let floor = last_kept_rowid.saturating_sub(1);
            Ok((out, floor, floor <= 0))
        } else {
            Ok((out, 0, true))
        }
    }

    /// Reverse-scans newest `<= 180` workspace edits in bounded reverse windows
    /// (cap 8,000 seqs or 18ms soft budget).
    /// Returns `(rows_in_desc_order, partial_evt_floor, workspace_exhausted)`.
    /// Invariant: every valid workspace edit with `seq > partial_evt_floor && seq <= max_seq`
    /// is returned; no workspace edit with `seq <= partial_evt_floor` is returned.
    fn query_workspace_phase1(
        &mut self,
        conn: &Connection,
        max_seq: i64,
    ) -> Result<(Vec<PendingWorkspaceRow>, i64, bool), String> {
        if max_seq <= 0 {
            return Ok((Vec::new(), 0, true));
        }

        let ws_start = Instant::now();
        let soft_budget = Duration::from_millis(PHASE1_WS_SOFT_BUDGET_MS);
        let min_seq_cap = max_seq.saturating_sub(PHASE1_WS_MAX_SEQ_SCAN);

        let mut out = Vec::with_capacity(PHASE1_WS_TARGET);
        let mut hi = max_seq;
        let mut partial_evt_floor = max_seq;

        while hi > min_seq_cap && out.len() < PHASE1_WS_TARGET {
            if ws_start.elapsed() >= soft_budget {
                break;
            }
            let lo = hi.saturating_sub(PHASE1_WS_CHUNK_SEQS).max(min_seq_cap);
            let remaining = PHASE1_WS_TARGET - out.len();
            let sql_limit = (remaining as i64) + 32;

            let mut candidates: Vec<RawWorkspaceCandidate> = Vec::new();
            let mut raw_seen = 0i64;
            let mut last_raw_seq = hi;
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT
                            e.seq,
                            e.created,
                            e.work,
                            e.actor,
                            e.invocation,
                            i.rowid,
                            i.response,
                            eo.bytes
                         FROM events e
                         CROSS JOIN objects eo ON eo.digest = e.digest
                         LEFT JOIN invocations i ON i.id = e.invocation
                         WHERE e.seq <= ?1
                           AND e.seq > ?2
                           AND e.kind = 'tool_result'
                           AND (
                               instr(eo.bytes, CAST('workspace.write' AS BLOB)) > 0
                               OR instr(eo.bytes, CAST('workspace.edit' AS BLOB)) > 0
                           )
                         ORDER BY e.seq DESC
                         LIMIT ?3",
                    )
                    .map_err(|e| format!("failed preparing phase1 workspace query: {e}"))?;
                let mut rows = stmt
                    .query(params![hi, lo, sql_limit])
                    .map_err(|e| format!("failed querying phase1 workspace events: {e}"))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| format!("failed reading phase1 workspace row: {e}"))?
                {
                    raw_seen += 1;
                    last_raw_seq = row.get(0).map_err(|e| e.to_string())?;
                    if let Some(cand) = parse_workspace_candidate(row)? {
                        candidates.push(cand);
                    }
                }
            }

            let mut hit_target = false;
            for cand in candidates {
                let seq = cand.seq;
                if let Some(ws_row) =
                    resolve_workspace_candidate(conn, &mut self.blob_stat_cache, cand)?
                {
                    out.push(ws_row);
                    if out.len() >= PHASE1_WS_TARGET {
                        partial_evt_floor = seq.saturating_sub(1);
                        hit_target = true;
                        break;
                    }
                }
            }

            if hit_target {
                break;
            }
            if raw_seen >= sql_limit {
                partial_evt_floor = last_raw_seq.saturating_sub(1);
                hi = partial_evt_floor;
            } else {
                partial_evt_floor = lo;
                hi = lo;
            }
        }

        let exhausted = partial_evt_floor <= 0;
        Ok((out, partial_evt_floor, exhausted))
    }

    fn query_assets_incremental(
        &self,
        conn: &Connection,
        after_rowid: i64,
        max_rowid: i64,
    ) -> Result<Vec<PendingAssetRow>, String> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT
                    v.rowid,
                    v.id,
                    v.revision,
                    v.created,
                    v.invocation,
                    i.rowid,
                    i.actor,
                    i.work,
                    i.response,
                    vo.bytes,
                    pvo.bytes
                 FROM versions v
                 CROSS JOIN objects vo ON vo.digest = v.digest
                 LEFT JOIN invocations i ON i.id = v.invocation
                 LEFT JOIN versions pv
                   ON v.revision > 1
                  AND pv.kind = 'asset'
                  AND pv.id = v.id
                  AND pv.revision = v.revision - 1
                 LEFT JOIN objects pvo ON pvo.digest = pv.digest
                 WHERE v.rowid > ?1 AND v.rowid <= ?2 AND +v.kind = 'asset'
                 ORDER BY v.rowid ASC",
            )
            .map_err(|e| format!("failed preparing incremental asset query: {e}"))?;
        let mut rows = stmt
            .query(params![after_rowid, max_rowid])
            .map_err(|e| format!("failed querying incremental assets: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("failed reading incremental asset row: {e}"))?
        {
            if let Some(asset) = parse_asset_row(row, true)? {
                out.push(asset);
            }
        }
        Ok(out)
    }

    fn query_events_incremental(
        &mut self,
        conn: &Connection,
        after_seq: i64,
        max_seq: i64,
    ) -> Result<(Vec<PendingWorkspaceRow>, bool), String> {
        enum IncEvent {
            Delivery(DeliveryEventLite),
            Workspace(RawWorkspaceCandidate),
        }

        let mut parsed_events: Vec<IncEvent> = Vec::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT
                        e.seq,
                        e.kind,
                        e.created,
                        e.work,
                        e.actor,
                        e.invocation,
                        i.rowid,
                        i.response,
                        eo.bytes
                     FROM events e
                     CROSS JOIN objects eo ON eo.digest = e.digest
                     LEFT JOIN invocations i ON i.id = e.invocation
                     WHERE e.seq > ?1
                       AND e.seq <= ?2
                       AND e.kind IN ('tool_result', 'delivery')
                     ORDER BY e.seq ASC",
                )
                .map_err(|e| format!("failed preparing incremental events query: {e}"))?;
            let mut rows = stmt
                .query(params![after_seq, max_seq])
                .map_err(|e| format!("failed querying incremental events: {e}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("failed reading incremental event row: {e}"))?
            {
                let kind = row_str(row, 1)?;
                let raw_bytes = row_bytes(row, 8)?;

                if kind == "delivery" {
                    if let Ok(parsed) = serde_json::from_slice::<DeliveryEventLite>(raw_bytes) {
                        parsed_events.push(IncEvent::Delivery(parsed));
                    }
                    continue;
                }

                if kind == "tool_result" {
                    let Ok(ev) = serde_json::from_slice::<ToolEventLite>(raw_bytes) else {
                        continue;
                    };
                    let Some(tool) = ev.tool else {
                        continue;
                    };
                    if tool != "workspace.write" && tool != "workspace.edit" {
                        continue;
                    }
                    let Some(result_digest) = ev
                        .result
                        .as_deref()
                        .and_then(|r| r.strip_prefix("object:"))
                        .filter(|d| !d.is_empty())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    parsed_events.push(IncEvent::Workspace(RawWorkspaceCandidate {
                        seq: row.get(0).map_err(|e| e.to_string())?,
                        created: row.get(2).map_err(|e| e.to_string())?,
                        work_id: row.get(3).map_err(|e| e.to_string())?,
                        actor: row.get(4).map_err(|e| e.to_string())?,
                        invocation_id: row.get(5).map_err(|e| e.to_string())?,
                        inv_rowid: row.get(6).map_err(|e| e.to_string())?,
                        inv_response_digest: row.get(7).map_err(|e| e.to_string())?,
                        tool,
                        result_digest,
                    }));
                }
            }
        }

        let mut workspace = Vec::new();
        let mut deliveries_changed = false;
        let mut pending_delivery_refs = Vec::new();

        for ev in parsed_events {
            match ev {
                IncEvent::Delivery(parsed) => {
                    if let Some(delivery_ref) = parsed.reference {
                        if let Some(record) = parsed.record {
                            if self.record_delivery(&delivery_ref, record.artifacts) {
                                deliveries_changed = true;
                            }
                        } else if !self.seen_deliveries.contains(&delivery_ref) {
                            pending_delivery_refs.push(delivery_ref);
                        }
                    }
                }
                IncEvent::Workspace(cand) => {
                    if let Some(ws_row) =
                        resolve_workspace_candidate(conn, &mut self.blob_stat_cache, cand)?
                    {
                        workspace.push(ws_row);
                    }
                }
            }
        }

        for delivery_ref in pending_delivery_refs {
            if self.lookup_delivery_version(conn, &delivery_ref)? {
                deliveries_changed = true;
            }
        }

        Ok((workspace, deliveries_changed))
    }

    fn ingest_batch(
        &mut self,
        conn: &Connection,
        assets: Vec<PendingAssetRow>,
        workspace: Vec<PendingWorkspaceRow>,
    ) -> Result<bool, String> {
        if assets.is_empty() && workspace.is_empty() {
            return Ok(false);
        }

        // Pre-record (invocation, path, sha256) for all asset rows in this batch so
        // same-invocation workspace.write/edit rows are deterministically deduplicated
        // regardless of timestamp tie ordering.
        for a in &assets {
            if let Some(inv_id) = a.invocation_id.as_deref() {
                self.registered_keys.insert((
                    inv_id.to_owned(),
                    normalize_path_key(&a.path),
                    a.blob_digest.clone(),
                ));
            }
        }

        let mut entries = Vec::with_capacity(assets.len() + workspace.len());
        for a in assets {
            entries.push(PendingEntry::Asset(Box::new(a)));
        }
        for w in workspace {
            entries.push(PendingEntry::Workspace(Box::new(w)));
        }
        entries.sort_by_key(PendingEntry::sort_key);

        let mut ingested = false;
        for entry in entries {
            match entry {
                PendingEntry::Asset(a) => {
                    self.ingest_asset(conn, *a)?;
                    ingested = true;
                }
                PendingEntry::Workspace(w) => {
                    if self.ingest_workspace(conn, *w)? {
                        ingested = true;
                    }
                }
            }
        }
        Ok(ingested)
    }

    fn ingest_asset(&mut self, conn: &Connection, mut row: PendingAssetRow) -> Result<(), String> {
        if !row.blob_resolved {
            let (bytes, media) = self.blob_stat_cache.get_or_fetch(conn, &row.blob_digest)?;
            row.blob_bytes = bytes;
            row.blob_media = media;
            row.blob_resolved = true;
        }

        self.invocation_cache.ensure(
            conn,
            row.invocation_id.as_deref(),
            row.inv_response_digest.as_deref(),
        )?;

        let handle = format!("asset:{}@{}", row.asset_id, row.revision);
        let path_key = normalize_path_key(&row.path);

        let mut last_asset = self.last_by_asset.get(&row.asset_id).cloned();
        let exact_prev = if row.revision > 1 {
            if let Some(snap) = self
                .by_asset_rev
                .get(&(row.asset_id.clone(), row.revision - 1))
                .and_then(|&idx| self.revisions.get(idx))
                .map(|rev| rev.current.clone())
                .or_else(|| last_asset.as_ref().map(|s| s.snapshot.clone()))
            {
                Some(snap)
            } else if let Some(pref) = row.prefetched_prev.take() {
                let (prev_bytes, prev_media) = self
                    .blob_stat_cache
                    .get_or_fetch(conn, &pref.blob_digest)?;
                let snap = FileSnapshotRef {
                    path: pref.path,
                    blob_digest: pref.blob_digest,
                    bytes: prev_bytes,
                    media: prev_media,
                    reference: format!("asset:{}@{}", row.asset_id, row.revision - 1),
                };
                if last_asset.is_none() {
                    last_asset = Some(LastAssetState {
                        snapshot: snap.clone(),
                        origin_decision: pref.origin_decision,
                        origin_operation: pref.origin_operation,
                        retired: pref.retired,
                    });
                }
                Some(snap)
            } else {
                None
            }
        } else {
            None
        };

        let last_path = self.last_by_path.get(&path_key).cloned();

        let (previous, linked_by_asset, prev_path_asset_id) = if let Some(prev) = exact_prev {
            (Some(prev), true, Some(row.asset_id.clone()))
        } else if let Some(prev_path) = last_path {
            (Some(prev_path.snapshot), false, prev_path.asset_id)
        } else {
            (None, false, None)
        };

        let cached_inv = row
            .invocation_id
            .as_deref()
            .and_then(|id| self.invocation_cache.get(id));

        let is_organize = if let Some(inv_id) = row.invocation_id.as_deref() {
            let diff_decision = row.origin_decision.as_deref() != Some(inv_id)
                && (row.organized_by.is_some() || row.organization_reason.is_some());
            let same_origin_repeat = last_asset.as_ref().is_some_and(|la| {
                la.snapshot.blob_digest == row.blob_digest
                    && la.origin_decision == row.origin_decision
                    && la.origin_operation == row.origin_operation
                    && (row.organized_by.is_some() || row.organization_reason.is_some())
            });
            diff_decision || same_origin_repeat
        } else {
            false
        };

        let tool = if is_organize {
            "asset.organize".to_owned()
        } else if let Some(op_id) = row.origin_operation.as_deref() {
            cached_inv
                .and_then(|inv| inv.op_tools.get(op_id))
                .cloned()
                .unwrap_or_else(|| {
                    if row.invocation_id.is_some() {
                        "asset.save".to_owned()
                    } else {
                        "asset.import".to_owned()
                    }
                })
        } else if row.invocation_id.is_some() {
            "asset.save".to_owned()
        } else {
            "asset.import".to_owned()
        };

        let change_kind = if row.retired && !last_asset.as_ref().is_some_and(|la| la.retired) {
            ChangeKind::Retired
        } else {
            match &previous {
                None => ChangeKind::Created,
                Some(prev) => {
                    if prev.blob_digest == row.blob_digest {
                        ChangeKind::MetadataOnly
                    } else if linked_by_asset {
                        ChangeKind::Modified
                    } else if prev_path_asset_id.is_some() {
                        ChangeKind::PathRecreated
                    } else {
                        ChangeKind::Modified
                    }
                }
            }
        };

        let persona_id = if is_organize {
            non_empty_trimmed(row.inv_actor.as_deref())
                .or_else(|| non_empty_trimmed(row.organized_by.as_deref()))
                .or_else(|| non_empty_trimmed(row.owner.as_deref()))
        } else {
            non_empty_trimmed(row.inv_actor.as_deref())
                .or_else(|| non_empty_trimmed(row.owner.as_deref()))
                .or_else(|| non_empty_trimmed(row.last_content_author.as_deref()))
        }
        .unwrap_or_else(|| "user".to_owned());

        let content_author = non_empty_trimmed(row.last_content_author.as_deref())
            .or_else(|| non_empty_trimmed(row.owner.as_deref()))
            .or_else(|| non_empty_trimmed(row.inv_actor.as_deref()))
            .unwrap_or_else(|| persona_id.clone());

        let work_id = if is_organize {
            non_empty_trimmed(row.inv_work.as_deref())
                .or_else(|| non_empty_trimmed(row.organized_in_work.as_deref()))
                .or_else(|| non_empty_trimmed(row.body_work.as_deref()))
        } else {
            non_empty_trimmed(row.inv_work.as_deref())
                .or_else(|| non_empty_trimmed(row.body_work.as_deref()))
        }
        .unwrap_or_default();

        let description = if is_organize {
            non_empty_trimmed(row.organization_reason.as_deref())
                .or_else(|| cached_inv.and_then(|inv| non_empty_trimmed(Some(&inv.rationale))))
                .unwrap_or_default()
        } else {
            cached_inv
                .and_then(|inv| non_empty_trimmed(Some(&inv.rationale)))
                .or_else(|| non_empty_trimmed(row.resource_summary.as_deref()))
                .unwrap_or_default()
        };

        let current = FileSnapshotRef {
            path: row.path,
            blob_digest: row.blob_digest,
            bytes: row.blob_bytes,
            media: row.blob_media,
            reference: handle.clone(),
        };

        let delivery_refs = self
            .deliveries_by_asset
            .get(&handle)
            .cloned()
            .unwrap_or_default();

        let id = revision_id_for_asset(row.rowid);
        let sort_order = self.next_sort_order;
        self.next_sort_order += 1;

        let rev = FileRevision {
            id,
            created: row.created,
            sort_order,
            persona_id,
            content_author,
            work_id,
            source: RevisionSource::Asset {
                asset_id: row.asset_id.clone(),
                revision: row.revision,
                tool,
            },
            change_kind,
            previous,
            current: current.clone(),
            description,
            delivery_refs,
        };

        let idx = self.push_revision(rev);
        self.by_asset_rev
            .insert((row.asset_id.clone(), row.revision), idx);
        self.by_asset_handle.insert(handle, idx);

        let unversioned = format!("asset:{}", row.asset_id);
        let should_update_latest = match self
            .by_asset_handle
            .get(&unversioned)
            .and_then(|&prev_idx| self.revisions.get(prev_idx))
        {
            Some(FileRevision {
                source:
                    RevisionSource::Asset {
                        revision: prev_rev, ..
                    },
                ..
            }) => row.revision >= *prev_rev,
            _ => true,
        };
        if should_update_latest {
            self.by_asset_handle.insert(unversioned, idx);
        }

        self.last_by_asset.insert(
            row.asset_id.clone(),
            LastAssetState {
                snapshot: current.clone(),
                origin_decision: row.origin_decision,
                origin_operation: row.origin_operation,
                retired: row.retired,
            },
        );
        self.last_by_path.insert(
            path_key,
            LastPathState {
                snapshot: current,
                asset_id: Some(row.asset_id),
            },
        );
        Ok(())
    }

    fn ingest_workspace(
        &mut self,
        conn: &Connection,
        row: PendingWorkspaceRow,
    ) -> Result<bool, String> {
        let path_key = normalize_path_key(&row.path);
        if let Some(inv_id) = row.invocation_id.as_deref() {
            if self.registered_keys.contains(&(
                inv_id.to_owned(),
                path_key.clone(),
                row.blob_digest.clone(),
            )) {
                return Ok(false);
            }
        }

        self.invocation_cache.ensure(
            conn,
            row.invocation_id.as_deref(),
            row.inv_response_digest.as_deref(),
        )?;

        let previous = self.last_by_path.get(&path_key).map(|p| p.snapshot.clone());
        let change_kind = match &previous {
            None => ChangeKind::Created,
            Some(prev) if prev.blob_digest == row.blob_digest => ChangeKind::MetadataOnly,
            Some(_) => ChangeKind::Modified,
        };

        let path_rev = {
            let counter = self
                .workspace_path_rev
                .entry(path_key.clone())
                .or_insert(0);
            *counter = counter.saturating_add(1);
            *counter
        };

        let description = row
            .invocation_id
            .as_deref()
            .and_then(|id| self.invocation_cache.get(id))
            .map(|inv| inv.rationale.clone())
            .unwrap_or_default();

        let persona_id = non_empty_trimmed(Some(row.actor.as_str()))
            .unwrap_or_else(|| "user".to_owned());

        let current = FileSnapshotRef {
            path: row.path,
            blob_digest: row.blob_digest.clone(),
            bytes: row.bytes,
            media: row.media,
            reference: format!("object:{}", row.blob_digest),
        };

        let id = revision_id_for_workspace(row.seq);
        let sort_order = self.next_sort_order;
        self.next_sort_order += 1;

        let rev = FileRevision {
            id,
            created: row.created,
            sort_order,
            persona_id: persona_id.clone(),
            content_author: persona_id,
            work_id: row.work_id,
            source: RevisionSource::Workspace {
                tool: row.tool,
                path_rev,
                replacements: row.replacements,
            },
            change_kind,
            previous,
            current: current.clone(),
            description,
            delivery_refs: Vec::new(),
        };

        self.push_revision(rev);
        self.last_by_path.insert(
            path_key,
            LastPathState {
                snapshot: current,
                asset_id: None,
            },
        );
        Ok(true)
    }

    fn push_revision(&mut self, rev: FileRevision) -> usize {
        let rev_id = rev.id;
        let persona_id = rev.persona_id.clone();
        let path = rev.current.path.clone();
        let work_id = rev.work_id.clone();
        let delivery_refs = rev.delivery_refs.clone();
        let revs = Arc::make_mut(&mut self.revisions);
        let idx = revs.len();
        revs.push(rev);
        Arc::make_mut(&mut self.by_id).insert(rev_id, idx);
        self.by_persona.entry(persona_id).or_default().push(idx);
        self.by_path.entry(path).or_default().push(idx);
        if !work_id.is_empty() {
            self.by_work.entry(work_id).or_default().push(idx);
        }
        for dref in delivery_refs {
            insert_sorted_unique(self.by_delivery_ref.entry(dref).or_default(), idx);
        }
        idx
    }

    fn publish(&mut self) -> Arc<FileRevisionLedger> {
        self.generation += 1;
        let mut persona_counts: Vec<(String, usize)> = self
            .by_persona
            .iter()
            .map(|(pid, idxs)| (pid.clone(), idxs.len()))
            .collect();
        persona_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        Arc::new(FileRevisionLedger {
            generation: self.generation,
            revisions: Arc::clone(&self.revisions),
            by_persona: self.by_persona.clone(),
            by_path: self.by_path.clone(),
            by_work: self.by_work.clone(),
            by_asset_handle: self.by_asset_handle.clone(),
            by_delivery_ref: self.by_delivery_ref.clone(),
            persona_counts,
            by_id: Arc::clone(&self.by_id),
        })
    }
}

fn read_cursors(conn: &Connection) -> Result<(i64, i64), String> {
    let cur_max_ver: i64 = conn
        .prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM versions")
        .and_then(|mut stmt| stmt.query_row([], |r| r.get(0)))
        .map_err(|e| format!("failed reading versions cursor: {e}"))?;
    let cur_max_evt: i64 = conn
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")
        .and_then(|mut stmt| stmt.query_row([], |r| r.get(0)))
        .map_err(|e| format!("failed reading events cursor: {e}"))?;
    Ok((cur_max_ver, cur_max_evt))
}

pub enum WorkerCommand {
    Nudge,
    Shutdown,
}

/// Persistent single-thread background worker for `LedgerTracker`.
///
/// Owns a single persistent read-only SQLite connection (`PRAGMA query_only=ON`,
/// `PRAGMA cache_size=-2048`, `PRAGMA mmap_size=0`), gates nudges on `PRAGMA data_version` (`< 0.01ms`
/// when idle & complete), publishes newest `<= 150` revisions in `< 40ms` (Phase 1),
/// and backfills full history in preemptible `<= 12ms` WAL-safe slices (Phase 2).
pub struct LedgerWorker {
    cmd_tx: Option<mpsc::Sender<WorkerCommand>>,
    out_rx: mpsc::Receiver<Result<Arc<FileRevisionLedger>, String>>,
    handle: Option<JoinHandle<()>>,
    shutdown_flag: Arc<AtomicBool>,
    interrupt_slot: Arc<Mutex<Option<InterruptHandle>>>,
}

impl LedgerWorker {
    pub fn spawn(root: PathBuf, ctx: eframe::egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (out_tx, out_rx) = mpsc::channel::<Result<Arc<FileRevisionLedger>, String>>();
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let interrupt_slot: Arc<Mutex<Option<InterruptHandle>>> = Arc::new(Mutex::new(None));

        let worker_shutdown = Arc::clone(&shutdown_flag);
        let worker_interrupt = Arc::clone(&interrupt_slot);
        let spawned = thread::Builder::new()
            .name("delta-ledger".to_owned())
            .spawn(move || {
                ledger_worker_loop(
                    root,
                    ctx,
                    cmd_rx,
                    out_tx,
                    worker_shutdown,
                    worker_interrupt,
                )
            });

        let (cmd_tx, handle) = match spawned {
            Ok(handle) => {
                // Phase 1 takes < 25ms, so kick it off immediately to populate Frame 1.
                let _ = cmd_tx.send(WorkerCommand::Nudge);
                (Some(cmd_tx), Some(handle))
            }
            Err(_) => (None, None),
        };

        Self {
            cmd_tx,
            out_rx,
            handle,
            shutdown_flag,
            interrupt_slot,
        }
    }

    pub fn nudge(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(WorkerCommand::Nudge);
        }
    }

    pub fn poll(&mut self) -> Option<Arc<FileRevisionLedger>> {
        let mut updated = None;
        loop {
            match self.out_rx.try_recv() {
                Ok(Ok(ledger)) => {
                    updated = Some(ledger);
                }
                Ok(Err(_)) => {}
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        updated
    }

    pub fn shutdown(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        {
            let guard = self
                .interrupt_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(ih) = guard.as_ref() {
                ih.interrupt();
            }
        }
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
            // Otherwise drop cleanly so workspace switches / shutdown never freeze the UI thread;
            // `shutdown_flag` + SQLite `InterruptHandle::interrupt()` abort the worker immediately.
        }
    }
}

impl Drop for LedgerWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct LedgerInterruptGuard {
    slot: Arc<Mutex<Option<InterruptHandle>>>,
}

impl LedgerInterruptGuard {
    fn set(&self, handle: Option<InterruptHandle>) {
        let mut guard = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = handle;
    }
}

impl Drop for LedgerInterruptGuard {
    fn drop(&mut self) {
        self.set(None);
    }
}

fn ledger_worker_loop(
    root: PathBuf,
    ctx: eframe::egui::Context,
    cmd_rx: mpsc::Receiver<WorkerCommand>,
    out_tx: mpsc::Sender<Result<Arc<FileRevisionLedger>, String>>,
    shutdown_flag: Arc<AtomicBool>,
    interrupt_slot: Arc<Mutex<Option<InterruptHandle>>>,
) {
    let mut tracker = LedgerTracker::new();
    let mut conn: Option<Connection> = None;
    let mut last_data_version: Option<i64> = None;
    let mut db_dirty = false;
    let mut last_shrink = Instant::now();
    let interrupt_guard = LedgerInterruptGuard {
        slot: interrupt_slot,
    };

    while !shutdown_flag.load(Ordering::Acquire) {
        let mut should_check_live = false;
        let mut shutdown = shutdown_flag.load(Ordering::Acquire);

        if tracker.is_initialized() && !tracker.is_complete() {
            // Active Phase 2 backfill: drain any pending commands without blocking.
            loop {
                match cmd_rx.try_recv() {
                    Ok(WorkerCommand::Nudge) => should_check_live = true,
                    Ok(WorkerCommand::Shutdown) => {
                        shutdown = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        shutdown = true;
                        break;
                    }
                }
            }
        } else {
            if db_dirty && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
                if let Some(db) = conn.as_ref() {
                    let _ = db.execute_batch("PRAGMA shrink_memory;");
                }
                db_dirty = false;
                last_shrink = Instant::now();
            }
            // Idle (zero CPU polling once memory is shrunk): block until nudged or shut down.
            if db_dirty && conn.is_some() {
                match cmd_rx.recv_timeout(SHRINK_IDLE_TIMEOUT) {
                    Ok(WorkerCommand::Nudge) => should_check_live = true,
                    Ok(WorkerCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !shutdown_flag.load(Ordering::Acquire) {
                            if let Some(db) = conn.as_ref() {
                                let _ = db.execute_batch("PRAGMA shrink_memory;");
                            }
                            db_dirty = false;
                            last_shrink = Instant::now();
                        }
                        continue;
                    }
                }
            } else {
                match cmd_rx.recv() {
                    Ok(WorkerCommand::Nudge) => should_check_live = true,
                    Ok(WorkerCommand::Shutdown) | Err(_) => break,
                }
            }
            // Coalesce burst nudges.
            loop {
                match cmd_rx.try_recv() {
                    Ok(WorkerCommand::Nudge) => {}
                    Ok(WorkerCommand::Shutdown) => {
                        shutdown = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        shutdown = true;
                        break;
                    }
                }
            }
        }

        if shutdown || shutdown_flag.load(Ordering::Acquire) {
            break;
        }

        if conn.is_none() {
            match open_readonly_db(&root) {
                Ok(opened) => {
                    interrupt_guard.set(Some(opened.get_interrupt_handle()));
                    conn = Some(opened);
                    last_data_version = None;
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(err) => {
                    interrupt_guard.set(None);
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if out_tx.send(Err(err.to_string())).is_err() {
                        break;
                    }
                    crate::desktop::design::request_data_repaint(&ctx);
                    if tracker.is_initialized() && !tracker.is_complete() {
                        match cmd_rx.recv() {
                            Ok(WorkerCommand::Nudge) => continue,
                            Ok(WorkerCommand::Shutdown) | Err(_) => break,
                        }
                    }
                    continue;
                }
            }
        }

        let mut phase1_just_published = false;

        if should_check_live || !tracker.is_initialized() {
            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }
            let Some(db) = conn.as_ref() else {
                continue;
            };
            let dv = match read_data_version(db) {
                Ok(v) => v,
                Err(err) => {
                    conn = None;
                    interrupt_guard.set(None);
                    last_data_version = None;
                    db_dirty = false;
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if out_tx
                        .send(Err(format!("failed reading PRAGMA data_version: {err}")))
                        .is_err()
                    {
                        break;
                    }
                    crate::desktop::design::request_data_repaint(&ctx);
                    continue;
                }
            };

            // Fast-path gate: when initialized and data_version is unchanged, skip DB read (< 0.01ms).
            if !tracker.is_initialized() || last_data_version != Some(dv) {
                let was_initialized = tracker.is_initialized();
                let outcome = (|| -> Result<Option<Arc<FileRevisionLedger>>, String> {
                    let tx = ReadTxGuard::begin(db)?;
                    let res = if !was_initialized {
                        tracker.load_phase1(db)?
                    } else {
                        tracker.refresh_live(db)?
                    };
                    tx.commit()?;
                    Ok(res)
                })();

                match outcome {
                    Ok(maybe_ledger) => {
                        last_data_version = Some(dv);
                        db_dirty = true;
                        if shutdown_flag.load(Ordering::Acquire) {
                            break;
                        }
                        if let Some(ledger) = maybe_ledger {
                            if out_tx.send(Ok(ledger)).is_err() {
                                break;
                            }
                            crate::desktop::design::request_data_repaint(&ctx);
                            if !was_initialized {
                                phase1_just_published = true;
                            }
                        }
                    }
                    Err(err) => {
                        conn = None;
                        interrupt_guard.set(None);
                        last_data_version = None;
                        db_dirty = false;
                        if shutdown_flag.load(Ordering::Acquire) {
                            break;
                        }
                        if out_tx.send(Err(err)).is_err() {
                            break;
                        }
                        crate::desktop::design::request_data_repaint(&ctx);
                        continue;
                    }
                }
            }
        }

        // Loop back right after Phase 1 publish so any Shutdown/Nudge arriving during Phase 1
        // is processed before beginning Phase 2 backfill slices.
        if phase1_just_published || shutdown_flag.load(Ordering::Acquire) {
            continue;
        }

        if tracker.is_initialized() && !tracker.is_complete() {
            let Some(db) = conn.as_ref() else {
                continue;
            };
            let slice_outcome = (|| -> Result<Option<Arc<FileRevisionLedger>>, String> {
                let tx = ReadTxGuard::begin(db)?;
                let res = tracker
                    .step_backfill_slice(db, Duration::from_millis(PHASE2_SLICE_BUDGET_MS))?;
                tx.commit()?;
                Ok(res)
            })();

            match slice_outcome {
                Ok(Some(final_ledger)) => {
                    db_dirty = true;
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if out_tx.send(Ok(final_ledger)).is_err() {
                        break;
                    }
                    crate::desktop::design::request_data_repaint(&ctx);
                }
                Ok(None) => {
                    db_dirty = true;
                }
                Err(err) => {
                    conn = None;
                    interrupt_guard.set(None);
                    last_data_version = None;
                    db_dirty = false;
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if out_tx.send(Err(err)).is_err() {
                        break;
                    }
                    crate::desktop::design::request_data_repaint(&ctx);
                    match cmd_rx.recv() {
                        Ok(WorkerCommand::Nudge) => {}
                        Ok(WorkerCommand::Shutdown) | Err(_) => break,
                    }
                }
            }
        }

        if db_dirty && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
            if let Some(db) = conn.as_ref() {
                let _ = db.execute_batch("PRAGMA shrink_memory;");
            }
            db_dirty = false;
            last_shrink = Instant::now();
        }
    }
}
