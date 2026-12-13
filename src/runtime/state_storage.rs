//! Lossless storage of file bytes and repeated typed host exposure manifests.
//! The in-memory State and file-revision identity inputs remain expanded.
use super::*;
use std::collections::{HashMap, HashSet};

mod atoms;
mod borrowed;
mod manifests;
mod packing;

pub(super) fn capture_exposure_reference(exposure: &Exposure) -> serde_json::Result<Option<String>> {
    packing::capture::reference(exposure)
}

// This adapter applies only to a runtime ManagedRevision. Storage encoding must
// preserve every declared FileRevision field and its computed identity.
#[derive(Serialize, Deserialize)]
#[serde(remote = "f::FileRevision", deny_unknown_fields)]
pub(super) struct StoredFileRevision {
    source: String,
    revision: String,
    path: String,
    scope: f::Scope,
    #[serde(with = "retained_bytes")]
    bytes: Vec<u8>,
    author: String,
    policy: f::Policy,
    qualifications: Vec<f::Reference>,
    retired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_context: Option<String>,
}

pub(super) mod shared_file_revision {
    use super::StoredFileRevision;
    use crate::files::FileRevision;
    use serde::{Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(
        record: &Arc<FileRevision>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        StoredFileRevision::serialize(record, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<FileRevision>, D::Error> {
        StoredFileRevision::deserialize(deserializer).map(Arc::new)
    }
}

mod retained_bytes {
    use base64::{display::Base64Display, engine::general_purpose::STANDARD, Engine};
    use serde::{de, Deserialize, Deserializer, Serializer};
    use std::fmt;

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        // Avoid one JSON Value per byte while constructing and cloning State.
        serializer.collect_str(&Base64Display::new(bytes, &STANDARD))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl<'de> de::Visitor<'de> for Bytes {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("standard padded base64 or retained byte array")
            }

            fn visit_str<E: de::Error>(self, encoded: &str) -> Result<Self::Value, E> {
                STANDARD.decode(encoded).map_err(E::custom)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                sequence: A,
            ) -> Result<Self::Value, A::Error> {
                // Earlier immutable snapshots remain readable as recorded;
                // opening one does not rewrite it or change its exact reference.
                Vec::<u8>::deserialize(de::value::SeqAccessDeserializer::new(sequence))
            }
        }
        deserializer.deserialize_any(Bytes)
    }
}

const POOL: &str = "retained_exposures";
const REFERENCE: &str = "retained_exposure";
const DOMAIN: &str = "runtime-retained-exposure-v1";
const POOL_VERSION: u32 = 3;

#[derive(Deserialize)]
#[serde(remote = "State", deny_unknown_fields)]
struct ExpandedState {
    format: u32,
    config: Config,
    personas: BTreeMap<String, Persona>,
    #[serde(deserialize_with = "defer_records")]
    sources: RetainedRecords<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_guides: Option<work_guides::Catalog>,
    #[serde(default)]
    accepted_bindings: Vec<f::AcceptedBinding>,
    #[serde(default)]
    semantic_warnings: BTreeMap<String, warnings::SemanticWarning>,
    board: w::WorkBoard,
    work_meta: BTreeMap<String, WorkMeta>,
    #[serde(deserialize_with = "defer_records")]
    observations: RetainedRecords<Observation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    image_captures: BTreeMap<String, std::sync::Arc<image_input::Capture>>,
    #[serde(deserialize_with = "defer_records")]
    messages: RetainedRecords<Message>,
    local_deliveries: BTreeMap<String, Value>,
    interpretations: BTreeMap<String, Value>,
    #[serde(default)]
    local_evidence: LocalEvidenceBridge,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    intake_episodes: BTreeMap<String, need_proposals::IntakeEpisode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    intake_episode_selections: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    computation_grants: BTreeMap<String, tools::Grant>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    computation_jobs: BTreeMap<String, tools::JobMarker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    http_fetch_grants: BTreeMap<String, http_tools::Grant>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    http_fetch_jobs: BTreeMap<String, http_tools::JobMarker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    host_command_jobs: BTreeMap<String, tools::JobMarker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    optional_activities: BTreeMap<String, optional_activity::Opportunity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    persona_creations: BTreeMap<String, launch::persona_birth::Pending>,
    operator_events: Vec<Value>,
}

fn invalid_storage(message: &str) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(message)
}

fn defer_records<'de, D: serde::Deserializer<'de>, T>(deserializer: D)
    -> std::result::Result<RetainedRecords<T>, D::Error>
{
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(RetainedRecords::default())
}

#[derive(Default)]
pub(super) struct RecordCache {
    sources: RetainedRecords<Source>,
    observations: RetainedRecords<Observation>,
    messages: RetainedRecords<Message>,
    chunks: Vec<std::sync::Arc<retained_records::Chunk>>,
}

