use super::{
    decode_fast_json, decode_verified_json, insert_capped, provider_failures, read_exact_record,
    read_verified_json, row_bytes,
    serde_meta::{CharacterUseMeta, ModelField, SnapPayloadMeta},
    tool_outcome::{outside_lookup_outcome_fast, print_outcome, print_outcome_fast, tool_outcome},
    AssetsSignature, CachedActiveSnapMeta, CachedAssetMeta, CachedCharacterEntry,
    CachedDissolvedProvenance, Character, DissolvedProvenanceKey, EventSeeds, SharedVec,
    SnapshotCache, MAX_ACTIVE_SNAP_META,
};
use ai_personas::{
    neural::{self, store},
    persona_model::{Appraisal, Evaluation, FeatureContract, ModelPackage},
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
};

/// Process-global monotonic asset-version counter so reopening a workspace
/// in-process never resets `assets_version` to `1` and collides with static
/// `egui::Context::data` caches keyed by `(root, assets_version)`.
static NEXT_ASSETS_VERSION: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_assets_version() -> u64 {
    NEXT_ASSETS_VERSION.fetch_add(1, Ordering::Relaxed)
}

type ExactAssetRow = (store::Record, i64, Option<i64>, Option<String>, bool);
type CharactersAndRecovery = (BTreeMap<String, Arc<Character>>, BTreeMap<String, Value>, bool);
type EvaluationsAndProvenance = (BTreeMap<String, Evaluation>, BTreeMap<(String, String), Value>);
const MAX_ALL_UNKNOWN_DECISIONS: i64 = 320;

fn clip_arguments(input: &Value) -> Option<Vec<String>> {
    let list = input
        .get("arguments")
        .or_else(|| input.get("args"))
        .and_then(Value::as_array)?;
    let clipped: Vec<String> = list
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|arg| clip_target(arg, 48))
        .take(6)
        .collect();
    (!clipped.is_empty()).then_some(clipped)
}

fn clip_target(raw: &str, max_chars: usize) -> Option<String> {
    let mut cleaned = String::new();
    let mut prev_ws = false;
    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                cleaned.push(' ');
                prev_ws = true;
            }
        } else {
            cleaned.push(ch);
            prev_ws = false;
        }
    }
    if cleaned.is_empty() {
        return None;
    }
    let mut chars = cleaned.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut out: String = truncated
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        out.push('…');
        Some(out)
    } else {
        Some(truncated)
    }
}

fn first_non_empty_str<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| {
        input
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn extract_workspace_open_target(input: &Value) -> Option<String> {
    if let Some(path) = first_non_empty_str(input, &["path", "source"]) {
        return clip_target(path, 96);
    }
    let paths = input.get("paths").and_then(Value::as_array)?;
    let mut first: Option<&str> = None;
    let mut count = 0usize;
    for entry in paths {
        let p = entry
            .as_str()
            .or_else(|| entry.get("path").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = p {
            if first.is_none() {
                first = Some(p);
            }
            count += 1;
        }
    }
    let first = first?;
    if count > 1 {
        clip_target(&format!("{first} (+{})", count - 1), 96)
    } else {
        clip_target(first, 96)
    }
}

fn extract_command_target(input: &Value) -> Option<String> {
    let base = first_non_empty_str(input, &["program", "command", "installation"])?;
    let args = input
        .get("arguments")
        .or_else(|| input.get("args"))
        .and_then(Value::as_array);
    let first_arg = args.and_then(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|a| !a.is_empty())
    });
    match first_arg {
        Some(arg) => {
            let short = clip_target(arg, 44)?;
            clip_target(&format!("{base} {short}"), 96)
        }
        None => clip_target(base, 96),
    }
}

fn extract_effect_target(tool: &str, input: &Value) -> Option<String> {
    match tool {
        "workspace.write"
        | "workspace.edit"
        | "workspace.read"
        | "asset.save"
        | "asset.register"
        | "asset.import"
        | "asset.organize"
        | "image.read" => first_non_empty_str(input, &["path", "source", "host_path", "reference"])
            .and_then(|s| clip_target(s, 96)),
        "workspace.open" => extract_workspace_open_target(input),
        "workspace.list" => {
            first_non_empty_str(input, &["directory", "path"]).and_then(|s| clip_target(s, 96))
        }
        "workspace.find" | "workspace.search" | "asset.find" | "asset.search" => {
            first_non_empty_str(input, &["query", "pattern", "path_prefix", "reference"])
                .and_then(|s| clip_target(s, 96))
        }
        "command.local" | "command.run" | "host.start" => extract_command_target(input),
        "web.fetch" | "web.search" | "web.browse" => {
            first_non_empty_str(input, &["url", "query"]).and_then(|s| clip_target(s, 96))
        }
        "asset.feedback" | "asset.feedback_history" => {
            first_non_empty_str(input, &["reference", "reply_to", "asset"])
                .and_then(|s| clip_target(s, 96))
        }
        "message.send" | "peer.message" => {
            first_non_empty_str(input, &["to"]).and_then(|s| clip_target(s, 96))
        }
        "peer.invite" => {
            first_non_empty_str(input, &["persona"]).and_then(|s| clip_target(s, 96))
        }
        "geometry.render"
        | "geometry.inspect_stl"
        | "geometry.profile_stl"
        | "image.render_svg" => {
            first_non_empty_str(input, &["reference", "path"]).and_then(|s| clip_target(s, 96))
        }
        t if t.starts_with("document.") => {
            first_non_empty_str(input, &["reference", "path"]).and_then(|s| clip_target(s, 96))
        }
        "compute.run" | "compute.inspect" => {
            first_non_empty_str(input, &["program", "reference"]).and_then(|s| clip_target(s, 96))
        }
        _ => first_non_empty_str(
            input,
            &[
                "path",
                "source",
                "reference",
                "url",
                "query",
                "pattern",
                "to",
                "program",
                "command",
                "directory",
                "title",
                "persona",
            ],
        )
        .and_then(|s| clip_target(s, 96)),
    }
}

fn format_utc_timestamp(unix_secs: i64) -> Option<String> {
    // Match SQLite `strftime('%Y-%m-%d %H:%M:%S UTC', ?1, 'unixepoch')` for years 0000..=9999.
    if !(-62_167_219_200..=253_402_300_799).contains(&unix_secs) {
        return None;
    }
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    Some(format!(
        "{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02} UTC"
    ))
}

fn standard_contract() -> &'static FeatureContract {
    static CONTRACT: OnceLock<FeatureContract> = OnceLock::new();
    CONTRACT.get_or_init(FeatureContract::standard)
}

/// Walk the `predecessor` digest chain on a cache miss to locate the genesis
/// Epoch 1 package and evaluate its unknown-input baseline once. Returns
/// `(None, None)` when the persona is still on Epoch 1 or no verified genesis
/// can be reached within the hop guard.
fn resolve_epoch1(
    db: &Connection,
    contract: &FeatureContract,
    cache: &SnapshotCache,
    actor: &str,
    model_digest: &str,
    prev_digest: Option<&str>,
    predecessor_model: Option<&ModelPackage>,
) -> (Option<ModelPackage>, Option<Evaluation>) {
    let Some(prev_digest) = prev_digest else {
        return (None, None);
    };
    if prev_digest == model_digest {
        return (None, None);
    }
    if let Some(prev_entry) = cache
        .characters
        .get(&(actor.to_owned(), prev_digest.to_owned()))
    {
        let prev_cached = &prev_entry.character;
        if prev_cached.model.predecessor.is_none() {
            return (
                Some(prev_cached.model.clone()),
                Some(prev_cached.baseline.clone()),
            );
        }
        if prev_entry.full {
            if let (Some(e1), Some(e1_base)) = (&prev_cached.epoch1, &prev_cached.epoch1_baseline) {
                return (Some(e1.clone()), Some(e1_base.clone()));
            }
        }
    }
    let start_model = match predecessor_model {
        Some(m) => m.clone(),
        None => {
            let Ok(package) = store::object::<ModelPackage>(db, prev_digest) else {
                return (None, None);
            };
            if package.validate(contract).is_err()
                || package.persona != actor
                || package.digest().ok().as_deref() != Some(prev_digest)
            {
                return (None, None);
            }
            package
        }
    };
    const MAX_PREDECESSOR_HOPS: usize = 64;
    let mut visited = BTreeSet::new();
    visited.insert(model_digest.to_owned());
    visited.insert(prev_digest.to_owned());
    let mut current = start_model;
    // `model -> predecessor` is hop 1; step at most MAX_PREDECESSOR_HOPS - 1 more times.
    for _ in 1..MAX_PREDECESSOR_HOPS {
        let Some(next_digest) = current.predecessor.as_deref() else {
            return match current.evaluate(contract, &Appraisal::default()) {
                Ok(baseline) => (Some(current), Some(baseline)),
                Err(_) => (None, None),
            };
        };
        if !visited.insert(next_digest.to_owned()) {
            return (None, None);
        }
        if let Some(entry) = cache
            .characters
            .get(&(actor.to_owned(), next_digest.to_owned()))
        {
            let cached = &entry.character;
            if cached.model.predecessor.is_none() {
                return (Some(cached.model.clone()), Some(cached.baseline.clone()));
            }
            if entry.full {
                if let (Some(e1), Some(e1_base)) = (&cached.epoch1, &cached.epoch1_baseline) {
                    return (Some(e1.clone()), Some(e1_base.clone()));
                }
            }
            current = cached.model.clone();
            continue;
        }
        let Ok(package) = store::object::<ModelPackage>(db, next_digest) else {
            return (None, None);
        };
        if package.validate(contract).is_err()
            || package.persona != actor
            || package.digest().ok().as_deref() != Some(next_digest)
        {
            return (None, None);
        }
        current = package;
    }
    if current.predecessor.is_none() {
        return match current.evaluate(contract, &Appraisal::default()) {
            Ok(baseline) => (Some(current), Some(baseline)),
            Err(_) => (None, None),
        };
    }
    (None, None)
}

