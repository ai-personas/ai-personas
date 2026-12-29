//! Read-only operator projection. Peer delivery visibility in the runtime is
//! unchanged: this local workspace inspector reads the owner's saved records.
mod assets;
mod hydration;
mod provider_failures;
mod read_result;
mod serde_meta;
mod status;
mod tool_outcome;

use crate::desktop::sqlite_ro::ReadTxGuard;
pub(crate) use crate::desktop::sqlite_ro::SharedVec;
pub(super) use tool_outcome::{preview_bytes, preview_output};

use ai_personas::{
    neural::{self, store},
    persona_model::{Evaluation, ModelPackage},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HydrationState {
    pub status_complete: bool,
    pub assets_complete: bool,
    pub characters_complete: bool,
    pub decisions_complete: bool,
    pub events_complete: bool,
    pub loaded_events: usize,
    pub total_events: usize,
    pub oldest_loaded_seq: i64,
}

impl Default for HydrationState {
    fn default() -> Self {
        Self::complete()
    }
}

impl HydrationState {
    pub(crate) fn complete() -> Self {
        Self {
            status_complete: true,
            assets_complete: true,
            characters_complete: true,
            decisions_complete: true,
            events_complete: true,
            loaded_events: 0,
            total_events: 0,
            oldest_loaded_seq: 0,
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.status_complete
            && self.assets_complete
            && self.characters_complete
            && self.decisions_complete
            && self.events_complete
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct EventSeeds {
    pub work_agg: BTreeMap<String, (usize, i64, i64)>,
    pub actor_agg: BTreeMap<String, (usize, i64, i64)>,
    pub delivery_events: Vec<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BackfillPriority {
    Assets,
    FullStatus,
    Decisions,
    Events,
}

#[derive(Clone)]
pub(super) struct Character {
    pub model: ModelPackage,
    pub previous: Option<ModelPackage>,
    pub numerical: String,
    pub baseline: Evaluation,
    pub epoch1: Option<ModelPackage>,
    pub epoch1_baseline: Option<Evaluation>,
}
#[derive(Clone, Debug, Default)]
pub struct DelegatedTaskSummary {
    pub task_id: String,
    pub work: String,
    pub actor: String,
    pub surface: String,
    pub execution_surface: Option<String>,
    pub execution_transport: Option<String>,
    pub failover_reason: Option<String>,
    pub status: String,
    pub requested_model: Option<String>,
    pub effective_model: Option<String>,
    pub effective_model_name: Option<String>,
    pub brief_title: Option<String>,
    pub lease_expires_at: i64,
    pub created: i64,
    pub updated: i64,
}

impl DelegatedTaskSummary {
    pub fn is_active(&self) -> bool {
        if !matches!(
            self.status.as_str(),
            "queued" | "running" | "waiting_consultation"
        ) {
            return false;
        }
        if self.lease_expires_at > 0 && ai_personas::neural::now() > self.lease_expires_at {
            return false;
        }
        true
    }

    pub fn effective_execution_surface(&self) -> &str {
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.surface.as_str())
    }

    #[allow(dead_code)]
    pub fn did_failover(&self) -> bool {
        if self
            .execution_transport
            .as_deref()
            .map(str::trim)
            .is_some_and(|t| t.eq_ignore_ascii_case("cli_acp_failover"))
        {
            return true;
        }
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|exec| !exec.eq_ignore_ascii_case(self.surface.trim()))
    }

    pub fn display_model(&self) -> Option<&str> {
        self.effective_model_name
            .as_deref()
            .or(self.effective_model.as_deref())
            .or(self.requested_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub status: Value,
    pub events: Vec<Value>,
    pub older_events: Vec<Value>,
    pub event_seeds: Option<EventSeeds>,
    pub hydration: HydrationState,
    pub is_backfill_only: bool,
    pub cursor: i64,
    pub assets: SharedVec<Value>,
    pub assets_version: u64,
    pub characters: BTreeMap<String, Arc<Character>>,
    pub evaluations: BTreeMap<String, Evaluation>,
    pub appraisal_provenance: BTreeMap<(String, String), Value>,
    pub candidates: Vec<Value>,
    pub assessments: Vec<Arc<Value>>,
    pub character_decisions: Vec<Value>,
    pub active: Vec<Value>,
    pub uncertain_calls: Vec<Value>,
    pub inference_recovery: BTreeMap<String, Value>,
    pub active_effects: Vec<Value>,
    pub delegated_tasks: Vec<DelegatedTaskSummary>,
    pub directory: PathBuf,
}
pub(super) struct Preview {
    pub directory: Arc<tempfile::TempDir>,
    pub path: PathBuf,
    pub digest: String,
    pub metadata: Value,
}

struct CachedAssetMeta {
    blob: String,
    size: i64,
    media: String,
    created: i64,
    path: Value,
}

#[derive(Clone)]
struct CachedCharacterEntry {
    character: Arc<Character>,
    full: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct AssetsSignature {
    complete: bool,
    heads: Vec<(String, i64, String)>,
    historical_refs: BTreeSet<String>,
    blob_meta: Vec<(Option<i64>, Option<String>)>,
    feedback_sig: (i64, i64),
}

impl AssetsSignature {
    fn has_missing_blob(&self) -> bool {
        self.blob_meta
            .iter()
            .any(|(size, media)| size.is_none() || media.is_none())
    }
}

const MAX_ACTIVE_SNAP_META: usize = 64;
const MAX_CACHE_ENTRIES: usize = 2048;

fn insert_capped<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V) {
    if !map.contains_key(&key) {
        while map.len() >= MAX_CACHE_ENTRIES {
            if map.pop_first().is_none() {
                break;
            }
        }
    }
    map.insert(key, value);
}

#[derive(Clone)]
struct CachedActiveSnapMeta {
    base_stage: String,
    persona_revision: Option<i64>,
    prepared_selection: Option<Option<Value>>,
}

#[derive(Clone, PartialEq, Eq)]
struct DissolvedProvenanceKey {
    work_revision: i64,
    work_digest: String,
    part_revision: i64,
    part_digest: String,
    persona_model: Option<String>,
    last_evaluation: String,
}

#[derive(Clone)]
struct CachedDissolvedProvenance {
    key: DissolvedProvenanceKey,
    provenance: Option<Value>,
    reconsider_at: Option<i64>,
}

type HeadRecordKey = (String, String, i64, String);
type IdRevDigest = (String, i64, String);
type DeliveryMandatesKey = (Vec<IdRevDigest>, Vec<(String, i64)>);
type DeliveryPackageReviewsKey = (Vec<IdRevDigest>, Vec<IdRevDigest>);
type HumanRequestsKey = (Vec<IdRevDigest>, i64, i64, i64);

#[derive(Default)]
struct CachedStatusParts {
    head_records: HashMap<HeadRecordKey, store::Record>,
    delivery_mandates_key: Option<DeliveryMandatesKey>,
    delivery_mandates: Value,
    delivery_reviews_key: Option<(i64, i64)>,
    delivery_reviews: Value,
    delivery_package_reviews_key: Option<DeliveryPackageReviewsKey>,
    delivery_package_reviews: Value,
    human_requests_key: Option<HumanRequestsKey>,
    human_requests: Value,
    unavailable_human_requests: Option<Value>,
}

#[derive(Default)]
struct SnapshotCache {
    characters: BTreeMap<(String, String), CachedCharacterEntry>,
    evaluations: BTreeMap<String, Evaluation>,
    dissolved_provenance: BTreeMap<(String, String), CachedDissolvedProvenance>,
    assets: BTreeMap<(String, i64), CachedAssetMeta>,
    asset_heads: BTreeMap<(String, i64, String), Value>,
    asset_heads_complete: bool,
    historical_assets: BTreeMap<String, store::Record>,
    cached_assets: SharedVec<Value>,
    assets_version: u64,
    assets_signature: Option<AssetsSignature>,
    candidates: BTreeMap<(String, i64, String), Value>,
    assessments: BTreeMap<(String, i64, String), Arc<Value>>,
    active_snap_meta: HashMap<(String, String), CachedActiveSnapMeta>,
    status_parts: CachedStatusParts,
}

fn row_bytes<'a>(r: &'a rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<&'a [u8]>> {
    match r.get_ref(idx)? {
        rusqlite::types::ValueRef::Null => Ok(None),
        rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => Ok(Some(b)),
        other => Err(rusqlite::Error::InvalidColumnType(
            idx,
            idx.to_string(),
            other.data_type(),
        )),
    }
}

/// Desktop read-only fast JSON decoder skipping redundant pure-Rust SHA-256
/// re-hashing during bulk Phase-2 historical backfill.
fn decode_fast_json(bytes: &[u8]) -> neural::Result<Value> {
    Ok(serde_json::from_slice(bytes)?)
}

fn read_fast_json(db: &Connection, digest: &str) -> neural::Result<Value> {
    let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
    let parsed: Option<neural::Result<Value>> = stmt
        .query_row([digest], |r| Ok(row_bytes(r, 0)?.map(decode_fast_json)))
        .optional()?
        .flatten();
    parsed.ok_or_else(|| neural::failure(format!("Missing retained object: object:{digest}")))?
}

fn decode_verified_json(digest: &str, bytes: Option<Vec<u8>>) -> neural::Result<Value> {
    let bytes = bytes
        .ok_or_else(|| neural::failure(format!("Missing retained object: object:{digest}")))?;
    if ai_personas::store::sha256_bytes(&bytes) != digest {
        return Err(neural::failure("retained object digest mismatch"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn read_verified_json(db: &Connection, digest: &str) -> neural::Result<Value> {
    let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
    let bytes: Option<Vec<u8>> = stmt
        .query_row([digest], |r| r.get::<_, Vec<u8>>(0))
        .optional()?;
    decode_verified_json(digest, bytes)
}

fn read_exact_record(db: &Connection, handle: &str) -> neural::Result<store::Record> {
    let (kind, rest) = handle
        .split_once(':')
        .ok_or_else(|| neural::failure("reference requires kind:id@revision"))?;
    let (id, revision) = rest
        .rsplit_once('@')
        .ok_or_else(|| neural::failure("reference requires an exact revision"))?;
    let revision: i64 = revision.parse()?;
    let mut stmt = db.prepare_cached(
        "SELECT v.digest,o.bytes
         FROM versions v LEFT JOIN objects o ON o.digest=v.digest
         WHERE v.kind=?1 AND v.id=?2 AND v.revision=?3",
    )?;
    let (digest, bytes) = stmt
        .query_row(rusqlite::params![kind, id, revision], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
        })
        .optional()?
        .ok_or_else(|| {
            neural::failure(format!(
                "No retained version matches exact reference {handle}; copy its observed handle or search its path/cues"
            ))
        })?;
    let body = decode_verified_json(&digest, bytes)?;
    Ok(store::Record {
        reference: store::Reference {
            kind: kind.into(),
            id: id.into(),
            revision,
            digest,
        },
        body,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BackfillPhase {
    #[default]
    InitialFast,
    HeavyMetadata,
    EventsAndDecisions,
    Complete,
}

/// data_version changes when another connection commits. Keep this observer
/// outside the read transaction so quiet workspaces can stay open cheaply.
#[derive(Default)]
pub(super) struct Monitor {
    root: PathBuf,
    connection: Option<Connection>,
    version: Option<i64>,
    appraisal_deadline: Option<i64>,
    cache: SnapshotCache,
    phase: BackfillPhase,
    priority: Option<BackfillPriority>,
    hydration: HydrationState,
    total_events: usize,
    loaded_events: usize,
    backfill_before_seq: i64,
    decisions_before_rowid: Option<i64>,
    decision_live_after_updated: i64,
    decision_live_after_rowid: i64,
    live_preemptions: u8,
    last_cursor: i64,
    last_active: Vec<Value>,
    last_uncertain_calls: Vec<Value>,
    last_active_effects: Vec<Value>,
    last_delegated_tasks: Vec<DelegatedTaskSummary>,
    working_directory: PathBuf,
    last_toolchain_scan: Option<std::time::Instant>,
    last_toolchain: Option<ai_personas::neural::context::WorkspaceToolchain>,
    toolchain_dirty: bool,
    toolchain_result:
        Arc<Mutex<Option<(PathBuf, ai_personas::neural::context::WorkspaceToolchain)>>>,
    toolchain_in_flight: Arc<AtomicBool>,
    workcell_stream_cache: HashMap<
        String,
        (
            Option<std::time::SystemTime>,
            u64,
            Option<neural::live::Progress>,
        ),
    >,
    workcell_byte_progress: HashMap<String, (u64, std::time::Instant)>,
    idle_since: Option<std::time::Instant>,
    memory_shrunk_while_idle: bool,
}

pub(super) struct Refresh {
    pub runner: neural::live::RunnerObservation,
    pub snapshot: Option<Snapshot>,
    pub streams: BTreeMap<String, neural::live::Progress>,
    pub toolchain: Option<ai_personas::neural::context::WorkspaceToolchain>,
    /// Stage projection, filled in by the monitor thread after a change.
    pub stage: Option<Arc<super::stage::StageModel>>,
    /// Home index projection, filled in by the monitor thread after a change.
    pub home_index: Option<Arc<super::home_index::Index>>,
}

impl Monitor {
    pub fn has_pending_backfill(&self) -> bool {
        self.phase != BackfillPhase::Complete
    }

    pub fn prioritize(&mut self, prio: BackfillPriority) {
        let pending = match prio {
            BackfillPriority::Assets => {
                self.phase == BackfillPhase::InitialFast || !self.hydration.assets_complete
            }
            BackfillPriority::FullStatus => {
                self.phase == BackfillPhase::InitialFast || !self.hydration.status_complete
            }
            BackfillPriority::Decisions => {
                self.phase == BackfillPhase::InitialFast || !self.hydration.decisions_complete
            }
            BackfillPriority::Events => {
                self.phase == BackfillPhase::InitialFast || !self.hydration.events_complete
            }
        };
        if pending {
            self.priority = Some(prio);
        }
    }
}

pub(crate) fn open(root: &Path) -> neural::Result<Connection> {
    let db = Connection::open_with_flags(
        root.join("neural.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let _ = db.execute_batch(
        "PRAGMA trusted_schema = OFF;
         PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -2048;
         PRAGMA mmap_size = 0;",
    );
    db.execute_batch("BEGIN DEFERRED")?;
    let format: String = db.query_row(
        "SELECT value FROM metadata WHERE key='format'",
        [],
        |row| row.get(0),
    )?;
    if format != "neural-runtime-v3" {
        return Err(neural::failure("Unsupported workspace format"));
    }
    Ok(db)
}

/// Read the actual decision and explicitly linked responses only when the
/// operator opens an encounter. These later records never enter a probe.
pub(super) fn comparison_encounter(root: &Path, decision: &str, matched: Option<&str>) -> neural::Result<Value> {
    let db = open(root)?;
    let actual = neural::context::read(&db, decision, None, None)?;
    let record = &actual["record"];
    let read_events = |list: &Value| -> neural::Result<Vec<Value>> {
        list.as_array().into_iter().flatten().map(|item| {
            let reference = item["experience"].as_str().ok_or_else(||neural::failure("Missing exchange reference"))?;
            let event = neural::context::read(&db, reference, None, None)?;
            Ok(event["record"].clone())
        }).collect()
    };
    let shared = matched.map(|reference| {
        let digest = reference.strip_prefix("object:").ok_or_else(||neural::failure("Missing matched input digest"))?;
        store::object::<Value>(&db, digest)
    }).transpose()?.unwrap_or_default();
    let replay_projection = shared["replay_projection"].as_u64();
    Ok(json!({"actor":record["actor"],"work":record["body"]["work"],"situation":shared["data"]["situation"],
        "images":shared["image_blobs"],"replay_projection":replay_projection,
        "decision":decision,"receipt":record["provider_receipt"],"outgoing":read_events(&record["outgoing"])?,
        "feedback":read_events(&actual["linked_responses_now"])?}))
}