fn identity(value: &Value) -> serde_json::Result<String> {
    Ok(s::sha256_bytes(&serde_json::to_vec(&(DOMAIN, value))?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolHeader {
    version: u32,
    entries: serde::de::IgnoredAny,
}

fn exposure_references(value: &Value) -> serde_json::Result<Option<HashMap<usize, borrowed::Replacement<'_>>>> {
    let Some(pool) = value.get(POOL) else {
        return Ok(None);
    };
    let version = pool
        .get("version")
        .or_else(|| pool.as_array().and_then(|fields| fields.first()))
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_storage("retained exposure version unavailable"))?;
    let mut references = HashMap::new();
    let entries = if version == u64::from(POOL_VERSION) {
        atoms::references(pool, &mut references)?
    } else {
        // Immutable earlier snapshots retain their original complete manifests.
        let header = PoolHeader::deserialize(pool)?;
        let _ = header.entries;
        // Header deserialization already checks both named and positional struct
        // forms. Borrow the entries from the form it actually accepted.
        let entries = match pool {
            Value::Array(fields) => fields.get(1),
            _ => pool.get("entries"),
        }
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_storage("retained exposure entries unavailable"))?;
        if !matches!(header.version, 1 | 2) || entries.is_empty() {
            return Err(invalid_storage("unsupported retained exposure pool"));
        }
        for (key, exposure) in entries {
            // Keep complete digest and typed-shape checks before resolving any use.
            if &identity(exposure)? != key {
                return Err(invalid_storage("retained exposure digest mismatch"));
            }
            Exposure::deserialize(exposure)?;
        }
        entries
    };
    if entries.is_empty() {
        return Err(invalid_storage("empty retained exposure pool"));
    }
    references.reserve(entries.len());
    let mut used: HashSet<&str> = HashSet::with_capacity(entries.len());
    manifests::visit(
        value,
        u32::try_from(version)
            .map_err(|_| invalid_storage("unsupported retained exposure version"))?,
        |exposure| {
            if let Some(reference) = exposure.get(REFERENCE) {
                let key = reference
                    .as_str()
                    .filter(|_| exposure.as_object().is_some_and(|o| o.len() == 1))
                    .ok_or_else(|| invalid_storage("invalid retained exposure reference"))?;
                let (retained_key, retained) = entries
                    .get_key_value(key)
                    .ok_or_else(|| invalid_storage("retained exposure absent"))?;
                used.insert(retained_key.as_str());
                references.insert(borrowed::location(exposure), borrowed::Replacement::Manifest(retained));
            }
            Ok(())
        },
    )?;
    if used.len() != entries.len() {
        return Err(invalid_storage("unreferenced retained exposure"));
    }
    Ok(Some(references))
}

/// Build the complete stored body once. Value consumers can take this packed
/// tree directly instead of traversing it again through a Value serializer.
pub(super) fn to_value(state: &State) -> serde_json::Result<Value> {
    packing::to_value(state)
}

impl Serialize for State {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        to_value(self)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

/// Decode the borrowed stored body without cloning it or expanding a second
/// JSON tree. Only the explicit typed Exposure locations can resolve pool entries.
pub(super) fn decode(value: &Value) -> serde_json::Result<State> {
    decode_cached(value, &mut RecordCache::default())
}

pub(super) fn decode_cached(value: &Value, cache: &mut RecordCache) -> serde_json::Result<State> {
    let references = phase_timing::measure("state.validate_exposure_pool", || {
        exposure_references(value)
    })?;
    phase_timing::measure("state.deserialize_borrowed", || {
        let decoder = borrowed::Decoder::new(value, references.unwrap_or_default());
        let mut pool = retained_records::Decoder::new(value.get(retained_records::POOL), &cache.chunks)?;
        let mut state = decoder.state()?;
        state.sources = RetainedRecords::load(&value["sources"], "source", &cache.sources, &mut pool,
            |record| decoder.record(record))?;
        state.observations = RetainedRecords::load(&value["observations"], "observation", &cache.observations, &mut pool,
            |record| decoder.record(record))?;
        state.messages = RetainedRecords::load(&value["messages"], "message", &cache.messages, &mut pool,
            |record| decoder.record(record))?;
        let chunks = pool.finish()?;
        // Publish the cache only after all records decode. Removed entries do
        // not survive as an alternative current-state lookup.
        *cache = RecordCache { sources: state.sources.clone(),
            observations: state.observations.clone(), messages: state.messages.clone(), chunks };
        Ok(state)
    })
}

impl<'de> Deserialize<'de> for State {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        decode(&value).map_err(serde::de::Error::custom)
    }
}