/// Resolve the active model wrapper digest of `epoch - 1` for `actor` from:
/// 1. The active `epoch` adoption record's `prior_wrapper_digest`,
/// 2. The preceding `epoch - 1` adoption record's `wrapper_digest`,
/// 3. The `model_changed` event for `epoch - 1` (`body.model`),
/// 4. Falling back to `model.predecessor` only if adoption & switch history is missing.
///
/// Crucially, after a rollback (e.g. `E3 -> E4` restoring `E2` whose package predecessor is `E1`,
/// or `E2 -> E3` restoring `E1` whose package predecessor is `None`), this resolves the actual
/// preceding active epoch (`E3` or `E2`) rather than the package lineage predecessor!
fn resolve_previous_epoch_digest(
    db: &Connection,
    actor: &str,
    epoch: u64,
    model: &ModelPackage,
) -> Option<String> {
    let normalize = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        let bare = trimmed.strip_prefix("object:").unwrap_or(trimmed).trim();
        (!bare.is_empty()).then(|| bare.to_owned())
    };
    if epoch <= 1 {
        return model.predecessor.clone();
    }
    if let Ok(Some(rec)) = neural::adoption::head_for_epoch(db, actor, epoch) {
        if let Some(prev) = rec.body["prior_wrapper_digest"]
            .as_str()
            .and_then(normalize)
        {
            return Some(prev);
        }
    }
    if let Ok(Some(prev_rec)) = neural::adoption::head_for_epoch(db, actor, epoch - 1) {
        if let Some(prev) = prev_rec.body["wrapper_digest"]
            .as_str()
            .and_then(normalize)
        {
            return Some(prev);
        }
    }
    if let Ok(prev_epoch_i64) = i64::try_from(epoch - 1) {
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT json_extract(CAST(o.bytes AS TEXT), '$.model')
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.kind = 'model_changed' AND e.actor = ?1 AND e.target = ?1
               AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                        THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END = ?2
             ORDER BY e.seq DESC LIMIT 1",
        ) {
            if let Ok(Some(Some(prev))) = stmt
                .query_row(rusqlite::params![actor, prev_epoch_i64], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .optional()
            {
                if let Some(clean) = normalize(&prev) {
                    return Some(clean);
                }
            }
        }
    }
    model.predecessor.clone()
}

fn extract_maintenance_fields(mut unified: Value) -> (Value, Value) {
    if unified["kind"] == "detailed" {
        (unified["character"].take(), unified["archive"].take())
    } else {
        (unified, Value::Null)
    }
}

#[derive(Default, serde::Deserialize)]
struct CharacterStatePolesMeta {
    #[serde(default)]
    dominant_poles: Vec<Value>,
    #[serde(default)]
    restrained_poles: Vec<Value>,
    #[serde(default)]
    inclinations: Option<BTreeMap<String, Value>>,
}

#[derive(Default, serde::Deserialize)]
struct CharacterUseOutputsMeta {
    #[serde(default)]
    outputs: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    outputs_supplied: Option<bool>,
}

#[derive(Default, serde::Deserialize)]
struct CharacterUseDrivesMeta {
    #[serde(default)]
    character_state: Option<CharacterStatePolesMeta>,
    #[serde(default)]
    contextual: Option<CharacterUseOutputsMeta>,
    #[serde(default)]
    baseline: Option<CharacterUseOutputsMeta>,
}

fn rank_outputs_to_drives(outputs: &BTreeMap<String, Value>) -> (Vec<String>, Vec<String>) {
    let mut pos: Vec<(f64, String)> = Vec::new();
    let mut neg: Vec<(f64, String)> = Vec::new();
    for (axis, raw) in outputs {
        let val = raw
            .as_f64()
            .or_else(|| raw.get("value").and_then(Value::as_f64));
        if let Some(v) = val.filter(|v| v.is_finite()) {
            if v > 0.0_f64 {
                pos.push((v, axis.clone()));
            } else if v <= -0.20_f64 {
                neg.push((v, axis.clone()));
            }
        }
    }
    pos.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    neg.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    (
        pos.into_iter().take(3).map(|(_, a)| a).collect(),
        neg.into_iter().take(2).map(|(_, a)| a).collect(),
    )
}

fn pole_axis_names(items: &[Value], limit: usize) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| {
            item.get("axis")
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .take(limit)
        .collect()
}

fn extract_character_use_drives(bytes: &[u8]) -> (Vec<String>, Vec<String>) {
    let Ok(meta) = serde_json::from_slice::<CharacterUseDrivesMeta>(bytes) else {
        return (Vec::new(), Vec::new());
    };
    if let Some(state) = meta.character_state {
        let mut leading = pole_axis_names(&state.dominant_poles, 3);
        let mut restrained = pole_axis_names(&state.restrained_poles, 2);
        if leading.is_empty() && restrained.is_empty() {
            if let Some(incl) = state.inclinations.as_ref() {
                (leading, restrained) = rank_outputs_to_drives(incl);
            }
        }
        if !leading.is_empty() || !restrained.is_empty() {
            return (leading, restrained);
        }
    }
    if let Some(ctx) = meta
        .contextual
        .as_ref()
        .filter(|c| c.outputs_supplied != Some(false))
    {
        if let Some(outputs) = ctx.outputs.as_ref() {
            let pair = rank_outputs_to_drives(outputs);
            if !pair.0.is_empty() || !pair.1.is_empty() {
                return pair;
            }
        }
    }
    if let Some(base) = meta.baseline.as_ref() {
        if let Some(outputs) = base.outputs.as_ref() {
            return rank_outputs_to_drives(outputs);
        }
    }
    (Vec::new(), Vec::new())
}

fn extract_decision_state_drives(decision: &Value) -> (Vec<String>, Vec<String>) {
    let Some(state) = decision.get("character_state").filter(|v| v.is_object()) else {
        return (Vec::new(), Vec::new());
    };
    let leading = state
        .get("dominant_poles")
        .and_then(Value::as_array)
        .map(|arr| pole_axis_names(arr, 3))
        .unwrap_or_default();
    let restrained = state
        .get("restrained_poles")
        .and_then(Value::as_array)
        .map(|arr| pole_axis_names(arr, 2))
        .unwrap_or_default();
    if !leading.is_empty() || !restrained.is_empty() {
        return (leading, restrained);
    }
    if let Some(incl) = state.get("inclinations").and_then(Value::as_object) {
        let map: BTreeMap<String, Value> =
            incl.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        return rank_outputs_to_drives(&map);
    }
    (Vec::new(), Vec::new())
}

fn decode_event_row(
    db: &Connection,
    r: &rusqlite::Row<'_>,
    fast: bool,
    cache: Option<&SnapshotCache>,
) -> neural::Result<Value> {
    let seq: i64 = r.get(0)?;
    let work: String = r.get(1)?;
    let actor: String = r.get(2)?;
    let target: String = r.get(3)?;
    let kind: String = r.get(4)?;
    let digest: String = r.get(5)?;
    let created: i64 = r.get(6)?;
    let created_utc: Option<String> = r.get(7)?;
    let invocation: Option<String> = r.get(8)?;
    let bytes = row_bytes(r, 9)?.ok_or_else(|| {
        neural::failure(format!("Missing retained object: object:{digest}"))
    })?;
    if !fast && ai_personas::store::sha256_bytes(bytes) != digest {
        return Err(neural::failure("retained object digest mismatch"));
    }
    let body = decode_fast_json(bytes)?;
    let outcome = if kind == "tool_result" && body["tool"] == "document.print_html" {
        if fast {
            print_outcome_fast(db, &body)
        } else {
            print_outcome(db, seq, &body)
        }
    } else if kind == "tool_result" && body["tool"] == "human.requests" {
        if fast {
            outside_lookup_outcome_fast(db, &work, &body)
        } else {
            super::super::outside_lookup::outcome(db, &work, &body)
        }
    } else if kind == "tool_result" || kind == "operator_render" {
        tool_outcome(db, &body, fast, cache)?
    } else {
        Value::Null
    };
    let failed_call = if kind == "provider_failure" {
        Some(provider_failures::for_event(
            db,
            &actor,
            &work,
            &target,
            invocation.as_deref(),
            &body,
        )?)
    } else {
        None
    };
    let mut map = serde_json::Map::new();
    map.insert("event".into(), Value::from(seq));
    map.insert("work".into(), Value::from(work));
    map.insert("actor".into(), Value::from(actor));
    map.insert("target".into(), Value::from(target));
    map.insert("kind".into(), Value::from(kind));
    map.insert("body".into(), body);
    map.insert("tool_outcome".into(), outcome);
    map.insert("digest".into(), Value::from(digest));
    map.insert("created".into(), Value::from(created));
    map.insert("created_utc".into(), Value::from(created_utc));
    map.insert("invocation".into(), Value::from(invocation));
    if let Some(fc) = failed_call {
        map.insert("failed_call".into(), fc);
    }
    Ok(Value::Object(map))
}

pub(super) fn load_events_newest(db: &Connection, limit: i64) -> neural::Result<Vec<Value>> {
    let mut events = Vec::new();
    let mut q = db.prepare(
        "SELECT e.seq,e.work,e.actor,e.target,e.kind,e.digest,e.created,
                strftime('%Y-%m-%d %H:%M:%S UTC',e.created,'unixepoch'),
                e.invocation,o.bytes
         FROM events e LEFT JOIN objects o ON o.digest=e.digest
         ORDER BY e.seq DESC LIMIT ?1",
    )?;
    let mut rows = q.query([limit])?;
    while let Some(r) = rows.next()? {
        events.push(decode_event_row(db, r, false, None)?);
    }
    events.reverse();
    Ok(events)
}

pub(super) fn load_events_after(db: &Connection, after: i64) -> neural::Result<Vec<Value>> {
    let mut events = Vec::new();
    let mut q = db.prepare(
        "SELECT e.seq,e.work,e.actor,e.target,e.kind,e.digest,e.created,
                strftime('%Y-%m-%d %H:%M:%S UTC',e.created,'unixepoch'),
                e.invocation,o.bytes
         FROM events e LEFT JOIN objects o ON o.digest=e.digest
         WHERE e.seq>?1 ORDER BY e.seq",
    )?;
    let mut rows = q.query([after])?;
    while let Some(r) = rows.next()? {
        events.push(decode_event_row(db, r, false, None)?);
    }
    Ok(events)
}

pub(super) fn load_events_before(
    db: &Connection,
    before_seq: i64,
    limit: i64,
    cache: &SnapshotCache,
) -> neural::Result<(Vec<Value>, bool)> {
    if before_seq <= 1 {
        return Ok((Vec::new(), false));
    }
    let cap = usize::try_from(limit.max(0)).unwrap_or(0);
    let mut events = Vec::with_capacity(cap);
    let mut has_more = false;
    let mut q = db.prepare_cached(
        "SELECT e.seq,e.work,e.actor,e.target,e.kind,e.digest,e.created,
                strftime('%Y-%m-%d %H:%M:%S UTC',e.created,'unixepoch'),
                e.invocation,o.bytes
         FROM events e LEFT JOIN objects o ON o.digest=e.digest
         WHERE e.seq<?1 ORDER BY e.seq DESC LIMIT ?2",
    )?;
    let mut rows = q.query(rusqlite::params![before_seq, limit + 1])?;
    while let Some(r) = rows.next()? {
        if events.len() >= cap {
            has_more = true;
            break;
        }
        events.push(decode_event_row(db, r, true, Some(cache))?);
    }
    events.reverse();
    Ok((events, has_more))
}

pub(super) fn load_event_seeds(db: &Connection) -> neural::Result<EventSeeds> {
    let mut work_agg: BTreeMap<String, (usize, i64, i64)> = BTreeMap::new();
    let mut actor_agg: BTreeMap<String, (usize, i64, i64)> = BTreeMap::new();
    {
        // Single pass over `events` computing both per-work and per-actor aggregates
        // (merging what previously required two full table scans).
        let mut q = db.prepare(
            "SELECT work,actor,seq,created,invocation IS NOT NULL AND kind!='appraisal_selected'
             FROM events",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let work_str = r.get_ref(0)?.as_str()?;
            let actor_str = r.get_ref(1)?.as_str()?;
            let seq: i64 = r.get(2)?;
            let created: i64 = r.get(3)?;
            let count_actor: bool = r.get(4)?;

            if let Some((count, max_seq, max_created)) = work_agg.get_mut(work_str) {
                *count += 1;
                if seq >= *max_seq {
                    *max_seq = seq;
                    *max_created = created;
                }
            } else {
                work_agg.insert(work_str.to_owned(), (1, seq, created));
            }

            if count_actor {
                if let Some((count, max_seq, max_created)) = actor_agg.get_mut(actor_str) {
                    *count += 1;
                    if seq >= *max_seq {
                        *max_seq = seq;
                        *max_created = created;
                    }
                } else {
                    actor_agg.insert(actor_str.to_owned(), (1, seq, created));
                }
            }
        }
    }
    let mut delivery_events = Vec::new();
    {
        // Uses the `events_kind_seq(kind, seq)` index to avoid scanning all events.
        let mut q = db.prepare(
            "SELECT e.seq,e.work,e.actor,e.target,e.kind,e.digest,e.created,
                    e.invocation,o.bytes
             FROM events e LEFT JOIN objects o ON o.digest=e.digest
             WHERE e.kind IN ('delivery','delivery_check')
             ORDER BY e.seq",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let seq: i64 = r.get(0)?;
            let work: String = r.get(1)?;
            let actor: String = r.get(2)?;
            let target: String = r.get(3)?;
            let kind: String = r.get(4)?;
            let digest: String = r.get(5)?;
            let created: i64 = r.get(6)?;
            let created_utc = format_utc_timestamp(created);
            let invocation: Option<String> = r.get(7)?;
            let bytes: Option<Vec<u8>> = r.get(8)?;
            let body = decode_verified_json(&digest, bytes)?;
            delivery_events.push(json!({
                "event": seq,
                "work": work,
                "actor": actor,
                "target": target,
                "kind": kind,
                "body": body,
                "tool_outcome": Value::Null,
                "digest": digest,
                "created": created,
                "created_utc": created_utc,
                "invocation": invocation,
            }));
        }
    }
    Ok(EventSeeds {
        work_agg,
        actor_agg,
        delivery_events,
    })
}

fn read_exact_asset_joined(
    db: &Connection,
    handle: &str,
) -> neural::Result<ExactAssetRow> {
    let (kind, rest) = handle
        .split_once(':')
        .ok_or_else(|| neural::failure("reference requires kind:id@revision"))?;
    let (id, revision) = rest
        .rsplit_once('@')
        .ok_or_else(|| neural::failure("reference requires an exact revision"))?;
    let revision: i64 = revision.parse()?;
    let mut stmt = db.prepare_cached(
        "SELECT v.digest,o.bytes,v.created,length(bo.bytes),bo.media,
                EXISTS(
                    SELECT 1 FROM heads h
                    WHERE h.kind=v.kind AND h.id=v.id
                      AND h.revision=v.revision AND h.digest=v.digest
                )
         FROM versions v
         LEFT JOIN objects o ON o.digest=v.digest
         LEFT JOIN objects bo ON bo.digest=CASE
             WHEN o.bytes IS NOT NULL
              AND json_valid(CAST(o.bytes AS TEXT))
              AND json_type(CAST(o.bytes AS TEXT),'$.blob')='text'
             THEN json_extract(CAST(o.bytes AS TEXT),'$.blob')
         END
         WHERE v.kind=?1 AND v.id=?2 AND v.revision=?3",
    )?;
    let (digest, bytes, created, size, media, is_current) = stmt
        .query_row(rusqlite::params![kind, id, revision], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })
        .optional()?
        .ok_or_else(|| {
            neural::failure(format!(
                "No retained version matches exact reference {handle}; copy its observed handle or search its path/cues"
            ))
        })?;
    let body = decode_verified_json(&digest, bytes)?;
    let _ = body["blob"]
        .as_str()
        .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
    Ok((
        store::Record {
            reference: store::Reference {
                kind: kind.into(),
                id: id.into(),
                revision,
                digest,
            },
            body,
        },
        created,
        size,
        media,
        is_current,
    ))
}

fn collect_cited_asset_refs(status: &Value) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for delivery in ["deliveries", "human_requests"]
        .iter()
        .flat_map(|key| status[*key].as_array().into_iter().flatten())
    {
        for reference in delivery["body"]["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            refs.insert(reference.to_owned());
        }
    }
    refs
}

fn asset_feedback_signature(db: &Connection) -> neural::Result<(i64, i64)> {
    Ok(db.query_row(
        "SELECT COUNT(*),COALESCE(MAX(rowid),0) FROM versions WHERE kind='asset_feedback'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

fn extract_asset_id_from_ref(asset_ref_or_id: &str) -> &str {
    let stripped = asset_ref_or_id
        .strip_prefix("asset:")
        .unwrap_or(asset_ref_or_id);
    stripped.rsplit_once('@').map_or(stripped, |(id, _)| id)
}

fn load_active_warnings_by_asset(
    db: &Connection,
    feedback_sig: (i64, i64),
) -> neural::Result<HashMap<String, Vec<Value>>> {
    if feedback_sig.0 == 0 {
        return Ok(HashMap::new());
    }
    let mut stmt = db.prepare_cached(
        "SELECT v.created, v.digest, o.bytes
         FROM versions v
         LEFT JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'asset_feedback'
         ORDER BY v.rowid ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut warnings: Vec<(i64, String, Value)> = Vec::new();
    let mut resolved = HashSet::<String>::new();
    while let Some(r) = rows.next()? {
        let created: i64 = r.get(0)?;
        let digest: String = r.get(1)?;
        let bytes: Option<Vec<u8>> = r.get(2)?;
        let report = decode_verified_json(&digest, bytes)?;
        let Some(asset_id) = report["asset_id"]
            .as_str()
            .or_else(|| report["asset"].as_str().map(extract_asset_id_from_ref))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        match report["kind"].as_str().unwrap_or("note") {
            "warning" => warnings.push((created, asset_id, report)),
            "resolved" => {
                if let Some(target_ref) = report["reply_to"].as_str() {
                    resolved.insert(target_ref.to_owned());
                }
            }
            _ => {}
        }
    }
    let mut by_asset: HashMap<String, Vec<Value>> = HashMap::new();
    for (created, asset_id, report) in warnings {
        let Some(reference) = report["reference"].as_str() else {
            continue;
        };
        if resolved.contains(reference) {
            continue;
        }
        by_asset.entry(asset_id.clone()).or_default().push(json!({
            "reference": reference,
            "asset": report["asset"],
            "asset_id": asset_id,
            "kind": "warning",
            "author": report["author"],
            "author_kind": report["author_kind"],
            "work": report["work"],
            "text": report["text"],
            "evidence": report["evidence"],
            "experience": report["experience"],
            "created": created,
        }));
    }
    Ok(by_asset)
}

/// Phase 0 asset load: resolve only artifacts cited by deliveries and
/// human_requests via a single joined query per cited ref so Stage Delivery
/// cards show accurate names/sizes/media on Frame 1 without loading 2,000+
/// library assets yet.
pub(super) fn load_assets_delivery_only(
    db: &Connection,
    status: &Value,
    cache: &mut SnapshotCache,
) -> neural::Result<(SharedVec<Value>, u64, bool, bool)> {
    let total_asset_heads: i64 =
        db.query_row("SELECT COUNT(*) FROM heads WHERE kind='asset'", [], |r| {
            r.get(0)
        })?;
    let feedback_sig = asset_feedback_signature(db)?;
    let warnings_by_asset = load_active_warnings_by_asset(db, feedback_sig)?;
    let mut delivery_refs = BTreeSet::new();
    for delivery in status["deliveries"].as_array().into_iter().flatten() {
        for reference in delivery["body"]["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            delivery_refs.insert(reference.to_owned());
        }
    }
    let mut request_refs = BTreeSet::new();
    for req in status["human_requests"].as_array().into_iter().flatten() {
        for reference in req["body"]["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !delivery_refs.contains(reference) {
                request_refs.insert(reference.to_owned());
            }
        }
    }

    let mut assets = Vec::with_capacity(delivery_refs.len() + request_refs.len());
    let mut head_keys = Vec::new();
    let mut historical_refs = BTreeSet::new();
    let mut blob_meta = Vec::new();

    for reference in &delivery_refs {
        let (record, created, size, media, is_current) = read_exact_asset_joined(db, reference)?;
        let blob = record.body["blob"].as_str().unwrap_or("");
        if let (Some(sz), Some(med)) = (size, media.as_ref()) {
            insert_capped(
                &mut cache.assets,
                (record.reference.id.clone(), record.reference.revision),
                CachedAssetMeta {
                    blob: blob.to_owned(),
                    size: sz,
                    media: med.clone(),
                    created,
                    path: record.body["path"].clone(),
                },
            );
        }
        if is_current {
            head_keys.push((
                record.reference.id.clone(),
                record.reference.revision,
                record.reference.digest.clone(),
            ));
        } else {
            historical_refs.insert(reference.clone());
            insert_capped(
                &mut cache.historical_assets,
                reference.clone(),
                record.clone(),
            );
        }
        blob_meta.push((size, media.clone()));
        let handle = record.reference.handle();
        let active_warnings = warnings_by_asset
            .get(&record.reference.id)
            .cloned()
            .unwrap_or_default();
        assets.push(json!({
            "reference": handle,
            "body": record.body,
            "size": size,
            "media": media,
            "created": created,
            "revision": record.reference.revision,
            "current": is_current,
            "active_warnings": active_warnings,
        }));
    }
    for reference in &request_refs {
        // Phase 0 reads raw unverified human_request heads; tolerate broken refs
        // here and let Phase 1's canonical `human_requests::register::workspace`
        // report unavailable requests cleanly.
        let Ok((record, created, size, media, is_current)) = read_exact_asset_joined(db, reference)
        else {
            continue;
        };
        let blob = record.body["blob"].as_str().unwrap_or("");
        if let (Some(sz), Some(med)) = (size, media.as_ref()) {
            insert_capped(
                &mut cache.assets,
                (record.reference.id.clone(), record.reference.revision),
                CachedAssetMeta {
                    blob: blob.to_owned(),
                    size: sz,
                    media: med.clone(),
                    created,
                    path: record.body["path"].clone(),
                },
            );
        }
        if is_current {
            head_keys.push((
                record.reference.id.clone(),
                record.reference.revision,
                record.reference.digest.clone(),
            ));
        } else {
            historical_refs.insert(reference.clone());
            insert_capped(
                &mut cache.historical_assets,
                reference.clone(),
                record.clone(),
            );
        }
        blob_meta.push((size, media.clone()));
        let handle = record.reference.handle();
        let active_warnings = warnings_by_asset
            .get(&record.reference.id)
            .cloned()
            .unwrap_or_default();
        assets.push(json!({
            "reference": handle,
            "body": record.body,
            "size": size,
            "media": media,
            "created": created,
            "revision": record.reference.revision,
            "current": is_current,
            "active_warnings": active_warnings,
        }));
    }

    assets.sort_by_key(|a| std::cmp::Reverse(a["created"].as_i64().unwrap_or(0)));
    let complete = total_asset_heads == 0;
    if complete {
        cache.asset_heads_complete = true;
    }
    let sig = AssetsSignature {
        complete,
        heads: head_keys,
        historical_refs,
        blob_meta,
        feedback_sig,
    };
    cache.assets_version = next_assets_version();
    cache.cached_assets = SharedVec::from_vec(assets);
    cache.assets_signature = Some(sig);
    Ok((
        cache.cached_assets.clone(),
        cache.assets_version,
        complete,
        true,
    ))
}

/// Phase 1 / steady-state full asset load with single-JOIN cold path,
/// signature-based `Arc::clone` memoization on unchanged commits, and
/// single-JOIN incremental fetch for changed heads/blobs.
pub(super) fn load_assets_full(
    db: &Connection,
    status: &Value,
    cache: &mut SnapshotCache,
) -> neural::Result<(SharedVec<Value>, u64, bool)> {
    let cited_refs = collect_cited_asset_refs(status);
    let feedback_sig = asset_feedback_signature(db)?;

    if cache.asset_heads_complete {
        let mut head_keys = Vec::new();
        let mut current_handles = HashSet::new();
        {
            let mut q = db.prepare(
                "SELECT id,revision,digest FROM heads WHERE kind='asset' ORDER BY id",
            )?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                let revision: i64 = r.get(1)?;
                let digest: String = r.get(2)?;
                current_handles.insert(format!("asset:{id}@{revision}"));
                head_keys.push((id, revision, digest));
            }
        }
        let historical_only: BTreeSet<String> = cited_refs
            .into_iter()
            .filter(|r| !current_handles.contains(r))
            .collect();

        if let Some(sig) = cache.assets_signature.as_ref() {
            if sig.complete
                && sig.heads == head_keys
                && sig.historical_refs == historical_only
                && sig.feedback_sig == feedback_sig
                && !sig.has_missing_blob()
            {
                return Ok((cache.cached_assets.clone(), cache.assets_version, false));
            }
        }

        let warnings_by_asset = load_active_warnings_by_asset(db, feedback_sig)?;

        let mut assets = Vec::with_capacity(head_keys.len() + historical_only.len());
        let mut blob_meta = Vec::with_capacity(head_keys.len() + historical_only.len());
        let mut active_asset_head_keys = BTreeSet::new();
        let mut active_asset_keys = BTreeSet::new();
        let mut active_historical_assets = BTreeSet::new();

        for (id, revision, digest) in &head_keys {
            let head_key = (id.clone(), *revision, digest.clone());
            let asset_key = (id.clone(), *revision);
            let (body, size, media, created) = if let Some(cached_body) =
                cache.asset_heads.get(&head_key).cloned()
            {
                let blob = cached_body["blob"]
                    .as_str()
                    .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
                if let Some(meta) = cache
                    .assets
                    .get(&asset_key)
                    .filter(|entry| entry.blob == blob)
                {
                    (
                        cached_body,
                        Some(meta.size),
                        Some(meta.media.clone()),
                        meta.created,
                    )
                } else {
                    let mut stmt = db.prepare_cached(
                        "SELECT v.created,length(bo.bytes),bo.media
                         FROM versions v
                         LEFT JOIN objects bo ON bo.digest=?3
                         WHERE v.kind='asset' AND v.id=?1 AND v.revision=?2",
                    )?;
                    let (created, size, media): (i64, Option<i64>, Option<String>) = stmt
                        .query_row(rusqlite::params![id, revision, blob], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })?;
                    if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                        insert_capped(
                            &mut cache.assets,
                            asset_key.clone(),
                            CachedAssetMeta {
                                blob: blob.to_owned(),
                                size: sz,
                                media: med.clone(),
                                created,
                                path: cached_body["path"].clone(),
                            },
                        );
                    }
                    (cached_body, size, media, created)
                }
            } else {
                let mut stmt = db.prepare_cached(
                    "SELECT o.bytes,v.created,length(bo.bytes),bo.media
                     FROM versions v
                     LEFT JOIN objects o ON o.digest=?3
                     LEFT JOIN objects bo ON bo.digest=CASE
                         WHEN o.bytes IS NOT NULL
                          AND json_valid(CAST(o.bytes AS TEXT))
                          AND json_type(CAST(o.bytes AS TEXT),'$.blob')='text'
                         THEN json_extract(CAST(o.bytes AS TEXT),'$.blob')
                     END
                     WHERE v.kind='asset' AND v.id=?1 AND v.revision=?2",
                )?;
                let (bytes, created, size, media): (
                    Option<Vec<u8>>,
                    i64,
                    Option<i64>,
                    Option<String>,
                ) = stmt.query_row(rusqlite::params![id, revision, digest], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                let body = decode_verified_json(digest, bytes)?;
                let blob = body["blob"]
                    .as_str()
                    .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
                insert_capped(&mut cache.asset_heads, head_key.clone(), body.clone());
                if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                    insert_capped(
                        &mut cache.assets,
                        asset_key.clone(),
                        CachedAssetMeta {
                            blob: blob.to_owned(),
                            size: sz,
                            media: med.clone(),
                            created,
                            path: body["path"].clone(),
                        },
                    );
                }
                (body, size, media, created)
            };
            active_asset_head_keys.insert(head_key);
            active_asset_keys.insert(asset_key);
            blob_meta.push((size, media.clone()));
            let handle = format!("asset:{id}@{revision}");
            let active_warnings = warnings_by_asset.get(id).cloned().unwrap_or_default();
            assets.push(json!({
                "reference": handle,
                "body": body,
                "size": size,
                "media": media,
                "created": created,
                "revision": revision,
                "current": true,
                "active_warnings": active_warnings,
            }));
        }

        for reference in &historical_only {
            let (record, size, media, created) = if let Some(cached_rec) =
                cache.historical_assets.get(reference).cloned()
            {
                let blob = cached_rec.body["blob"]
                    .as_str()
                    .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
                let key = (cached_rec.reference.id.clone(), cached_rec.reference.revision);
                if let Some(meta) = cache.assets.get(&key).filter(|entry| entry.blob == blob) {
                    (
                        cached_rec,
                        Some(meta.size),
                        Some(meta.media.clone()),
                        meta.created,
                    )
                } else {
                    let (rec, created, size, media, _) = read_exact_asset_joined(db, reference)?;
                    let blob = rec.body["blob"].as_str().unwrap_or("");
                    if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                        insert_capped(
                            &mut cache.assets,
                            (rec.reference.id.clone(), rec.reference.revision),
                            CachedAssetMeta {
                                blob: blob.to_owned(),
                                size: sz,
                                media: med.clone(),
                                created,
                                path: rec.body["path"].clone(),
                            },
                        );
                    }
                    (rec, size, media, created)
                }
            } else {
                let (rec, created, size, media, _) = read_exact_asset_joined(db, reference)?;
                let blob = rec.body["blob"].as_str().unwrap_or("");
                insert_capped(
                    &mut cache.historical_assets,
                    reference.clone(),
                    rec.clone(),
                );
                if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                    insert_capped(
                        &mut cache.assets,
                        (rec.reference.id.clone(), rec.reference.revision),
                        CachedAssetMeta {
                            blob: blob.to_owned(),
                            size: sz,
                            media: med.clone(),
                            created,
                            path: rec.body["path"].clone(),
                        },
                    );
                }
                (rec, size, media, created)
            };
            active_historical_assets.insert(reference.clone());
            active_asset_keys.insert((record.reference.id.clone(), record.reference.revision));
            blob_meta.push((size, media.clone()));
            let handle = record.reference.handle();
            let active_warnings = warnings_by_asset
                .get(&record.reference.id)
                .cloned()
                .unwrap_or_default();
            assets.push(json!({
                "reference": handle,
                "body": record.body,
                "size": size,
                "media": media,
                "created": created,
                "revision": record.reference.revision,
                "current": false,
                "active_warnings": active_warnings,
            }));
        }

        cache
            .asset_heads
            .retain(|key, _| active_asset_head_keys.contains(key));
        cache
            .historical_assets
            .retain(|reference, _| active_historical_assets.contains(reference));
        cache
            .assets
            .retain(|key, _| active_asset_keys.contains(key));
        assets.sort_by_key(|a| std::cmp::Reverse(a["created"].as_i64().unwrap_or(0)));
        let new_sig = AssetsSignature {
            complete: true,
            heads: head_keys,
            historical_refs: historical_only,
            blob_meta,
            feedback_sig,
        };
        if cache.assets_signature.as_ref() == Some(&new_sig) {
            return Ok((cache.cached_assets.clone(), cache.assets_version, false));
        }
        cache.assets_version = next_assets_version();
        cache.cached_assets = SharedVec::from_vec(assets);
        cache.assets_signature = Some(new_sig);
        return Ok((cache.cached_assets.clone(), cache.assets_version, true));
    }

    // Cold single-JOIN bulk load (Phase 1): replaces 4,000+ N+1 queries with 1 query.
    let warnings_by_asset = load_active_warnings_by_asset(db, feedback_sig)?;
    let mut head_keys = Vec::new();
    let mut current_handles = HashSet::new();
    let mut assets = Vec::new();
    let mut blob_meta = Vec::new();
    let mut active_asset_head_keys = BTreeSet::new();
    let mut active_asset_keys = BTreeSet::new();
    {
        let mut q = db.prepare(
            "SELECT h.id,h.revision,h.digest,o.bytes,v.created,length(bo.bytes),bo.media
             FROM heads h
             LEFT JOIN objects o ON o.digest=h.digest
             LEFT JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
             LEFT JOIN objects bo ON bo.digest=CASE
                 WHEN o.bytes IS NOT NULL
                  AND json_valid(CAST(o.bytes AS TEXT))
                  AND json_type(CAST(o.bytes AS TEXT),'$.blob')='text'
                 THEN json_extract(CAST(o.bytes AS TEXT),'$.blob')
             END
             WHERE h.kind='asset'
             ORDER BY h.id",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let revision: i64 = r.get(1)?;
            let digest: String = r.get(2)?;
            let bytes: Option<Vec<u8>> = r.get(3)?;
            let created: i64 = r
                .get::<_, Option<i64>>(4)?
                .ok_or_else(|| neural::failure("Asset head is missing its version record"))?;
            let size: Option<i64> = r.get(5)?;
            let media: Option<String> = r.get(6)?;
            let body = decode_verified_json(&digest, bytes)?;
            let blob = body["blob"]
                .as_str()
                .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
            let head_key = (id.clone(), revision, digest.clone());
            let asset_key = (id.clone(), revision);
            insert_capped(&mut cache.asset_heads, head_key.clone(), body.clone());
            if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                insert_capped(
                    &mut cache.assets,
                    asset_key.clone(),
                    CachedAssetMeta {
                        blob: blob.to_owned(),
                        size: sz,
                        media: med.clone(),
                        created,
                        path: body["path"].clone(),
                    },
                );
            }
            active_asset_head_keys.insert(head_key.clone());
            active_asset_keys.insert(asset_key);
            let handle = format!("asset:{id}@{revision}");
            current_handles.insert(handle.clone());
            head_keys.push(head_key);
            blob_meta.push((size, media.clone()));
            let active_warnings = warnings_by_asset.get(&id).cloned().unwrap_or_default();
            assets.push(json!({
                "reference": handle,
                "body": body,
                "size": size,
                "media": media,
                "created": created,
                "revision": revision,
                "current": true,
                "active_warnings": active_warnings,
            }));
        }
    }

    let historical_only: BTreeSet<String> = cited_refs
        .into_iter()
        .filter(|r| !current_handles.contains(r))
        .collect();
    let mut active_historical_assets = BTreeSet::new();
    for reference in &historical_only {
        let (record, size, media, created) = if let Some(cached_rec) =
            cache.historical_assets.get(reference).cloned()
        {
            let blob = cached_rec.body["blob"]
                .as_str()
                .ok_or_else(|| neural::failure("Artifact has no retained content"))?;
            let key = (cached_rec.reference.id.clone(), cached_rec.reference.revision);
            if let Some(meta) = cache.assets.get(&key).filter(|entry| entry.blob == blob) {
                (
                    cached_rec,
                    Some(meta.size),
                    Some(meta.media.clone()),
                    meta.created,
                )
            } else {
                let (rec, created, size, media, _) = read_exact_asset_joined(db, reference)?;
                let blob = rec.body["blob"].as_str().unwrap_or("");
                if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                    insert_capped(
                        &mut cache.assets,
                        (rec.reference.id.clone(), rec.reference.revision),
                        CachedAssetMeta {
                            blob: blob.to_owned(),
                            size: sz,
                            media: med.clone(),
                            created,
                            path: rec.body["path"].clone(),
                        },
                    );
                }
                (rec, size, media, created)
            }
        } else {
            let (rec, created, size, media, _) = read_exact_asset_joined(db, reference)?;
            let blob = rec.body["blob"].as_str().unwrap_or("");
            insert_capped(
                &mut cache.historical_assets,
                reference.clone(),
                rec.clone(),
            );
            if let (Some(sz), Some(med)) = (size, media.as_ref()) {
                insert_capped(
                    &mut cache.assets,
                    (rec.reference.id.clone(), rec.reference.revision),
                    CachedAssetMeta {
                        blob: blob.to_owned(),
                        size: sz,
                        media: med.clone(),
                        created,
                        path: rec.body["path"].clone(),
                    },
                );
            }
            (rec, size, media, created)
        };
        active_historical_assets.insert(reference.clone());
        active_asset_keys.insert((record.reference.id.clone(), record.reference.revision));
        blob_meta.push((size, media.clone()));
        let handle = record.reference.handle();
        let active_warnings = warnings_by_asset
            .get(&record.reference.id)
            .cloned()
            .unwrap_or_default();
        assets.push(json!({
            "reference": handle,
            "body": record.body,
            "size": size,
            "media": media,
            "created": created,
            "revision": record.reference.revision,
            "current": false,
            "active_warnings": active_warnings,
        }));
    }

    cache.asset_heads_complete = true;
    cache
        .asset_heads
        .retain(|key, _| active_asset_head_keys.contains(key));
    cache
        .historical_assets
        .retain(|reference, _| active_historical_assets.contains(reference));
    cache
        .assets
        .retain(|key, _| active_asset_keys.contains(key));
    assets.sort_by_key(|a| std::cmp::Reverse(a["created"].as_i64().unwrap_or(0)));
    let new_sig = AssetsSignature {
        complete: true,
        heads: head_keys,
        historical_refs: historical_only,
        blob_meta,
        feedback_sig,
    };
    if cache.assets_signature.as_ref() == Some(&new_sig) {
        return Ok((cache.cached_assets.clone(), cache.assets_version, false));
    }
    cache.assets_version = next_assets_version();
    cache.cached_assets = SharedVec::from_vec(assets);
    cache.assets_signature = Some(new_sig);
    Ok((cache.cached_assets.clone(), cache.assets_version, true))
}

fn open_work_ids(status: &Value) -> HashSet<&str> {
    status["work"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["body"]["phase"] != "dissolved")
        .filter_map(|w| w["body"]["id"].as_str())
        .collect()
}

pub(super) fn load_characters_and_recovery(
    db: &Connection,
    status: &Value,
    cache: &mut SnapshotCache,
    fast_only: bool,
) -> neural::Result<CharactersAndRecovery> {
    let mut characters = BTreeMap::new();
    let mut active_character_keys = BTreeSet::new();
    let mut inference_recovery = BTreeMap::new();
    let personas = status["personas"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let active_personas: Option<HashSet<&str>> = if fast_only && personas.len() > 24 {
        let open_works = open_work_ids(status);
        let set: HashSet<&str> = status["participation"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| {
                p["body"]["work"]
                    .as_str()
                    .is_some_and(|w| open_works.contains(w))
            })
            .filter_map(|p| p["body"]["persona"].as_str())
            .collect();
        (!set.is_empty()).then_some(set)
    } else {
        None
    };

    let mut all_complete = true;
    for p in personas {
        let actor = p["body"]["id"].as_str().unwrap_or("");
        if let Some(recovery) = neural::recovery::pending(db, actor)? {
            inference_recovery.insert(actor.to_owned(), recovery);
        }
        if let Some(digest) = p["body"]["model"].as_str() {
            if let Some(filter) = active_personas.as_ref() {
                if !filter.contains(actor) {
                    all_complete = false;
                    continue;
                }
            }
            let key = (actor.to_owned(), digest.to_owned());
            let character = if fast_only {
                if let Some(cached) = cache.characters.get(&key) {
                    if !cached.full {
                        all_complete = false;
                    }
                    Arc::clone(&cached.character)
                } else {
                    all_complete = false;
                    let contract = standard_contract();
                    let model: ModelPackage = store::object(db, digest)?;
                    let baseline = model
                        .evaluate(contract, &Appraisal::default())
                        .map_err(neural::failure)?;
                    if model.persona != actor {
                        return Err(neural::failure(
                            "Character package owner or fingerprint differs",
                        ));
                    }
                    let numerical = model.numerical_digest(contract).map_err(neural::failure)?;
                    let built = Arc::new(Character {
                        model,
                        previous: None,
                        numerical,
                        baseline,
                        epoch1: None,
                        epoch1_baseline: None,
                    });
                    insert_capped(
                        &mut cache.characters,
                        key.clone(),
                        CachedCharacterEntry {
                            character: Arc::clone(&built),
                            full: false,
                        },
                    );
                    built
                }
            } else {
                let epoch = p["body"]["epoch"].as_u64().unwrap_or(0);
                let cached_full = cache.characters.get(&key).filter(|entry| entry.full);
                let contract = standard_contract();
                let mut reused_full = None;
                if let Some(cached) = cached_full {
                    let expected_prev =
                        resolve_previous_epoch_digest(db, actor, epoch, &cached.character.model);
                    let cached_prev = cached
                        .character
                        .previous
                        .as_ref()
                        .and_then(|m| m.digest().ok());
                    if cached_prev == expected_prev {
                        reused_full = Some(Arc::clone(&cached.character));
                    }
                }
                if let Some(character) = reused_full {
                    character
                } else {
                    let (model, baseline) = if let Some(partial) = cache.characters.get(&key) {
                        let m = partial.character.model.clone();
                        let b = partial.character.baseline.clone();
                        if m.persona != actor || m.digest().map_err(neural::failure)? != digest {
                            return Err(neural::failure(
                                "Character package owner or fingerprint differs",
                            ));
                        }
                        (m, b)
                    } else {
                        let model: ModelPackage = store::object(db, digest)?;
                        let baseline = model
                            .evaluate(contract, &Appraisal::default())
                            .map_err(neural::failure)?;
                        if model.persona != actor
                            || model.digest().map_err(neural::failure)? != digest
                        {
                            return Err(neural::failure(
                                "Character package owner or fingerprint differs",
                            ));
                        }
                        (model, baseline)
                    };
                    let prev_digest = resolve_previous_epoch_digest(db, actor, epoch, &model);
                    let previous = prev_digest
                        .as_deref()
                        .map(|pd| -> neural::Result<_> {
                            if let Some(prev_cached) =
                                cache.characters.get(&(actor.to_owned(), pd.to_owned()))
                            {
                                return Ok(prev_cached.character.model.clone());
                            }
                            let package: ModelPackage = store::object(db, pd)?;
                            package.validate(contract).map_err(neural::failure)?;
                            if package.persona != actor
                                || package.digest().map_err(neural::failure)? != pd
                            {
                                return Err(neural::failure(
                                    "Predecessor is not an exact model of this persona",
                                ));
                            }
                            Ok(package)
                        })
                        .transpose()?;
                    let predecessor_model = (prev_digest.as_deref()
                        == model.predecessor.as_deref())
                    .then_some(previous.as_ref())
                    .flatten();
                    let (epoch1, epoch1_baseline) = resolve_epoch1(
                        db,
                        contract,
                        cache,
                        actor,
                        digest,
                        model.predecessor.as_deref(),
                        predecessor_model,
                    );
                    let numerical = model.numerical_digest(contract).map_err(neural::failure)?;
                    let built = Arc::new(Character {
                        model,
                        previous,
                        numerical,
                        baseline,
                        epoch1,
                        epoch1_baseline,
                    });
                    insert_capped(
                        &mut cache.characters,
                        key.clone(),
                        CachedCharacterEntry {
                            character: Arc::clone(&built),
                            full: true,
                        },
                    );
                    built
                }
            };
            active_character_keys.insert(key);
            characters.insert(actor.to_owned(), character);
        }
    }
    if !fast_only {
        cache
            .characters
            .retain(|key, _| active_character_keys.contains(key));
        all_complete = true;
    }
    Ok((characters, inference_recovery, all_complete))
}

pub(super) fn load_evaluations(
    db: &Connection,
    status: &Value,
    cache: &mut SnapshotCache,
    open_works_only: bool,
) -> neural::Result<EvaluationsAndProvenance> {
    let open_works = open_works_only.then(|| open_work_ids(status));
    let dissolved_works: HashMap<&str, (i64, &str)> = if open_works_only {
        HashMap::new()
    } else {
        status["work"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|w| w["body"]["phase"] == "dissolved")
            .filter_map(|w| {
                let id = w["body"]["id"].as_str()?;
                let rev = w["reference"]["revision"].as_i64()?;
                let digest = w["reference"]["digest"].as_str()?;
                Some((id, (rev, digest)))
            })
            .collect()
    };
    let persona_models: HashMap<&str, Option<&str>> = if dissolved_works.is_empty() {
        HashMap::new()
    } else {
        status["personas"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let id = p["body"]["id"].as_str()?;
                Some((id, p["body"]["model"].as_str()))
            })
            .collect()
    };
    let now = neural::now();
    let mut evaluations = BTreeMap::new();
    let mut appraisal_provenance = BTreeMap::new();
    let mut active_dissolved_keys = BTreeSet::new();
    for p in status["participation"].as_array().into_iter().flatten() {
        if let Some(open) = open_works.as_ref() {
            if !p["body"]["work"]
                .as_str()
                .is_some_and(|w| open.contains(w))
            {
                continue;
            }
        }
        if let Some(reference) = p["body"]["last_evaluation"].as_str() {
            if let Some(digest) = reference.strip_prefix("object:") {
                let evaluation = if let Some(cached) = cache.evaluations.get(reference) {
                    cached.clone()
                } else {
                    let loaded: Evaluation = store::object(db, digest)?;
                    insert_capped(&mut cache.evaluations, reference.to_owned(), loaded.clone());
                    loaded
                };
                let work_id = p["body"]["work"].as_str().unwrap_or("");
                let persona_id = p["body"]["persona"].as_str().unwrap_or("");
                let dissolved_key = dissolved_works.get(work_id).and_then(|&(w_rev, w_dig)| {
                    let p_rev = p["reference"]["revision"].as_i64()?;
                    let p_dig = p["reference"]["digest"].as_str()?;
                    let model = persona_models
                        .get(persona_id)
                        .copied()
                        .flatten()
                        .map(str::to_owned);
                    Some(DissolvedProvenanceKey {
                        work_revision: w_rev,
                        work_digest: w_dig.to_owned(),
                        part_revision: p_rev,
                        part_digest: p_dig.to_owned(),
                        persona_model: model,
                        last_evaluation: reference.to_owned(),
                    })
                });
                if let Some(ref dkey) = dissolved_key {
                    let pair = (work_id.to_owned(), persona_id.to_owned());
                    active_dissolved_keys.insert(pair.clone());
                    if let Some(cached) = cache.dissolved_provenance.get(&pair) {
                        if &cached.key == dkey && cached.reconsider_at.is_none_or(|at| now < at) {
                            if let Some(prov) = cached.provenance.as_ref() {
                                appraisal_provenance.insert(pair, prov.clone());
                            }
                            evaluations.insert(reference.into(), evaluation);
                            continue;
                        }
                    }
                }
                let participation: neural::protocol::Participation =
                    serde_json::from_value(p["body"].clone())?;
                let observed = neural::context::appraisal_context(db, &participation)?;
                let selected = &observed["contextual"];
                let origin = if selected["provenance"].is_object() {
                    Some(selected["provenance"].clone())
                } else {
                    neural::context::appraisal_provenance(
                        db,
                        &participation.work,
                        &participation.persona,
                        reference,
                        participation.turn,
                    )?
                };
                let mut computed_prov = None;
                let mut reconsider_at = None;
                if let Some(mut provenance) = origin {
                    provenance["basis"] = observed["basis"].clone();
                    provenance["correspondence"] = selected["correspondence"].clone();
                    provenance["changed_dependencies"] = selected["changed_dependencies"].clone();
                    let review = match selected.get("reconsideration") {
                        Some(current) => Some(("reconsideration", current.clone())),
                        None => evaluation
                            .appraisal
                            .reconsideration
                            .as_ref()
                            .map(|rule| {
                                serde_json::to_value(rule)
                                    .map(|v| ("recorded_reconsideration", v))
                            })
                            .transpose()?,
                    };
                    if let Some((key, mut review)) = review {
                        if let Some(deadline) = review["at_unix"].as_i64() {
                            if key == "reconsideration" {
                                reconsider_at = Some(deadline);
                            }
                            if let Some(utc) = format_utc_timestamp(deadline) {
                                review["at_utc"] = json!(utc);
                            }
                        }
                        provenance[key] = review;
                    }
                    computed_prov = Some(provenance.clone());
                    appraisal_provenance
                        .insert((participation.work.clone(), participation.persona.clone()), provenance);
                }
                if let Some(dkey) = dissolved_key {
                    insert_capped(
                        &mut cache.dissolved_provenance,
                        (participation.work, participation.persona),
                        CachedDissolvedProvenance {
                            key: dkey,
                            provenance: computed_prov,
                            reconsider_at,
                        },
                    );
                }
                evaluations.insert(reference.into(), evaluation);
            }
        }
    }
    if !open_works_only {
        cache
            .evaluations
            .retain(|reference, _| evaluations.contains_key(reference));
        cache
            .dissolved_provenance
            .retain(|pair, _| active_dissolved_keys.contains(pair));
    }
    Ok((evaluations, appraisal_provenance))
}

pub(super) fn load_candidates_and_assessments(
    db: &Connection,
    cache: &mut SnapshotCache,
) -> neural::Result<(Vec<Value>, Vec<Arc<Value>>)> {
    let mut candidates = Vec::new();
    let mut active_candidate_keys = BTreeSet::new();
    {
        let mut candidate_heads = db.prepare(
            "SELECT id,revision,digest FROM heads WHERE kind='candidate' ORDER BY id",
        )?;
        for row in candidate_heads.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, revision, digest) = row?;
            let key = (id.clone(), revision, digest.clone());
            let entry = if let Some(cached) = cache.candidates.get(&key) {
                cached.clone()
            } else {
                let body = read_verified_json(db, &digest)?;
                let built = json!({
                    "reference": format!("candidate:{id}@{revision}"),
                    "body": body,
                });
                insert_capped(&mut cache.candidates, key.clone(), built.clone());
                built
            };
            active_candidate_keys.insert(key);
            candidates.push(entry);
        }
    }
    cache
        .candidates
        .retain(|key, _| active_candidate_keys.contains(key));
    let mut assessments = Vec::new();
    let mut active_assessment_keys = BTreeSet::new();
    {
        let mut assessment_heads = db.prepare(
            "SELECT h.id,h.revision,h.digest FROM heads h JOIN versions v
             ON (h.kind,h.id,h.revision)=(v.kind,v.id,v.revision)
             WHERE h.kind='assessment' ORDER BY v.created DESC,v.rowid DESC",
        )?;
        for row in assessment_heads.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, revision, digest) = row?;
            let key = (id.clone(), revision, digest.clone());
            let entry = if let Some(cached) = cache.assessments.get(&key) {
                Arc::clone(cached)
            } else {
                let body = read_verified_json(db, &digest)?;
                let mut cases = Vec::new();
                let mut max_projection: Option<u64> = None;
                for case in body["observations"].as_array().into_iter().flatten() {
                    let arms = case["arms"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|arm| {
                            let outputs = arm["evaluation"]["outputs"].as_object().map(|axes| {
                                axes.iter()
                                    .map(|(name, axis)| (name.clone(), axis["value"].clone()))
                                    .collect::<serde_json::Map<_, _>>()
                            });
                            json!({
                                "arm": arm["arm"],
                                "response": arm["response"],
                                "state": arm["state"],
                                "error": arm["error"],
                                "outputs": outputs,
                                "option_inclinations": arm["option_inclinations"],
                                "receipt": arm["receipt"],
                            })
                        })
                        .collect::<Vec<_>>();
                    let case_projection = case["replay_projection"]
                        .as_u64()
                        .or_else(|| case["origin"]["replay_projection"].as_u64())
                        .or_else(|| matched_replay_projection(db, &case["matched_input"]))
                        .or_else(|| {
                            case["arms"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .find_map(|arm| {
                                    matched_replay_projection(db, &arm["matched_input"])
                                })
                        });
                    if let Some(proj) = case_projection {
                        max_projection = Some(max_projection.map_or(proj, |cur| cur.max(proj)));
                    }
                    cases.push(json!({
                        "origin": case["origin"],
                        "situation": case["probe"]["situation"],
                        "matched_input": case["matched_input"],
                        "replay_projection": case_projection,
                        "image_count": case["image_count"],
                        "arms": arms,
                    }));
                }
                let replay_projection = body["replay_projection"]
                    .as_u64()
                    .or_else(|| matched_replay_projection(db, &body["matched_input"]))
                    .or(max_projection);
                let built = Arc::new(json!({
                    "reference": format!("assessment:{id}@{revision}"),
                    "owner": body["owner"],
                    "kind": body["comparison_kind"],
                    "candidate": body["candidate"],
                    "completed": body["completed"],
                    "interruption": body["interruption"],
                    "replay_projection": replay_projection,
                    "cases": cases,
                }));
                insert_capped(&mut cache.assessments, key.clone(), Arc::clone(&built));
                built
            };
            active_assessment_keys.insert(key);
            assessments.push(entry);
        }
    }
    cache
        .assessments
        .retain(|key, _| active_assessment_keys.contains(key));
    Ok((candidates, assessments))
}

fn project_decision_row(
    db: &Connection,
    r: &rusqlite::Row<'_>,
    fast: bool,
) -> neural::Result<Value> {
    let invocation: String = r.get(0)?;
    let actor: String = r.get(1)?;
    let work: String = r.get(2)?;
    let response: String = r.get(3)?;
    let request: String = r.get(4)?;
    let accepted: i64 = r.get(5)?;
    let order: i64 = r.get(6)?;
    let accepted_utc: Option<String> = r.get(7)?;
    let cu_rev: Option<i64> = r.get(9)?;
    let cu_digest: Option<String> = r.get(10)?;

    let response_bytes = row_bytes(r, 8)?.ok_or_else(|| {
        neural::failure(format!("Missing retained object: object:{response}"))
    })?;
    if !fast && ai_personas::store::sha256_bytes(response_bytes) != response {
        return Err(neural::failure("retained object digest mismatch"));
    }
    let mut decision = decode_fast_json(response_bytes)?;
    let mut has_archive_ops = false;
    let mut op_categories: Vec<String> = Vec::new();
    let operations: Vec<Value> = match decision.get_mut("operations").map(Value::take) {
        Some(Value::Array(ops)) => ops
            .into_iter()
            .filter_map(|mut op| {
                if let Some(tool) = op["tool"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
                    if tool.starts_with("archive.") || tool.starts_with("asset.") {
                        has_archive_ops = true;
                    }
                    if op_categories.len() < 8 && !op_categories.iter().any(|t| t == tool) {
                        op_categories.push(tool.to_owned());
                    }
                }
                let keep = matches!(
                    op["tool"].as_str(),
                    Some(
                        "development.update"
                            | "development.close"
                            | "persona.initialize"
                            | "persona.evaluate"
                            | "persona.paths"
                            | "persona.replay_input"
                            | "persona.patch"
                            | "persona.assess"
                    )
                );
                if !keep {
                    return None;
                }
                let mut entry = serde_json::Map::new();
                entry.insert("id".into(), op["id"].take());
                entry.insert("tool".into(), op["tool"].take());
                Some(Value::Object(entry))
            })
            .collect(),
        _ => Vec::new(),
    };
    let reply_excerpt = decision
        .get("reply")
        .and_then(Value::as_str)
        .and_then(|raw| clip_target(raw, 180));
    let has_reply = reply_excerpt.is_some();

    let (character_use, basis, has_image_inputs, mut leading_drives, mut restrained_axes) =
        if let (Some(rev), Some(digest)) = (cu_rev, cu_digest) {
            let bytes = row_bytes(r, 11)?.ok_or_else(|| {
                neural::failure(format!("Missing retained object: object:{digest}"))
            })?;
            if !fast && ai_personas::store::sha256_bytes(bytes) != digest {
                return Err(neural::failure("retained object digest mismatch"));
            }
            let meta: CharacterUseMeta = serde_json::from_slice(bytes)?;
            let (leading, restrained) = extract_character_use_drives(bytes);
            (
                Some(format!("character_use:{invocation}@{rev}")),
                Some(if meta.contextual_has_outputs {
                    "contextual"
                } else {
                    "baseline"
                }),
                meta.has_image_inputs,
                leading,
                restrained,
            )
        } else {
            (None, None, false, Vec::new(), Vec::new())
        };
    if leading_drives.is_empty() && restrained_axes.is_empty() {
        let (dec_lead, dec_rest) = extract_decision_state_drives(&decision);
        leading_drives = dec_lead;
        restrained_axes = dec_rest;
    }

    let (maintenance, archive_maintenance) = extract_maintenance_fields(decision["maintenance"].take());
    let deferred_questions = if maintenance["kind"] == "defer" {
        neural::development::deferred_revisions(db, &invocation)?
    } else {
        Vec::new()
    };
    let judgment = decision["work"].take();
    let continuation = decision["continuation"].take();
    let next_model = decision["next_model"].take();
    let next_appraisal = decision["next_context"]["appraisal"].take();

    let mut map = serde_json::Map::new();
    map.insert("character_use".into(), Value::from(character_use));
    map.insert("basis".into(), Value::from(basis));
    map.insert("has_image_inputs".into(), Value::from(has_image_inputs));
    map.insert("has_archive_ops".into(), Value::from(has_archive_ops));
    map.insert("has_reply".into(), Value::from(has_reply));
    if let Some(excerpt) = reply_excerpt {
        map.insert("reply_excerpt".into(), Value::from(excerpt));
    }
    if !op_categories.is_empty() {
        map.insert(
            "op_categories".into(),
            Value::Array(op_categories.into_iter().map(Value::from).collect()),
        );
    }
    if !leading_drives.is_empty() {
        map.insert(
            "leading_drives".into(),
            Value::Array(leading_drives.into_iter().map(Value::from).collect()),
        );
    }
    if !restrained_axes.is_empty() {
        map.insert(
            "restrained_axes".into(),
            Value::Array(restrained_axes.into_iter().map(Value::from).collect()),
        );
    }
    map.insert("deferred_questions".into(), Value::Array(deferred_questions));
    map.insert("invocation".into(), Value::from(invocation));
    map.insert("actor".into(), Value::from(actor));
    map.insert("work".into(), Value::from(work));
    map.insert("accepted".into(), Value::from(accepted));
    map.insert("accepted_utc".into(), Value::from(accepted_utc));
    map.insert("order".into(), Value::from(order));
    map.insert("response".into(), Value::from(format!("object:{response}")));
    map.insert("request".into(), Value::from(format!("object:{request}")));
    map.insert("judgment".into(), judgment);
    map.insert("continuation".into(), continuation);
    map.insert("maintenance".into(), maintenance);
    map.insert("archive_maintenance".into(), archive_maintenance);
    map.insert("next_model".into(), next_model);
    map.insert("next_appraisal".into(), next_appraisal);
    map.insert("operations".into(), Value::Array(operations));
    Ok(Value::Object(map))
}

pub(super) fn load_decisions_chunk(
    db: &Connection,
    before_rowid: Option<i64>,
    limit: i64,
    known_decisions: &BTreeSet<String>,
    extra_seen: Option<&HashSet<String>>,
) -> neural::Result<(Vec<Value>, Option<i64>, bool)> {
    if before_rowid.is_some_and(|r| r <= 1) {
        return Ok((Vec::new(), before_rowid, false));
    }
    let cap = usize::try_from(limit.max(0)).unwrap_or(0);
    let mut decisions = Vec::with_capacity(cap);
    let mut min_rowid: Option<i64> = None;
    let mut has_more = false;
    let mut scanned = 0usize;

    let sql = if before_rowid.is_some() {
        "SELECT i.id,i.actor,i.work,i.response,i.snapshot,i.updated,i.rowid,
                strftime('%Y-%m-%d %H:%M:%S UTC',i.updated,'unixepoch'),
                ro.bytes,cu.revision,cu.digest,cuo.bytes
         FROM invocations i
         LEFT JOIN objects ro ON ro.digest=i.response
         LEFT JOIN heads cu ON cu.kind='character_use' AND cu.id=i.id
         LEFT JOIN objects cuo ON cuo.digest=cu.digest
         WHERE i.state='accepted' AND i.rowid<?1
         ORDER BY i.rowid DESC LIMIT ?2"
    } else {
        "SELECT i.id,i.actor,i.work,i.response,i.snapshot,i.updated,i.rowid,
                strftime('%Y-%m-%d %H:%M:%S UTC',i.updated,'unixepoch'),
                ro.bytes,cu.revision,cu.digest,cuo.bytes
         FROM invocations i
         LEFT JOIN objects ro ON ro.digest=i.response
         LEFT JOIN heads cu ON cu.kind='character_use' AND cu.id=i.id
         LEFT JOIN objects cuo ON cuo.digest=cu.digest
         WHERE i.state='accepted'
         ORDER BY i.rowid DESC LIMIT ?1"
    };
    let mut stmt = db.prepare_cached(sql)?;
    let mut rows = if let Some(before) = before_rowid {
        stmt.query(rusqlite::params![before, limit + 1])?
    } else {
        stmt.query(rusqlite::params![limit + 1])?
    };
    while let Some(r) = rows.next()? {
        if scanned >= cap {
            has_more = true;
            break;
        }
        scanned += 1;
        let invocation: String = r.get(0)?;
        let order: i64 = r.get(6)?;
        min_rowid = Some(min_rowid.map_or(order, |cur| cur.min(order)));
        if known_decisions.contains(&invocation)
            || extra_seen.is_some_and(|seen| seen.contains(&invocation))
        {
            continue;
        }
        decisions.push(project_decision_row(db, r, true)?);
    }
    decisions.reverse();
    Ok((decisions, min_rowid, has_more))
}

pub(super) fn load_decisions_live(
    db: &Connection,
    after_updated: i64,
    after_rowid: i64,
    known_decisions: &BTreeSet<String>,
) -> neural::Result<(Vec<Value>, i64, i64)> {
    let mut max_updated = after_updated;
    let mut max_rowid = after_rowid;
    let mut decisions = Vec::new();
    let mut stmt = db.prepare(
        "SELECT i.id,i.actor,i.work,i.response,i.snapshot,i.updated,i.rowid,
                strftime('%Y-%m-%d %H:%M:%S UTC',i.updated,'unixepoch'),
                ro.bytes,cu.revision,cu.digest,cuo.bytes
         FROM invocations i
         LEFT JOIN objects ro ON ro.digest=i.response
         LEFT JOIN heads cu ON cu.kind='character_use' AND cu.id=i.id
         LEFT JOIN objects cuo ON cuo.digest=cu.digest
         WHERE i.rowid IN (
             SELECT rowid FROM invocations WHERE state='accepted' AND updated>=?1
             UNION
             SELECT rowid FROM invocations WHERE state='accepted' AND rowid>?2
         )
         ORDER BY i.updated,i.rowid",
    )?;
    let mut rows = stmt.query(rusqlite::params![after_updated, after_rowid])?;
    while let Some(r) = rows.next()? {
        let invocation: String = r.get(0)?;
        let accepted: i64 = r.get(5)?;
        let order: i64 = r.get(6)?;
        max_updated = max_updated.max(accepted);
        max_rowid = max_rowid.max(order);
        if known_decisions.contains(&invocation) {
            continue;
        }
        decisions.push(project_decision_row(db, r, false)?);
    }
    Ok((decisions, max_updated, max_rowid))
}

pub(super) fn load_decisions_all_unknown(
    db: &Connection,
    known_decisions: &BTreeSet<String>,
) -> neural::Result<(Vec<Value>, i64, i64)> {
    let mut max_updated = 0_i64;
    let mut max_rowid = 0_i64;
    let mut decisions = Vec::new();
    let mut stmt = db.prepare(
        "SELECT i.id,i.actor,i.work,i.response,i.snapshot,i.updated,i.rowid,
                strftime('%Y-%m-%d %H:%M:%S UTC',i.updated,'unixepoch'),
                ro.bytes,cu.revision,cu.digest,cuo.bytes
         FROM invocations i
         LEFT JOIN objects ro ON ro.digest=i.response
         LEFT JOIN heads cu ON cu.kind='character_use' AND cu.id=i.id
         LEFT JOIN objects cuo ON cuo.digest=cu.digest
         WHERE i.state='accepted'
         ORDER BY i.updated DESC,i.rowid DESC
         LIMIT ?1",
    )?;
    let mut rows = stmt.query([MAX_ALL_UNKNOWN_DECISIONS])?;
    while let Some(r) = rows.next()? {
        let invocation: String = r.get(0)?;
        let accepted: i64 = r.get(5)?;
        let order: i64 = r.get(6)?;
        max_updated = max_updated.max(accepted);
        max_rowid = max_rowid.max(order);
        if known_decisions.contains(&invocation) {
            continue;
        }
        decisions.push(project_decision_row(db, r, false)?);
    }
    decisions.reverse();
    Ok((decisions, max_updated, max_rowid))
}

pub(super) fn load_active_calls(
    db: &Connection,
    cache: &mut SnapshotCache,
) -> neural::Result<(Vec<Value>, Vec<Value>)> {
    let mut q = db.prepare(
        "SELECT i.id,i.actor,i.work,i.state,i.created,i.updated,i.snapshot
        FROM invocations i
        WHERE i.state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched','uncertain')
        ORDER BY i.created,i.rowid",
    )?;
    let calls = q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut active = Vec::new();
    let mut uncertain_calls = Vec::new();
    let mut active_snap_keys: HashSet<(String, String)> = HashSet::with_capacity(calls.len());
    for (id, actor, work, state, created, updated, snapshot_digest) in calls {
        let key = (id.clone(), snapshot_digest.clone());
        if !cache.active_snap_meta.contains_key(&key) {
            let mut obj_stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
            let Some(bytes): Option<Vec<u8>> = obj_stmt
                .query_row([&snapshot_digest], |r| r.get::<_, Vec<u8>>(0))
                .optional()?
            else {
                continue;
            };
            let meta = serde_json::from_slice::<SnapPayloadMeta>(&bytes).unwrap_or_default();
            let base_stage = if meta.source_invocation_is_str {
                "assessment"
            } else if meta.context_recovery_is_obj {
                "context_recovery"
            } else if matches!(meta.model, ModelField::Str) {
                "ordinary"
            } else if matches!(meta.model, ModelField::Null) {
                "initialization"
            } else {
                "unknown"
            };
            let persona_revision = if meta.invocation.as_deref() == Some(id.as_str())
                && meta.actor.as_deref() == Some(actor.as_str())
                && meta.work.as_deref() == Some(work.as_str())
            {
                meta.persona_revision
            } else {
                None
            };
            if cache.active_snap_meta.len() >= MAX_ACTIVE_SNAP_META {
                cache
                    .active_snap_meta
                    .retain(|existing, _| active_snap_keys.contains(existing));
                if cache.active_snap_meta.len() >= MAX_ACTIVE_SNAP_META {
                    if let Some(evict) = cache.active_snap_meta.keys().next().cloned() {
                        cache.active_snap_meta.remove(&evict);
                    }
                }
            }
            cache.active_snap_meta.insert(
                key.clone(),
                CachedActiveSnapMeta {
                    base_stage: base_stage.to_owned(),
                    persona_revision,
                    prepared_selection: None,
                },
            );
        }
        active_snap_keys.insert(key.clone());
        let cached = cache.active_snap_meta.get_mut(&key).unwrap();
        let stage = if state.starts_with("probe_") {
            "assessment"
        } else {
            cached.base_stage.as_str()
        };
        let mut call = json!({
            "id": id,
            "actor": actor,
            "work": work,
            "state": state,
            "created": created,
            "updated": updated,
            "stage": stage,
        });
        // Never substitute the current persona settings or infer an assessment
        // arm's selection from its owner's latest ordinary decision.
        if let Some(rev) = cached.persona_revision {
            let selection = cached.prepared_selection.get_or_insert_with(|| {
                let reference = format!("persona:{actor}@{rev}");
                let person = read_exact_record(db, &reference).ok()?;
                if person.body["id"] != actor {
                    return None;
                }
                let provider = &person.body["provider"];
                Some(json!({
                    "source": reference,
                    "model": provider["model"],
                    "effort": provider["effort"],
                    "transport_profile": provider["evidence"]["transport_profile"],
                }))
            });
            if let Some(sel) = selection {
                call["prepared_selection"] = sel.clone();
            }
        }
        if call["state"] == "uncertain" {
            uncertain_calls.push(call);
            continue;
        }
        active.push(call);
    }
    if cache.active_snap_meta.len() > MAX_ACTIVE_SNAP_META {
        cache
            .active_snap_meta
            .retain(|existing, _| active_snap_keys.contains(existing));
        while cache.active_snap_meta.len() > MAX_ACTIVE_SNAP_META {
            if let Some(evict) = cache.active_snap_meta.keys().next().cloned() {
                cache.active_snap_meta.remove(&evict);
            } else {
                break;
            }
        }
    }
    Ok((active, uncertain_calls))
}

pub(super) fn load_active_effects(db: &Connection, _status: &Value) -> neural::Result<Vec<Value>> {
    let mut q = db.prepare(
        "SELECT o.id,o.actor,o.work,o.state,o.operation,o.ordinal,o.invocation,i.id,i.updated FROM outbox o
         LEFT JOIN invocations i ON i.id=o.invocation AND i.actor=o.actor AND i.work=o.work AND i.state='accepted'
         WHERE o.state IN ('pending','dispatched','uncertain') ORDER BY o.rowid",
    )?;
    let effects = q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut active_effects = Vec::new();
    for (id, actor, work, state, digest, ordinal, invocation, choice, accepted) in effects {
        let operation = read_verified_json(db, &digest)?;
        let tool = operation["tool"].as_str().unwrap_or("");
        let input = &operation["input"];
        let mut effect = json!({
            "id": id,
            "actor": actor,
            "work": work,
            "state": state,
            "tool": operation["tool"],
            "operation": format!("object:{digest}"),
            "ordinal": ordinal,
            "invocation": invocation,
        });
        if let Some(target) = extract_effect_target(tool, input) {
            effect["target"] = json!(target);
        }
        if let Some(arguments) = clip_arguments(input) {
            effect["arguments"] = json!(arguments);
        }
        if let Some(at) = accepted {
            effect["accepted_at"] = json!(at);
        }
        if tool == "command.local" {
            if let (Some(call), Some(at), Some(program)) =
                (choice, accepted, input["program"].as_str())
            {
                // This is the persona's accepted request. It may be queued behind
                // another effect; the decision time is not the process start time.
                effect["foreground"] = json!({
                    "decision": format!("experience:{call}@1"),
                    "accepted_at": at,
                    "program": program,
                    "directory": input["directory"].as_str().unwrap_or("scratch"),
                    "timeout_seconds": input["timeout_seconds"],
                });
            }
        }
        active_effects.push(effect);
    }
    Ok(active_effects)
}

fn matched_replay_projection(db: &Connection, value: &Value) -> Option<u64> {
    if let Some(proj) = value["replay_projection"].as_u64() {
        return Some(proj);
    }
    let digest = value.as_str()?.strip_prefix("object:")?;
    read_verified_json(db, digest)
        .ok()
        .and_then(|shared| shared["replay_projection"].as_u64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_version_is_globally_monotonic_across_cache_reopens() {
        let mut first_cache = SnapshotCache {
            assets_version: next_assets_version(),
            ..Default::default()
        };
        let v1 = first_cache.assets_version;
        first_cache.assets_version = next_assets_version();
        let v2 = first_cache.assets_version;

        // Reopening a workspace allocates a fresh SnapshotCache::default(); the next
        // version must still exceed every earlier value to prevent stale egui cache hits.
        let reopened_cache = SnapshotCache {
            assets_version: next_assets_version(),
            ..Default::default()
        };
        let v3 = reopened_cache.assets_version;

        assert!(v1 > 0);
        assert!(v1 < v2);
        assert!(v2 < v3);
    }

    fn setup_minimal_store_db() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory sqlite");
        db.execute_batch(
            "CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE TABLE heads(kind TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL, digest TEXT NOT NULL REFERENCES objects(digest), PRIMARY KEY(kind, id));
             CREATE TABLE versions(kind TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL, digest TEXT NOT NULL REFERENCES objects(digest), invocation TEXT, created INTEGER NOT NULL, PRIMARY KEY(kind, id, revision));
             CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, work TEXT NOT NULL, actor TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, digest TEXT NOT NULL REFERENCES objects(digest), invocation TEXT, created INTEGER NOT NULL);",
        )
        .expect("create minimal tables");
        db
    }

    fn insert_adoption_head(db: &Connection, owner: &str, epoch: u64, body: Value) {
        let bytes = serde_json::to_vec(&body).expect("serialize adoption");
        let digest = ai_personas::store::sha256_bytes(&bytes);
        db.execute(
            "INSERT OR IGNORE INTO objects(digest, media, bytes) VALUES(?1, 'application/json', ?2)",
            rusqlite::params![digest, bytes],
        )
        .expect("insert adoption object");
        let id = neural::adoption::id_for(owner, epoch);
        db.execute(
            "INSERT OR REPLACE INTO heads(kind, id, revision, digest) VALUES('adoption', ?1, 1, ?2)",
            rusqlite::params![id, digest],
        )
        .expect("insert adoption head");
    }

    fn sample_model_pkg(persona: &str, predecessor: Option<&str>, intent: &str) -> ModelPackage {
        ModelPackage {
            version: 1,
            persona: persona.to_owned(),
            contract: standard_contract().digest().expect("contract digest"),
            predecessor: predecessor.map(str::to_owned),
            hidden_units: 0,
            parameters: Vec::new(),
            intent: intent.to_owned(),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn post_rollback_previous_resolves_preceding_epoch_not_package_predecessor() {
        let db = setup_minimal_store_db();
        let e1 = sample_model_pkg("ada", None, "epoch 1");
        let d1 = e1.digest().expect("d1");
        let e2 = sample_model_pkg("ada", Some(&d1), "epoch 2");
        let d2 = e2.digest().expect("d2");
        let e3 = sample_model_pkg("ada", Some(&d2), "epoch 3");
        let d3 = e3.digest().expect("d3");

        // Rollback E3 -> E4 restoring E2 (whose model.predecessor is d1, NOT d3!).
        insert_adoption_head(
            &db,
            "ada",
            4,
            json!({
                "owner": "ada",
                "epoch": 4,
                "transition": "rollback",
                "wrapper_digest": d2,
                "prior_wrapper_digest": d3,
                "restored_from_epoch": 2
            }),
        );
        let prev_after_e4 = resolve_previous_epoch_digest(&db, "ada", 4, &e2);
        assert_eq!(prev_after_e4.as_deref(), Some(d3.as_str()));
        assert_ne!(prev_after_e4.as_deref(), Some(d1.as_str()));

        // Rollback E2 -> E3 restoring E1 (whose model.predecessor is None!).
        let db2 = setup_minimal_store_db();
        let ev_body = json!({"epoch": 2, "model": d2});
        let ev_bytes = serde_json::to_vec(&ev_body).expect("serialize event");
        let ev_digest = ai_personas::store::sha256_bytes(&ev_bytes);
        db2.execute(
            "INSERT INTO objects(digest, media, bytes) VALUES(?1, 'application/json', ?2)",
            rusqlite::params![ev_digest, ev_bytes],
        )
        .expect("insert event obj");
        db2.execute(
            "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
             VALUES('w1', 'ada', 'ada', 'model_changed', ?1, 'call-2', 100)",
            rusqlite::params![ev_digest],
        )
        .expect("insert model_changed event");
        let prev_after_e3_to_e1 = resolve_previous_epoch_digest(&db2, "ada", 3, &e1);
        assert_eq!(prev_after_e3_to_e1.as_deref(), Some(d2.as_str()));
    }

    #[test]
    fn extract_maintenance_fields_never_inverts_character_maintenance_into_archive() {
        let (char_m, arch_m) = extract_maintenance_fields(json!({
            "kind": "change",
            "reason": "Tuning character weights"
        }));
        assert_eq!(char_m["kind"], "change");
        assert!(arch_m.is_null());

        let (char_defer, arch_defer) = extract_maintenance_fields(json!({
            "kind": "defer",
            "reason": "Need more evidence"
        }));
        assert_eq!(char_defer["kind"], "defer");
        assert!(arch_defer.is_null());

        let (char_det, arch_det) = extract_maintenance_fields(json!({
            "kind": "detailed",
            "character": {"kind": "no_change", "reason": "Steady"},
            "archive": {"kind": "change", "reason": "Updated archive index"}
        }));
        assert_eq!(char_det["kind"], "no_change");
        assert_eq!(arch_det["kind"], "change");
    }

    #[test]
    fn extract_character_use_drives_preserves_historical_top_drives() {
        let payload = serde_json::to_vec(&json!({
            "character_state": {
                "dominant_poles": [
                    {"axis": "verification", "value": 0.72},
                    {"axis": "clarification", "value": 0.55},
                    {"axis": "warmth", "value": 0.41},
                    {"axis": "detail", "value": 0.25}
                ],
                "restrained_poles": [
                    {"axis": "challenge", "value": -0.60}
                ]
            }
        }))
        .expect("serialize character_use");
        let (lead, rest) = extract_character_use_drives(&payload);
        assert_eq!(lead, vec!["verification", "clarification", "warmth"]);
        assert_eq!(rest, vec!["challenge"]);
    }
}
