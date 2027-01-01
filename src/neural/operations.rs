//! Atomic adoption and internal effects. External effects are durable outbox
//! entries; their results are never assumed while accepting a decision.
pub(super) mod capture;
pub(super) mod outcome;
use super::{
    adoption::{self, AdoptionRecord, AdoptionStatus, AdoptionTransition},
    context::{self, Snapshot},
    failure, id, now,
    protocol::*,
    store::{self, Reference, Store},
    tools, tray, Result,
};
use crate::persona_model::{Appraisal, FeatureContract, ModelPackage};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Typed adoption error returned when a concurrent operator event arrived
/// mid-flight while the persona was deciding to stop, allowing the runner to
/// cancel the invocation cleanly without a rejection penalty.
#[derive(Debug)]
pub(super) struct ConcurrentOperatorEvent(pub String);

impl std::fmt::Display for ConcurrentOperatorEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConcurrentOperatorEvent {}

/// Typed adoption error returned when a concurrent conflicting delivery arrived
/// mid-flight after the snapshot was prepared, allowing the runner to cancel
/// and re-prepare cleanly without a rejection penalty.
#[derive(Debug)]
pub(super) struct ConcurrentDeliveryConflict(pub String);

impl std::fmt::Display for ConcurrentDeliveryConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConcurrentDeliveryConflict {}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T> {
    Ok(serde_json::from_value(value.clone())?)
}

fn is_lowercase_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// If `raw` is a truncated `object:<hex>` prefix (`12 <= hex.len() < 64`, all
/// lowercase ASCII hex) and **exactly one** distinct full `object:<64-hex>`
/// handle in `supplied_references` starts with `raw`, return that canonical
/// 64-hex handle.
fn canonicalize_object_prefix<'a>(
    raw: &str,
    supplied_references: &'a [String],
) -> Option<&'a str> {
    let hex = raw.strip_prefix("object:")?;
    if !(12..64).contains(&hex.len()) || !is_lowercase_hex(hex) {
        return None;
    }
    let mut matched: Option<&'a str> = None;
    for cand in supplied_references {
        let Some(cand_hex) = cand.strip_prefix("object:") else {
            continue;
        };
        if cand_hex.len() == 64 && is_lowercase_hex(cand_hex) && cand_hex.starts_with(hex) {
            match matched {
                None => matched = Some(cand.as_str()),
                Some(prev) if prev == cand.as_str() => {}
                Some(_) => return None,
            }
        }
    }
    matched
}

fn closest_supplied_object_hint(raw: &str, supplied_references: &[String]) -> String {
    let Some(hex) = raw.strip_prefix("object:") else {
        return String::new();
    };
    if hex.len() < 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return String::new();
    }
    let hex_lower = hex.to_ascii_lowercase();
    let mut unique_objects: BTreeSet<&str> = BTreeSet::new();
    for cand in supplied_references {
        if let Some(ch) = cand.strip_prefix("object:") {
            if ch.len() == 64 && is_lowercase_hex(ch) {
                unique_objects.insert(cand.as_str());
            }
        }
    }
    if unique_objects.is_empty() || unique_objects.contains(raw) {
        return String::new();
    }
    if hex_lower.len() < 64 {
        let prefix_matches: Vec<&str> = unique_objects
            .iter()
            .copied()
            .filter(|cand| cand[7..].starts_with(&hex_lower))
            .collect();
        if prefix_matches.len() > 1 {
            let sample: Vec<&str> = prefix_matches.iter().take(3).copied().collect();
            return format!(
                " Multiple supplied objects share prefix {raw:?}: {}; copy the exact 64-hex handle verbatim.",
                sample.join(", ")
            );
        }
    }
    let mut best: Option<(usize, &str)> = None;
    let mut tied = false;
    let hb = hex_lower.as_bytes();
    for &cand in &unique_objects {
        let cb = &cand.as_bytes()[7..];
        let pref = hb.iter().zip(cb.iter()).take_while(|(a, b)| a == b).count();
        let suff = hb
            .iter()
            .rev()
            .zip(cb.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let score = pref.saturating_add(suff).min(hb.len().min(cb.len()));
        if pref < 8 && score < 16 {
            continue;
        }
        match best {
            None => {
                best = Some((score, cand));
                tied = false;
            }
            Some((best_score, _)) if score > best_score => {
                best = Some((score, cand));
                tied = false;
            }
            Some((best_score, _)) if score == best_score => {
                tied = true;
            }
            _ => {}
        }
    }
    if let Some((_, cand)) = best.filter(|_| !tied) {
        format!(" Closest supplied object handle: {cand:?}.")
    } else {
        String::new()
    }
}

pub(super) fn closest_object_hint(
    db: &Connection,
    actor: Option<&str>,
    raw: &str,
    supplied_references: &[String],
) -> String {
    let Some(hex) = raw.strip_prefix("object:") else {
        return String::new();
    };
    if hex.len() < 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return String::new();
    }
    if super::is_sha256_hex(hex) {
        let exact_exists = db
            .prepare_cached("SELECT 1 FROM objects WHERE digest = ?1")
            .and_then(|mut stmt| stmt.exists([hex]))
            .unwrap_or(false);
        if exact_exists {
            return String::new();
        }
    }
    let supplied_hint = closest_supplied_object_hint(raw, supplied_references);
    if !supplied_hint.is_empty() {
        return supplied_hint;
    }
    let Some(actor) = actor else {
        return String::new();
    };
    let hex_lower = hex.to_ascii_lowercase();
    let prefix = &hex_lower[..8];
    let upper = format!("{prefix}g");
    let digests: Vec<String> = match db
        .prepare_cached(
            "SELECT digest FROM objects WHERE digest >= ?1 AND digest < ?2 AND media != 'application/vnd.ap.snap-field+json' LIMIT 16",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![prefix, upper], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        }) {
        Ok(rows) => rows,
        Err(_) => return String::new(),
    };
    let hb = hex_lower.as_bytes();
    let mut best: Option<(usize, String)> = None;
    let mut tied = false;
    for d in digests {
        if !super::is_sha256_hex(&d) {
            continue;
        }
        let cand = format!("object:{d}");
        if cand == raw {
            continue;
        }
        if context::read_scope::object(db, Some(actor), &d, &cand).is_err() {
            continue;
        }
        let cb = d.as_bytes();
        let pref = hb.iter().zip(cb.iter()).take_while(|(a, b)| a == b).count();
        let suff = hb
            .iter()
            .rev()
            .zip(cb.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let score = pref.saturating_add(suff).min(hb.len().min(64));
        if !(pref >= 8 && ((hb.len() < 24 && pref >= 12) || score >= 20)) {
            continue;
        }
        match &best {
            None => {
                best = Some((score, cand));
                tied = false;
            }
            Some((best_score, _)) if score > *best_score => {
                best = Some((score, cand));
                tied = false;
            }
            Some((best_score, _)) if score == *best_score => {
                tied = true;
            }
            _ => {}
        }
    }
    if let Some((_, cand)) = best.filter(|_| !tied) {
        format!(" Closest retained object handle: {cand:?}.")
    } else {
        String::new()
    }
}

pub fn check_references(db: &Connection, refs: &[String]) -> Result<()> {
    check_references_with_supplied(db, None, refs, &[])
}

fn reference_unavailable_error(reference: &str) -> super::Error {
    failure(format!(
        "Reference {reference} is unavailable in this persona's read scope. Ask its author to share the exact record or the needed material explicitly."
    ))
}

fn check_reference_in_scope(db: &Connection, actor: Option<&str>, r: &str) -> Result<()> {
    if actor.is_none() {
        return context::reference_exists(db, r);
    }
    if r.starts_with("package_review:") {
        return super::package_review::check_reference(db, r);
    }
    if r.starts_with("experience:") {
        return if super::experience::exists(db, actor, r)? {
            Ok(())
        } else {
            Err(reference_unavailable_error(r))
        };
    }
    if let Some(digest) = r.strip_prefix("object:") {
        context::read_scope::object(db, actor, digest, r)?;
        let mut stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
        if !stmt.exists([digest])? {
            return Err(reference_unavailable_error(r));
        }
        return Ok(());
    }
    context::read_scope::lookup(db, actor, r)?;
    let record = store::exact(db, r)?;
    if record.reference.handle() != *r {
        return Err(failure(
            "Use the canonical exact reference handle returned by the workspace",
        ));
    }
    context::read_scope::record(db, actor, &record)?;
    Ok(())
}

pub(super) fn check_references_with_supplied(
    db: &Connection,
    actor: Option<&str>,
    refs: &[String],
    supplied_references: &[String],
) -> Result<()> {
    for r in refs {
        check_reference_in_scope(db, actor, r).map_err(|error| {
            let persona_rev_hint = r
                .strip_prefix("persona:")
                .and_then(|rest| rest.rsplit_once('@'))
                .filter(|(pid, rev)| {
                    actor.is_none_or(|a| a == *pid) && rev.parse::<i64>().is_ok_and(|n| n > 1)
                })
                .map(|(pid, _)| {
                    let latest_rev: Option<i64> = db
                        .query_row(
                            "SELECT MAX(revision) FROM versions WHERE kind = 'persona' AND id = ?1",
                            [pid],
                            |row| row.get(0),
                        )
                        .ok()
                        .flatten();
                    match latest_rev {
                        Some(max_rev) if max_rev > 1 => format!(
                            " Note: \"persona:{pid}@{max_rev}\" is the latest character record (revisions 1..={max_rev} exist); for a peer's activity revision use \"participation:<work>/{pid}@<rev>\"."
                        ),
                        Some(1) => format!(
                            " Note: \"persona:{pid}@1\" is the only character record revision; for a peer's activity revision use \"participation:<work>/{pid}@<rev>\"."
                        ),
                        _ => format!(
                            " Note: no character record exists for persona {pid:?}; for a peer's activity revision use \"participation:<work>/{pid}@<rev>\"."
                        ),
                    }
                })
                .unwrap_or_default();
            let sha_len_hint = r
                .strip_prefix("object:")
                .filter(|hex| hex.len() != 64 && hex.len() >= 12 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|hex| {
                    format!(
                        " Note: object digests are always exactly 64 hex characters (got {}); copy the exact 64-hex object:<sha256> verbatim without dropping characters.",
                        hex.len()
                    )
                })
                .unwrap_or_default();
            let closest_obj_hint = closest_object_hint(db, actor, r, supplied_references);
            failure(format!(
                "Invalid exact reference {r:?}: {error}.{persona_rev_hint}{sha_len_hint}{closest_obj_hint} Put ONLY exact retained handles (e.g. \"persona:<id>@1\", \"experience:event-<seq>@1\", \"asset:asset-<12-hex>@<rev>\", or \"object:<sha256>\") or [] — never prose sentences or JSON paths."
            ))
        })?;
    }
    Ok(())
}
pub(super) fn check_shared_evidence(db:&Connection, actor:Option<&str>, references:&[String])->Result<()>{
    for reference in references {
        if let Some(digest) = reference.strip_prefix("object:") {
            context::read_scope::object(db, actor, digest, reference)?;
            let mut stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
            if !stmt.exists([digest])? {
                return Err(failure(format!("Missing retained object: object:{digest}")));
            }
        } else if reference.starts_with("experience:") {
            if !super::experience::exists(db, actor, reference)? {
                return Err(failure(format!(
                    "Experience {reference} is unavailable in this read scope. Use experience.search or history.search to discover an accessible handle, or ask a peer to share the relevant evidence."
                )));
            }
        } else if reference.starts_with("package_review:") {
            super::package_review::check_reference(db, reference)?;
        } else {
            context::read_scope::lookup(db, actor, reference)?;
            let record = store::exact(db, reference).map_err(|error| {
                if let Some(hint) = object_as_asset_handle_hint(db, reference, false) {
                    failure(format!("{error} {hint}"))
                } else if let Some(hint) = invented_asset_handle_hint(reference, &[]) {
                    failure(format!("{error} {hint}"))
                } else {
                    error
                }
            })?;
            if record.reference.handle() != *reference {
                return Err(failure(
                    "Use the canonical exact reference handle returned by the workspace",
                ));
            }
            context::read_scope::record(db, actor, &record)?;
        }
    }
    Ok(())
}
pub(super) fn check_appraisal(db: &Connection, a: &Appraisal) -> Result<()> {
    check_appraisal_with_supplied(db, None, a, &[])
}

fn check_appraisal_with_supplied(
    db: &Connection,
    actor: Option<&str>,
    a: &Appraisal,
    supplied_references: &[String],
) -> Result<()> {
    a.validate(&FeatureContract::standard()).map_err(failure)?;
    for f in a.features.values() {
        check_references_with_supplied(db, actor, &f.evidence, supplied_references)?;
    }
    Ok(())
}

pub(super) fn check_appraisal_input(db: &Connection, snapshot: &Snapshot, appraisal: &Appraisal) -> Result<()> {
    check_appraisal_with_supplied(
        db,
        Some(snapshot.actor.as_str()),
        appraisal,
        &snapshot.supplied_references,
    )?;
    let mut known = appraisal.features.values().filter(|feature| feature.value.is_some()).peekable();
    if known.peek().is_none() {
        return Err(failure("Choose baseline when all situational features are unknown"));
    }
    for feature in known {
        if feature.evidence.is_empty() || feature.evidence.iter().any(|r| !snapshot.supplied_references.contains(r)) {
            return Err(failure("Link each known appraisal value to an exact reference supplied to this decision, such as work.reference or a received experience"));
        }
        for event in feature.evidence.iter().filter(|r| r.starts_with("experience:")) {
            super::development::observed_experience(db, snapshot, event)?;
        }
        if feature.evidence.iter().any(|r|
            r.starts_with("development:") && !super::development::observed(snapshot, r)) {
            return Err(failure("Select the exact development record for a full read before referencing it in an appraisal."));
        }
    }
    Ok(())
}

pub(super) fn evaluate_appraisal(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &Persona,
    part: &mut Participation,
    appraisal: &Appraisal,
) -> Result<Value> {
    check_appraisal_input(db, snapshot, appraisal)?;
    record_appraisal(db, persona, part, appraisal)
}

/// Record only the chosen common appraisal. Call after validating an ordinary
/// evaluation or a full before-action comparison, never for a hypothetical route.
pub(super) fn record_appraisal(db: &Connection, persona: &Persona, part: &mut Participation, appraisal: &Appraisal) -> Result<Value> {
    let evaluation = context::model(db, persona)?
        .evaluate(&FeatureContract::standard(), appraisal)
        .map_err(failure)?;
    let digest = store::put(db, &evaluation)?;
    part.last_evaluation = Some(format!("object:{digest}"));
    Ok(json!({"evaluation":part.last_evaluation,"result":evaluation,"available_for_next_decision":true}))
}

pub(super) fn delivery_body(declared: &tools::Deliver, snapshot: &Snapshot) -> Result<Value> {
    let mut body = serde_json::to_value(declared)?;
    if declared.outcomes.is_empty() {
        if let Some(map) = body.as_object_mut() {
            map.remove("outcomes");
        }
    }
    body["work"] = json!(snapshot.work);
    body["mandate"] = snapshot.data["work"]["reference"].clone();
    body["owner"] = json!(snapshot.actor);
    body["user_accepted"] = json!(false);
    Ok(body)
}

fn looks_like_workspace_path(reference: &str) -> bool {
    let trimmed = reference.trim();
    !trimmed.is_empty()
        && !trimmed.contains(':')
        && !trimmed.contains('@')
        && !trimmed.starts_with('$')
}

fn workspace_path_asset_hint(reference: &str) -> String {
    format!(
        "Invalid asset reference {reference:?}: reference requires kind:id@revision (cannot pass a workspace file path directly where an asset:<id>@<rev> handle is required). To publish and deliver text in one turn, chain asset.save(id:\"a1\", path:..., text:..., cues:[...]) -> result.deliver(artifacts:[\"$a1\"], ...). To deliver a host workspace file, wait for workspace.write's receipt (object:<sha256>) on the next turn and call asset.register, or call asset.import(id:\"imp1\", host_path:{reference:?}, path:...) and deliver its returned asset:<id>@1 handle on the next turn."
    )
}

/// Detect a mangled `asset:<64hex>@<rev>` handle where `<64hex>` actually exists
/// in `objects`, explaining `object:<sha256>` vs `base: null` / `asset.register`.
fn object_as_asset_handle_hint(db: &Connection, reference: &str, for_base: bool) -> Option<String> {
    let rest = reference.trim().strip_prefix("asset:")?;
    let (digest, _rev) = rest.rsplit_once('@')?;
    if !super::is_sha256_hex(digest) {
        return None;
    }
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE digest = ?1)",
            [digest],
            |r| r.get(0),
        )
        .ok()?;
    if !exists {
        return None;
    }
    if for_base {
        Some(format!(
            "{reference:?} wraps raw byte digest {digest} as an asset handle, which does not exist in the asset library. That SHA-256 exists as raw byte object \"object:{digest}\": pass base: null to create a new asset, or call asset.register(reference:\"object:{digest}\", base:null, ...) to register those retained bytes."
        ))
    } else {
        Some(format!(
            "{reference:?} wraps raw byte digest {digest} as an asset handle, which does not exist in the asset library. That SHA-256 exists as raw byte object \"object:{digest}\": use \"object:{digest}\" directly for evidence, or register it via asset.register(id:\"a1\", reference:\"object:{digest}\", base:null, path:..., cues:[...]) to obtain a real asset:<id>@1 handle."
        ))
    }
}

fn invented_asset_handle_hint(reference: &str, aliasable_op_ids: &[&str]) -> Option<String> {
    let rest = reference.trim().strip_prefix("asset:")?;
    let (slug, rev_str) = rest.rsplit_once('@')?;
    if slug.is_empty() || rev_str.is_empty() || !rev_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if aliasable_op_ids.is_empty() {
        return Some(format!(
            "Do not invent \"asset:{slug}@{rev_str}\"; save a real deliverable in this turn with asset.save(id:\"a1\", path:\"reports/...\", base:null, text:..., cues:[...]) -> \"$a1\", register raw bytes with asset.register(reference:\"object:<sha256>\", ...), or import a disk file with asset.import."
        ));
    }
    let op_id = slug.strip_prefix("asset-").unwrap_or(slug);
    if !op_id.is_empty() && aliasable_op_ids.contains(&op_id) {
        return Some(format!(
            "To reference the asset saved in this turn by operation {op_id:?}, use \"${op_id}\" instead of inventing \"asset:{slug}@{rev_str}\"."
        ));
    }
    if aliasable_op_ids.contains(&slug) {
        return Some(format!(
            "To reference the asset saved in this turn by operation {slug:?}, use \"${slug}\" instead of inventing \"asset:{slug}@{rev_str}\"."
        ));
    }
    let available: Vec<String> = aliasable_op_ids.iter().map(|id| format!("${id}")).collect();
    Some(format!(
        "Do not invent \"asset:{slug}@{rev_str}\"; available same-turn aliasable operation IDs in this decision are {} (or pass an exact existing asset:asset-<12-hex>@<rev> handle).",
        available.join(", ")
    ))
}

fn check_delivery_evidence(
    db: &Connection,
    actor: Option<&str>,
    refs: &[String],
    aliasable_op_ids: &[&str],
    supplied_references: &[String],
) -> Result<()> {
    for r in refs {
        if looks_like_workspace_path(r) {
            return Err(failure(format!(
                "Invalid exact reference {r}: reference requires kind:id@revision (result.deliver.evidence requires retained handles such as experience:event-<seq>@1, asset:<id>@<rev>, or object:<sha256>, or [] when none — never a raw workspace file path). To publish and deliver text in one turn, chain asset.save(id:\"a1\", path:..., text:..., cues:[...]) -> result.deliver(artifacts:[\"$a1\"], ...); for an existing workspace file on disk, use asset.import(host_path:{r:?}, path:...) or register the object:<sha256> returned by workspace.write/workspace.open on the next turn."
            )));
        }
        if let Err(error) =
            check_references_with_supplied(db, actor, std::slice::from_ref(r), supplied_references)
        {
            if let Some(hint) = object_as_asset_handle_hint(db, r, false) {
                return Err(failure(format!("{error} {hint}")));
            }
            if let Some(hint) = invented_asset_handle_hint(r, aliasable_op_ids) {
                return Err(failure(format!("{error} {hint}")));
            }
            return Err(error);
        }
    }
    Ok(())
}

/// A delivery is a coherent file tree. Keep different deliveries separate, but
/// preserve relative references among files within one delivered package.
pub fn package_paths(
    db: &Connection,
    references: &[String],
) -> Result<BTreeMap<std::path::PathBuf, String>> {
    package_paths_with_aliases(db, references, &[])
}

fn package_paths_with_aliases(
    db: &Connection,
    references: &[String],
    aliasable_op_ids: &[&str],
) -> Result<BTreeMap<std::path::PathBuf, String>> {
    use std::path::PathBuf;
    let mut paths = BTreeMap::<PathBuf, String>::new();
    for reference in references {
        let asset = store::exact(db, reference).map_err(|error| {
            if looks_like_workspace_path(reference) {
                failure(workspace_path_asset_hint(reference))
            } else if reference.trim().starts_with("object:") {
                failure(format!(
                    "Invalid asset reference {reference:?}: reference requires an exact revision — object:<sha256> is a raw byte object, not a registered asset:<id>@<rev> handle. Register it via asset.register(id:\"a1\", reference:{reference:?}, path:..., cues:[...]) BEFORE result.deliver(artifacts:[\"$a1\"], ...)."
                ))
            } else if let Some(hint) = object_as_asset_handle_hint(db, reference, false) {
                failure(format!("{error} {hint}"))
            } else if let Some(hint) = invented_asset_handle_hint(reference, aliasable_op_ids) {
                failure(format!("{error} {hint}"))
            } else {
                error
            }
        })?;
        if asset.reference.kind != "asset" || asset.reference.handle() != *reference {
            return Err(failure("delivery artifacts must be exact retained assets"));
        }
        if asset.body["retired"].as_bool() == Some(true) {
            return Err(failure(format!(
                "Cannot deliver retired asset {reference}; select an active revision or unretire it first"
            )));
        }
        let path = asset.body["path"]
            .as_str()
            .ok_or_else(|| failure("asset has no logical path"))?;
        if !crate::library_folders::portable_path(path) {
            return Err(failure(format!(
                "Organize {reference} under a portable relative file path before delivery: {path}"
            )));
        }
        let path = PathBuf::from(path);
        for (existing, old_reference) in &paths {
            if (&path == existing && reference != old_reference)
                || (&path != existing
                    && (path.starts_with(existing) || existing.starts_with(&path)))
            {
                return Err(failure(format!(
                    "Conflicting delivery paths {} and {}; choose coherent asset versions/paths",
                    path.display(),
                    existing.display()
                )));
            }
        }
        paths.insert(path, reference.clone());
    }
    Ok(paths)
}
pub(super) const RESOLVABLE_OBJECT_KEYS: &[&str] = &[
    "reference",
    "references",
    "companions",
    "sources",
    "context_sources",
    "base",
    "artifacts",
    "review",
    "reviews",
    "inputs",
    "review_inputs",
    "delivery",
    "deliveries",
    "from_edition",
    "evidence",
    "development",
    "candidate",
    "agreement",
    "previous",
    "outcome",
    "outcomes",
    "offer",
    "adapted_from",
    "reply_to",
    "program",
    "request",
    "source",
];

fn resolve_value(
    value: &mut Value,
    aliases: &BTreeMap<String, String>,
    missing: &dyn Fn(&str) -> String,
) -> Result<()> {
    match value {
        Value::String(s) if s.starts_with('$') => {
            *s = aliases
                .get(&s[1..])
                .ok_or_else(|| failure(missing(s.as_str())))?
                .clone();
        }
        Value::Array(a) => {
            for v in a {
                resolve_value(v, aliases, missing)?;
            }
        }
        Value::Object(m) => {
            for (key, v) in m.iter_mut() {
                if key == "parameters" { continue; }
                if RESOLVABLE_OBJECT_KEYS.contains(&key.as_str()) || v.is_object() {
                    resolve_value(v, aliases, missing)?;
                } else if let Value::Array(items) = v {
                    for item in items.iter_mut().filter(|item| item.is_object()) {
                        resolve_value(item, aliases, missing)?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_value_alias_refs(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(s) if s.starts_with('$') && s.len() > 1 => {
            out.insert(s[1..].to_owned());
        }
        Value::Array(a) => {
            for v in a {
                collect_value_alias_refs(v, out);
            }
        }
        Value::Object(m) => {
            for (key, v) in m {
                if key == "parameters" {
                    continue;
                }
                if RESOLVABLE_OBJECT_KEYS.contains(&key.as_str()) || v.is_object() {
                    collect_value_alias_refs(v, out);
                } else if let Value::Array(items) = v {
                    for item in items.iter().filter(|item| item.is_object()) {
                        collect_value_alias_refs(item, out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_operation_alias_refs(op: &Operation) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    if matches!(op.tool.as_str(), "command.run" | "command.local") {
        if let Some(delivery) = op.input.get("receiving").and_then(|s| s.get("delivery")) {
            collect_value_alias_refs(delivery, &mut refs);
        }
        if let Some(files) = op.input.get("files").and_then(Value::as_object) {
            for reference in files.values() {
                collect_value_alias_refs(reference, &mut refs);
            }
        }
        if let Some(stdin) = op.input.get("stdin") {
            collect_value_alias_refs(stdin, &mut refs);
        }
    } else if op.tool == "command.install" {
        if let Some(source) = op.input.get("source") {
            collect_value_alias_refs(source, &mut refs);
        }
    } else {
        collect_value_alias_refs(&op.input, &mut refs);
    }
    refs
}

fn can_bind_same_turn_alias(op: &Operation) -> bool {
    returns_alias(&op.tool)
}

/// Stable topological ordering over same-turn `$id` dependencies between
/// internal alias-producing operations. Uses Kahn's algorithm with a min-heap
/// on original ordinal so responses with no forward dependencies execute in
/// exact `0..n` order, while reversed chains (e.g. `[result.deliver($a1),
/// asset.save(a1)]`) automatically execute producer-first (`[1, 0]`).
fn order_operations_for_aliases(operations: &[Operation]) -> Result<Vec<usize>> {
    let n = operations.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }
    let mut id_to_index = BTreeMap::new();
    for (idx, op) in operations.iter().enumerate() {
        id_to_index.insert(op.id.as_str(), idx);
    }
    let first_leave_idx = operations.iter().position(|op| op.tool == "work.leave");
    let mut adj = vec![Vec::<usize>::new(); n];
    let mut indegree = vec![0usize; n];
    for (consumer_idx, op) in operations.iter().enumerate() {
        for ref_name in collect_operation_alias_refs(op) {
            let Some(&producer_idx) = id_to_index.get(ref_name.as_str()) else {
                continue;
            };
            if producer_idx == consumer_idx {
                continue;
            }
            if !can_bind_same_turn_alias(&operations[producer_idx]) {
                continue;
            }
            if first_leave_idx
                .is_some_and(|leave_idx| producer_idx > leave_idx && consumer_idx <= leave_idx)
            {
                continue;
            }
            adj[producer_idx].push(consumer_idx);
            indegree[consumer_idx] += 1;
        }
    }
    let mut heap = BinaryHeap::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(idx));
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(Reverse(idx)) = heap.pop() {
        order.push(idx);
        for &next in &adj[idx] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                heap.push(Reverse(next));
            }
        }
    }
    if order.len() != n {
        let cyclic_ids: Vec<&str> = operations
            .iter()
            .enumerate()
            .filter(|(idx, _)| indegree[*idx] > 0)
            .map(|(_, op)| op.id.as_str())
            .collect();
        return Err(failure(format!(
            "Cyclic same-turn $id dependency among operations: {} (break the cycle so each $id references a producer that does not depend back on it)",
            serde_json::to_string(&cyclic_ids)?
        )));
    }
    Ok(order)
}
fn resolve(value: &mut Value, aliases: &BTreeMap<String, String>) -> Result<()> {
    resolve_value(value, aliases, &|s| {
        format!("unavailable local reference {s}; use the ID of an earlier operation that returned a reusable reference")
    })
}
fn unavailable_alias_diagnostic(
    raw_ref: &str,
    aliases: &BTreeMap<String, String>,
    operations: &[Operation],
    current_ordinal: Option<usize>,
) -> String {
    let id = &raw_ref[1..];
    let Some((target_ordinal, target_op)) = operations
        .iter()
        .enumerate()
        .find(|(_, op)| op.id == id)
    else {
        let mut msg = format!(
            "unavailable local reference {raw_ref}: no operation with ID {id:?} exists in this decision; use the ID of an earlier alias-returning internal operation (such as asset.save, asset.register, or work.outcome)"
        );
        if matches!(id, "op_id" | "operation_id" | "<op_id>" | "<your_op_id>") {
            msg.push_str(&format!(
                ". Note: {raw_ref:?} is a documentation placeholder, not a literal operation ID — substitute $<id> using the exact \"id\" of an earlier operation in this decision"
            ));
        }
        let available: Vec<String> = aliases.keys().map(|k| format!("${k}")).collect();
        if !available.is_empty() {
            let list = serde_json::to_string(&available).unwrap_or_else(|_| format!("{available:?}"));
            msg.push_str(&format!(
                ". Available earlier aliasable operation IDs in this decision: {list}"
            ));
        } else {
            msg.push_str(
                ". No earlier operation in this decision bound a same-turn $id alias (only internal writes such as asset.save / asset.register bind $id in-turn; external workspace.write / workspace.edit execute after adoption and return object:<sha256> on the next decision). Note: same-turn $id aliases do NOT persist across turns — pass the exact object:<sha256> from a prior tool_result or use asset.import(host_path:..., path:...)",
            );
        }
        return msg;
    };
    if current_ordinal == Some(target_ordinal) {
        return format!(
            "unavailable local reference {raw_ref}: operation {id:?} ({}) cannot reference itself; only earlier operations in this decision can supply a $id alias",
            target_op.tool
        );
    }
    match target_op.tool.as_str() {
        "workspace.write" | "workspace.edit" => return format!(
            "unavailable local reference {raw_ref}: operation {id:?} is {}, an external host workspace effect whose outcome is observed only after execution on the next decision; wait for its receipt (object:<sha256>) before referencing it, or use internal asset.save to bind a same-turn $id alias",
            target_op.tool
        ),
        tool if tools::is_external(tool) => return format!(
            "unavailable local reference {raw_ref}: operation {id:?} ({tool}) is an external effect whose output is produced after adoption and arrives on the next decision; wait for its receipt before referencing its output (for same-turn references, use an internal write like asset.save / asset.register)"
        ),
        tool if !returns_alias(tool) => return format!(
            "unavailable local reference {raw_ref}: internal operation {id:?} ({tool}) does not return a reusable $id reference; only internal writes that issue a handle (such as asset.save, asset.register, asset.organize, work.outcome, result.deliver, human.request, development.update, persona.patch) bind a same-turn $id alias"
        ),
        _ => {}
    }
    if let Some(cur) = current_ordinal {
        if target_ordinal > cur {
            return format!(
                "unavailable local reference {raw_ref}: operation {id:?} ({}) appears later in this decision (index {target_ordinal} after {cur}); place the producing operation earlier so its $id is available first",
                target_op.tool
            );
        }
    }
    format!(
        "unavailable local reference {raw_ref}: earlier operation {id:?} ({}) did not produce a reusable reference in this decision",
        target_op.tool
    )
}
fn resolve_with_diagnostics(
    value: &mut Value,
    aliases: &BTreeMap<String, String>,
    operations: &[Operation],
    current_ordinal: Option<usize>,
) -> Result<()> {
    resolve_value(value, aliases, &|s| {
        unavailable_alias_diagnostic(s, aliases, operations, current_ordinal)
    })
}
pub(super) fn resolve_operation(op: &mut Operation, aliases: &BTreeMap<String, String>) -> Result<()> {
    if matches!(op.tool.as_str(), "command.run" | "command.local") {
        if let Some(delivery) = op.input.get_mut("receiving").and_then(|s| s.get_mut("delivery")) {
            resolve(delivery, aliases)?;
        }
        if let Some(files) = op.input.get_mut("files").and_then(Value::as_object_mut) {
            for reference in files.values_mut() { resolve(reference, aliases)?; }
        }
        if let Some(stdin) = op.input.get_mut("stdin") { resolve(stdin, aliases)?; }
    } else if op.tool == "command.install" {
        if let Some(source) = op.input.get_mut("source") { resolve(source, aliases)?; }
    } else {
        resolve(&mut op.input, aliases)?;
    }
    Ok(())
}
fn resolve_operation_with_diagnostics(
    op: &mut Operation,
    aliases: &BTreeMap<String, String>,
    operations: &[Operation],
    current_ordinal: Option<usize>,
) -> Result<()> {
    if matches!(op.tool.as_str(), "command.run" | "command.local") {
        if let Some(delivery) = op.input.get_mut("receiving").and_then(|s| s.get_mut("delivery")) {
            resolve_with_diagnostics(delivery, aliases, operations, current_ordinal)?;
        }
        if let Some(files) = op.input.get_mut("files").and_then(Value::as_object_mut) {
            for reference in files.values_mut() {
                resolve_with_diagnostics(reference, aliases, operations, current_ordinal)?;
            }
        }
        if let Some(stdin) = op.input.get_mut("stdin") {
            resolve_with_diagnostics(stdin, aliases, operations, current_ordinal)?;
        }
    } else if op.tool == "command.install" {
        if let Some(source) = op.input.get_mut("source") {
            resolve_with_diagnostics(source, aliases, operations, current_ordinal)?;
        }
    } else {
        resolve_with_diagnostics(&mut op.input, aliases, operations, current_ordinal)?;
    }
    Ok(())
}

pub(super) const AUTO_READY_ACCEPT_PURPOSE: &str = "Start accepted task work immediately";
pub(super) const AUTO_READY_INTERNAL_QUERY_PURPOSE: &str =
    "Inspect returned internal read/query result and continue";
pub(super) const AUTO_WAIT_CLAIMED_COMPLETE_FALLBACK_REASON: &str =
    "Awaiting user or peer feedback on claimed_complete delivery";

pub(super) fn is_async_wait_tool(tool: &str) -> bool {
    tools::is_external(tool)
        || matches!(
            tool,
            "workcell.dispatch" | "human.request" | "human.issue_packet" | "work.request"
        )
}

pub(super) fn is_auto_ready_internal_query_tool(tool: &str) -> bool {
    matches!(
        tool,
        "asset.read"
            | "persona.read"
            | "asset.find"
            | "asset.search"
            | "asset.list"
            | "asset.history"
            | "asset.deliveries"
            | "asset.zip_members"
            | "asset.read_zip_text"
            | "asset.compare_zips"
            | "asset.feedback_history"
            | "tools.search"
            | "tools.describe"
            | "history.search"
            | "experience.search"
            | "experience.images"
            | "development.search"
            | "relationship.contacts"
            | "relationship.history"
            | "command.history"
            | "geometry.history"
            | "persona.revision_uses"
            | "persona.paths"
            | "persona.replay_input"
            | "work.outcomes"
            | "work.deliveries"
            | "work.briefs"
            | "work.agreements"
            | "work.requests"
            | "work.sources"
            | "human.requests"
            | "result.reviews"
            | "result.after_issue"
            | "result.prior_checks"
            | "workcell.status"
            | "persona.patch"
    )
}

pub(super) fn is_dead_workcell_wait_event(event: &str) -> bool {
    matches!(
        event,
        "delegated_task_completed" | "delegated_consultation"
    )
}

pub(super) fn is_claimed_complete_delivery_op(tool: &str, input: &Value) -> bool {
    tool == "result.deliver"
        && input["scope"].as_str() == Some("claimed_complete")
        && input["remaining"].as_array().is_none_or(|arr| {
            !arr.iter().any(|v| {
                v.as_str()
                    .is_some_and(outcome::is_substantive_remaining_text)
            })
        })
}

pub(super) fn returns_alias(tool: &str) -> bool {
    matches!(
        tool,
        "asset.save"
            | "asset.register"
            | "asset.organize"
            | "work.outcome"
            | "work.handoff"
            | "asset.feedback"
            | "development.update"
            | "persona.patch"
            | "relationship.record"
            | "relationship.retire"
            | "result.review"
            | "result.deliver"
            | "human.request"
            | "human.issue_packet"
            | "human.withdraw"
            | "work.propose_agreement"
            | "work.agreement_position"
    )
}

pub(super) fn apply_organization(body: &mut Value, previous: &str, actor: &str, work: &str, change: &tools::AssetMetadata) {
    let prior_adapted_from = body
        .get("pegboard")
        .and_then(|p| p.get("adapted_from"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    body["path"] = json!(change.path);
    body["cues"] = json!(change.cues);
    body["retired"] = json!(change.retired);
    body["organization_reason"] = json!(change.reason);
    body["organized_by"] = json!(actor);
    body["organized_in_work"] = json!(work);
    body["previous_revision"] = json!(previous);
    if let Some(pegboard) = &change.pegboard {
        let mut peg_val = json!(pegboard);
        if pegboard.adapted_from.is_none() {
            if let Some(prior) = prior_adapted_from {
                peg_val["adapted_from"] = json!(prior);
            }
        }
        body["pegboard"] = peg_val;
    }
}

/// Strict all-or-nothing validation for the character-vault `MaintenanceSlot`.
/// Never silently rewrites or fills in missing maintenance declarations.
fn validate_maintenance_slot(
    slot: &MaintenanceSlot,
    operations: &[Operation],
    switching: bool,
) -> Result<()> {
    let character_ops: BTreeMap<&str, &str> = operations
        .iter()
        .filter(|op| tools::Channel::PersonaMaintenance.required(&op.tool))
        .map(|op| (op.id.as_str(), op.tool.as_str()))
        .collect();
    let has_character_op = switching || !character_ops.is_empty();

    match slot.character() {
        PersonalMaintenance::Change { reason, .. } => {
            if reason.trim().is_empty() {
                return Err(failure(
                    "maintenance.character: provide a nonblank reason when kind is \"change\"",
                ));
            }
            if !has_character_op {
                return Err(failure(
                    "maintenance.character: kind \"change\" requires a character-vault operation (persona.initialize, persona.patch, persona.assess, development.update, development.close) or model activation/rollback; use \"no_change\" or \"defer\" instead",
                ));
            }
        }
        PersonalMaintenance::NoChange { .. } => {
            if switching {
                return Err(failure(
                    "maintenance.character: model activation or rollback requires maintenance.kind=\"detailed\" with character.kind=\"change\"",
                ));
            }
            if !character_ops.is_empty() {
                return Err(failure(format!(
                    "maintenance.character: character-vault operations {} require maintenance.kind=\"detailed\" with character.kind=\"change\"",
                    serde_json::to_string(&character_ops)?
                )));
            }
        }
        PersonalMaintenance::Defer { question, base, .. } => {
            if switching {
                return Err(failure(
                    "maintenance.character: model activation or rollback requires maintenance.kind=\"detailed\" with character.kind=\"change\"",
                ));
            }
            if !character_ops.is_empty() {
                return Err(failure(format!(
                    "maintenance.character: character-vault operations {} require maintenance.kind=\"detailed\" with character.kind=\"change\" (cannot defer on the same turn)",
                    serde_json::to_string(&character_ops)?
                )));
            }
            if base.is_none() && question.trim().is_empty() {
                return Err(failure(
                    "maintenance.character: defer requires a nonblank question describing what to revisit",
                ));
            }
        }
    }

    Ok(())
}

fn check_library_path(path: &str, cues: &[String]) -> Result<()> {
    if !crate::library_folders::portable_path(path) {
        return Err(failure("Choose a portable relative library path such as project/folder/filename. Use / between names; avoid unsafe characters, reserved device names, trailing spaces or dots, and empty, . or .. components."));
    }
    if cues.iter().any(|s| s.trim().is_empty()) { return Err(failure("Discovery cues must be nonblank")); }
    Ok(())
}

fn validate_pegboard_meta(db: &Connection, meta: &tools::PegboardMeta) -> Result<Option<String>> {
    if meta.purpose.trim().is_empty() {
        return Err(failure(
            "pegboard.purpose must be nonblank when pegboard metadata is supplied",
        ));
    }
    if meta.cues.iter().any(|s| s.trim().is_empty()) {
        return Err(failure("pegboard.cues entries must be nonblank"));
    }
    if let Some(adapted) = meta.adapted_from.as_deref() {
        if adapted.trim().is_empty() {
            return Err(failure(
                "pegboard.adapted_from must be a valid exact asset:<id>@<rev> handle or null/omitted",
            ));
        }
        let ancestor = store::exact(db, adapted).map_err(|e| {
            failure(format!(
                "pegboard.adapted_from {adapted:?} does not resolve to an existing retained asset: {e}"
            ))
        })?;
        if ancestor.reference.kind != "asset" || ancestor.reference.handle() != adapted {
            return Err(failure(format!(
                "pegboard.adapted_from {adapted:?} must be a canonical exact asset:<id>@<rev> handle"
            )));
        }
        let ancestor_author = ancestor.body["last_content_author"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        return Ok(Some(ancestor_author));
    }
    Ok(None)
}

fn scan_url_userinfo_findings(
    location: &str,
    text: &str,
    existing: &crate::secret_hygiene::ScanReport,
) -> crate::secret_hygiene::ScanReport {
    use crate::secret_hygiene::{ScanReport, SecretFinding, SecretKind};
    let mut report = ScanReport::default();
    let already_flagged = existing
        .findings
        .iter()
        .any(|f| f.kind == SecretKind::UrlUserinfo && f.location == location);
    if already_flagged {
        return report;
    }
    for (idx, line) in text.lines().enumerate() {
        for m in url_regex().find_iter(line) {
            let cleaned = trim_extracted_url(m.as_str());
            let Ok(parsed) = url::Url::parse(&cleaned) else {
                continue;
            };
            if !parsed.has_authority() || parsed.password().is_some() {
                // `user:pass@` URLs are already scanned by `secret_hygiene::scan_text`
                // with placeholder and RFC-2606 doc-host filtering.
                continue;
            }
            let user = parsed.username();
            if user.is_empty()
                || matches!(
                    user.to_ascii_lowercase().as_str(),
                    "git"
                        | "anonymous"
                        | "public"
                        | "user"
                        | "username"
                        | "admin"
                        | "root"
                        | "test"
                        | "demo"
                        | "example"
                )
            {
                continue;
            }
            if let Some(stripped) = crate::secret_hygiene::strip_url_userinfo(&cleaned) {
                let sha = crate::store::sha256_bytes(user.as_bytes());
                report.findings.push(SecretFinding {
                    kind: SecretKind::UrlUserinfo,
                    location: location.to_owned(),
                    line: Some(idx + 1),
                    redacted_preview: format!("{stripped} (userinfo stripped)"),
                    sha256_prefix: sha[..12].to_owned(),
                });
            }
        }
    }
    report
}

pub(in crate::neural) fn scan_text_hygiene(
    location: &str,
    text: &str,
    live: &crate::secret_hygiene::LiveSecretSet,
    report: &mut crate::secret_hygiene::ScanReport,
) {
    let found = crate::secret_hygiene::scan_text(location, text, live);
    let userinfo = scan_url_userinfo_findings(location, text, &found);
    report.merge(found);
    report.merge(userinfo);
}

pub(in crate::neural) fn scan_bytes_hygiene(
    location: &str,
    bytes: &[u8],
    live: &crate::secret_hygiene::LiveSecretSet,
    report: &mut crate::secret_hygiene::ScanReport,
) {
    let found = crate::secret_hygiene::scan_bytes(location, bytes, live);
    if let Ok(text) = std::str::from_utf8(bytes) {
        let userinfo = scan_url_userinfo_findings(location, text, &found);
        report.merge(userinfo);
    }
    report.merge(found);
}

fn scan_json_hygiene(
    location: &str,
    value: &Value,
    live: &crate::secret_hygiene::LiveSecretSet,
    report: &mut crate::secret_hygiene::ScanReport,
) {
    let found = crate::secret_hygiene::scan_json_value(location, value, live);
    let mut stack: Vec<(String, &Value)> = vec![(location.to_owned(), value)];
    while let Some((path, current)) = stack.pop() {
        match current {
            Value::String(s) => {
                let userinfo = scan_url_userinfo_findings(&path, s, &found);
                report.merge(userinfo);
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate().rev() {
                    stack.push((format!("{path}[{idx}]"), item));
                }
            }
            Value::Object(map) => {
                for (k, v) in map.iter() {
                    stack.push((format!("{path}.{k}"), v));
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    report.merge(found);
}

fn scan_asset_blob_hygiene(
    db: &Connection,
    location: &str,
    asset_ref: &str,
    live: &crate::secret_hygiene::LiveSecretSet,
    report: &mut crate::secret_hygiene::ScanReport,
) -> Result<()> {
    let Ok(record) = store::exact(db, asset_ref) else {
        return Ok(());
    };
    if record.reference.kind != "asset" {
        return Ok(());
    }
    if let Some(blob) = record.body["blob"].as_str() {
        let bytes = store::bytes(db, blob)?;
        scan_bytes_hygiene(location, &bytes, live, report);
    }
    Ok(())
}

pub(in crate::neural) fn check_human_request_secrets(
    db: &Connection,
    request: &super::human_requests::Request,
) -> Result<()> {
    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let mut report = crate::secret_hygiene::ScanReport::default();
    scan_text_hygiene("human.request.title", &request.title, &live, &mut report);
    scan_text_hygiene("human.request.action", &request.action, &live, &mut report);
    if let Some(ret) = &request.return_requested {
        scan_text_hygiene("human.request.return_requested", ret, &live, &mut report);
    }
    let mut scanned_assets = BTreeSet::new();
    for asset_ref in &request.artifacts {
        if scanned_assets.insert(asset_ref.clone()) {
            scan_asset_blob_hygiene(
                db,
                &format!("human.request.artifact({asset_ref})"),
                asset_ref,
                &live,
                &mut report,
            )?;
        }
    }
    for delivery_ref in &request.deliveries {
        if let Ok(rec) = store::exact(db, delivery_ref) {
            if rec.reference.kind == "delivery" {
                for field in ["title", "supported_use"] {
                    if let Some(text) = rec.body[field].as_str() {
                        scan_text_hygiene(
                            &format!("human.request.delivery({delivery_ref}).{field}"),
                            text,
                            &live,
                            &mut report,
                        );
                    }
                }
                for art in rec.body["artifacts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if scanned_assets.insert(art.to_owned()) {
                        scan_asset_blob_hygiene(
                            db,
                            &format!("human.request.delivery({delivery_ref}).artifact({art})"),
                            art,
                            &live,
                            &mut report,
                        )?;
                    }
                }
            }
        }
    }
    if !report.is_clean() {
        return Err(failure(report.format_block_error(
            "human.request",
            "Remove or redact credentials, API keys, private keys, live provider tokens, and URL userinfo (user:pass@) before creating an external human request.",
        )));
    }
    Ok(())
}

fn check_active_asset_path_unique(
    db: &Connection,
    work: &str,
    path: &str,
    exclude_asset_id: Option<&str>,
) -> Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT h.id, h.revision,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.owner') END
         FROM heads h
         JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'asset'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
           AND json_extract(CAST(o.bytes AS TEXT), '$.path') = ?2
           AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.retired'), 0) != 1
           AND (?3 IS NULL OR h.id != ?3)
         LIMIT 1",
    )?;
    if let Some((existing_id, existing_rev, existing_owner)) = stmt
        .query_row(params![work, path, exclude_asset_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?
    {
        let existing_handle = format!("asset:{existing_id}@{existing_rev}");
        let owner = existing_owner.as_deref().unwrap_or("unknown");
        return Err(failure(format!(
            "Active asset path {path:?} is already occupied in this work by {existing_handle} (owner: {owner}). Pass base: {existing_handle:?} to revise that asset, retire or relocate it with asset.organize, or choose a distinct path."
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn save_asset(
    db: &Connection,
    actor: &str,
    invocation: &str,
    operation: &str,
    path: &str,
    base: Option<&str>,
    blob: &str,
    cues: &[String],
    qualifications: &[String],
    resource: Option<&tools::Resource>,
    pegboard: Option<&tools::PegboardMeta>,
) -> Result<Reference> {
    save_asset_with_supplied(
        db,
        actor,
        invocation,
        operation,
        path,
        base,
        blob,
        cues,
        qualifications,
        resource,
        pegboard,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn save_asset_with_supplied(
    db: &Connection,
    actor: &str,
    invocation: &str,
    operation: &str,
    path: &str,
    base: Option<&str>,
    blob: &str,
    cues: &[String],
    qualifications: &[String],
    resource: Option<&tools::Resource>,
    pegboard: Option<&tools::PegboardMeta>,
    supplied_references: &[String],
) -> Result<Reference> {
    check_library_path(path, cues)?;
    if let Some(description) = resource {
        if description.kind.trim().is_empty() {
            return Err(failure("Give the resource a type or omit its classification"));
        }
        check_references_with_supplied(db, Some(actor), &description.sources, supplied_references)
            .map_err(|error| {
                failure(format!(
                    "{error} (asset resource.sources only accepts exact retained handles like experience:event-<seq>@1, asset:<id>@<rev>, or object:<sha256> — pass sources: [] or omit resource completely instead of workspace file paths or tool names)"
                ))
            })?;
    }
    let adapted_from_author = match pegboard {
        Some(meta) => validate_pegboard_meta(db, meta)?,
        None => None,
    };
    {
        let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
        let mut report = crate::secret_hygiene::ScanReport::default();
        let bytes = store::bytes(db, blob)?;
        scan_bytes_hygiene(&format!("asset:{path}"), &bytes, &live, &mut report);
        scan_text_hygiene("asset.path", path, &live, &mut report);
        for (i, cue) in cues.iter().enumerate() {
            scan_text_hygiene(&format!("asset.cues[{i}]"), cue, &live, &mut report);
        }
        for (i, qual) in qualifications.iter().enumerate() {
            scan_text_hygiene(&format!("asset.qualifications[{i}]"), qual, &live, &mut report);
        }
        if let Some(description) = resource {
            scan_text_hygiene("asset.resource.kind", &description.kind, &live, &mut report);
            for (i, src) in description.sources.iter().enumerate() {
                scan_text_hygiene(&format!("asset.resource.sources[{i}]"), src, &live, &mut report);
            }
        }
        if let Some(meta) = pegboard {
            let meta_val = serde_json::to_value(meta)?;
            scan_json_hygiene("asset.pegboard", &meta_val, &live, &mut report);
        }
        if !report.is_clean() {
            return Err(failure(report.format_block_error(
                "asset save/registration",
                "Remove or redact credentials, API keys, private keys, live provider tokens, and URL userinfo (user:pass@) before saving or registering shared library assets.",
            )));
        }
    }
    let work:String=db.query_row("SELECT work FROM invocations WHERE id=?1",[invocation],|r|r.get(0))?;
    let auto_chained_base: Option<String> = if base.is_none() {
        let mut stmt = db.prepare_cached(
            "SELECT h.id, h.revision,
                    CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.owner') END
             FROM heads h
             JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'asset'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
               AND json_extract(CAST(o.bytes AS TEXT), '$.path') = ?2
               AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.retired'), 0) != 1
             LIMIT 1",
        )?;
        stmt.query_row(params![&work, path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?
        .and_then(|(existing_id, existing_rev, existing_owner)| {
            (existing_owner.as_deref() == Some(actor))
                .then(|| format!("asset:{existing_id}@{existing_rev}"))
        })
    } else {
        None
    };
    let effective_base = base.or(auto_chained_base.as_deref());
    let (asset_id, revision, creator, prior_resource, prior_pegboard, prior_lineage) = if let Some(base) = effective_base {
        let record = store::exact(db, base).map_err(|error| {
            if let Some(hint) = object_as_asset_handle_hint(db, base, true) {
                failure(format!("{error} {hint}"))
            } else if base.trim().starts_with("object:") {
                failure(format!(
                    "Invalid asset base {base:?}: base must be an existing asset:<id>@<rev> handle (or null to create a new asset), not raw object:<sha256>; pass base: null to create a new asset or use asset.register(reference:{base:?}, base:null, ...) to register retained bytes."
                ))
            } else {
                failure(format!(
                    "Invalid asset base {base:?}: set base: null when creating a brand-new library asset; only pass an existing retained asset:asset-<12-hex>@<rev> handle previously observed from asset.save/asset.search/asset.list when revising an existing library asset. ({error})"
                ))
            }
        })?;
        if record.reference.kind != "asset" {
            return Err(failure("asset base must be an exact asset"));
        }
        let first=store::exact(db,&format!("asset:{}@1",record.reference.id))?;
        let creator=first.body["owner"].as_str().ok_or_else(||failure("Original asset author unavailable"))?.to_owned();
        let prior_pegboard = record.body.get("pegboard").cloned().filter(|v| !v.is_null());
        let prior_lineage = record
            .body
            .get("pegboard_lineage")
            .cloned()
            .filter(|v| v.is_object())
            .or_else(|| {
                let prior_adapted = prior_pegboard
                    .as_ref()
                    .and_then(|p| p["adapted_from"].as_str())
                    .filter(|s| !s.trim().is_empty())?;
                let author = store::exact(db, prior_adapted)
                    .ok()
                    .and_then(|anc| {
                        anc.body["last_content_author"]
                            .as_str()
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "unknown".to_owned());
                Some(json!({
                    "adapted_from": prior_adapted,
                    "adapted_from_author": author,
                }))
            });
        (record.reference.id, record.reference.revision, creator, record.body["resource"].clone(), prior_pegboard, prior_lineage)
    } else {
        (id("asset")?, 0, actor.to_owned(), Value::Null, None, None)
    };
    check_active_asset_path_unique(db, &work, path, effective_base.is_some().then_some(asset_id.as_str()))?;
    let description=match resource {Some(resource)=>serde_json::to_value(resource)?,None=>prior_resource};
    let pegboard_value = match pegboard {
        Some(meta) => Some(serde_json::to_value(meta)?),
        None => prior_pegboard,
    };
    let pegboard_lineage = match pegboard.and_then(|m| m.adapted_from.as_deref()) {
        Some(adapted) => Some(json!({
            "adapted_from": adapted,
            "adapted_from_author": adapted_from_author.as_deref().unwrap_or("unknown"),
        })),
        None => prior_lineage,
    };
    let mut body = json!({"path":path,"owner":actor,"created_by":creator,"last_content_author":actor,"work":work,"origin_decision":invocation,"origin_operation":operation,
        "previous_revision":effective_base,"resource":description,"blob":blob,"cues":cues,"qualifications":qualifications,"retired":false});
    if let Some(meta) = pegboard_value {
        body["pegboard"] = meta;
    }
    if let Some(lineage) = pegboard_lineage {
        body["pegboard_lineage"] = lineage;
    }
    let reference = store::write(
        db,
        "asset",
        &asset_id,
        revision,
        &body,
        Some(invocation),
    )?;
    db.execute("INSERT INTO asset_index VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET path=excluded.path,owner=excluded.owner,cues=excluded.cues",
        params![asset_id,path,actor,serde_json::to_string(cues)?])?;
    Ok(reference)
}

fn clean_zero_f64(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn round3(v: f64) -> f64 {
    clean_zero_f64((v * 1000.0).round() / 1000.0)
}

fn axis_diffs_map(
    contract: &FeatureContract,
    before: &crate::persona_model::Evaluation,
    after: &crate::persona_model::Evaluation,
) -> (serde_json::Map<String, Value>, Vec<String>) {
    let mut diffs = serde_json::Map::new();
    let mut changed = Vec::new();
    for axis in &contract.outputs {
        let b = before.outputs.get(&axis.id).map_or(0.0, |o| o.value);
        let a = after.outputs.get(&axis.id).map_or(0.0, |o| o.value);
        let delta = clean_zero_f64(a - b);
        if b != a {
            changed.push(axis.id.clone());
        }
        diffs.insert(
            axis.id.clone(),
            json!({
                "before": round3(b),
                "after": round3(a),
                "delta": round3(delta),
            }),
        );
    }
    (diffs, changed)
}

const MAX_UNADOPTED_BIRTH_CANDIDATES: usize = 2;

fn unadopted_initial_birth_candidates(
    db: &Connection,
    actor: &str,
) -> Result<Vec<store::Record>> {
    let mut existing: Vec<(i64, store::Record)> = store::list(db, "candidate")?
        .into_iter()
        .filter(|rec| rec.body["owner"] == actor && rec.body["predecessor"].is_null())
        .map(|rec| {
            let rowid = db
                .query_row(
                    "SELECT rowid FROM versions WHERE kind='candidate' AND id=?1 AND revision=?2",
                    params![rec.reference.id, rec.reference.revision],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0);
            (rowid, rec)
        })
        .collect();
    existing.sort_by_key(|(rowid, _)| *rowid);
    Ok(existing.into_iter().map(|(_, rec)| rec).collect())
}

fn validate_network_connectivity_and_wires(
    package: &ModelPackage,
    contract: &FeatureContract,
    tool: &str,
) -> Result<(Vec<usize>, usize)> {
    let disconnected_hidden_units: Vec<usize> = (0..package.hidden_units)
        .filter(|&unit| {
            let has_input = package.parameters.iter().any(|p| {
                p.tensor == crate::persona_model::Tensor::Hidden
                    && p.row == unit
                    && p.value != 0.0
            });
            let has_output = package.parameters.iter().any(|p| {
                p.tensor == crate::persona_model::Tensor::Output
                    && p.column == unit
                    && p.value != 0.0
            });
            !has_input || !has_output
        })
        .collect();
    if !disconnected_hidden_units.is_empty() {
        return Err(failure(format!(
            "{tool} rejected disconnected_hidden_units {disconnected_hidden_units:?}: every hidden unit in 0..{} must have at least one nonzero input weight (hidden_unit + input) and at least one nonzero output weight (output + hidden_unit), or set hidden_units: 0 with biases + direct output<-input entries so no unit is left disconnected.",
            package.hidden_units
        )));
    }
    let wired_inputs = package.appraisal_connections(contract).map_err(failure)?;
    let conditional_wire_count: usize = wired_inputs.values().map(BTreeSet::len).sum();
    if conditional_wire_count < 2 {
        return Err(failure(format!(
            "{tool} requires a non-degenerate compass with at least 2 conditional situational input wires (not static biases only) so passing weather moves your compass needles — include at least two direct entries like {{\"output\":\"<output_axis>\",\"input\":\"<input_axis>\",\"value\":<weight>}} or connected hidden_unit input+output entries."
        )));
    }
    Ok((disconnected_hidden_units, conditional_wire_count))
}

const STANDARD_DIAGNOSTIC_CASES: &[(&str, &[(&str, f64)])] = &[
    (
        "high_uncertainty_consequence",
        &[
            ("uncertainty", 0.75),
            ("ambiguity", 0.75),
            ("consequence", 0.8),
            ("reversibility", -0.5),
            ("arousal", 0.4),
        ],
    ),
    (
        "peer_collaboration_conflict",
        &[
            ("peer_relevance", 0.8),
            ("social_opportunity", 0.6),
            ("evidence_conflict", 0.7),
            ("criticism", 0.6),
            ("integration_gap", 0.5),
            ("valence", -0.3),
        ],
    ),
    (
        "calm_routine_clear",
        &[
            ("uncertainty", -0.7),
            ("ambiguity", -0.7),
            ("urgency", -0.6),
            ("reversibility", 0.7),
            ("progress", 0.6),
            ("valence", 0.3),
            ("arousal", -0.4),
            ("dominance", 0.4),
        ],
    ),
];

type DiagnosticProbesResult = (serde_json::Map<String, Value>, Vec<usize>, Vec<String>);

fn run_standard_diagnostic_probes(
    package: &ModelPackage,
    contract: &FeatureContract,
    extra_evaluations: &[&crate::persona_model::Evaluation],
) -> Result<DiagnosticProbesResult> {
    let make_probe = |pairs: &[(&str, f64)]| -> Appraisal {
        let mut features = BTreeMap::new();
        for &(axis, val) in pairs {
            features.insert(
                axis.to_owned(),
                crate::persona_model::FeatureValue {
                    value: Some(val),
                    evidence: vec![],
                    interpretation: format!("diagnostic probe: {axis}={val}"),
                },
            );
        }
        Appraisal {
            features,
            reconsideration: None,
        }
    };
    let mut diagnostic_probes = serde_json::Map::new();
    let mut fired_hidden = BTreeSet::new();
    let mut saturated_axes_set = BTreeSet::<String>::new();
    for ev in extra_evaluations {
        for (idx, &act) in ev.hidden.iter().enumerate() {
            if act > 0.0 {
                fired_hidden.insert(idx);
            }
        }
        for (axis, out) in &ev.outputs {
            if out.value.abs() >= 0.90 {
                saturated_axes_set.insert(axis.clone());
            }
        }
    }
    for (name, pairs) in STANDARD_DIAGNOSTIC_CASES {
        let probe = make_probe(pairs);
        let ev = package.evaluate(contract, &probe).map_err(failure)?;
        for (idx, &act) in ev.hidden.iter().enumerate() {
            if act > 0.0 {
                fired_hidden.insert(idx);
            }
        }
        for (axis, out) in &ev.outputs {
            if out.value.abs() >= 0.90 {
                saturated_axes_set.insert(axis.clone());
            }
        }
        let rounded: BTreeMap<String, f64> = ev
            .outputs
            .iter()
            .map(|(k, o)| (k.clone(), round3(o.value)))
            .collect();
        let hidden_activations: Vec<f64> = ev.hidden.iter().map(|&v| round3(v)).collect();
        let probe_inputs: BTreeMap<String, f64> =
            pairs.iter().map(|&(axis, val)| (axis.to_owned(), val)).collect();
        diagnostic_probes.insert(
            (*name).to_owned(),
            json!({
                "inputs": probe_inputs,
                "outputs": rounded,
                "hidden_activations": hidden_activations,
            }),
        );
    }
    let dead_hidden_units: Vec<usize> = (0..package.hidden_units)
        .filter(|idx| !fired_hidden.contains(idx))
        .collect();
    let saturated_axes: Vec<String> = saturated_axes_set.into_iter().collect();
    Ok((diagnostic_probes, dead_hidden_units, saturated_axes))
}

pub(super) fn candidate(
    db: &Connection,
    actor: &str,
    invocation: &str,
    package: ModelPackage,
    probes: Value,
    development: Option<&str>,
) -> Result<Value> {
    write_candidate(db, actor, invocation, package, probes, development, None, None)
}

#[allow(clippy::too_many_arguments)]
fn write_candidate(
    db: &Connection,
    actor: &str,
    invocation: &str,
    mut package: ModelPackage,
    probes: Value,
    development: Option<&str>,
    non_goals: Option<&[String]>,
    diagnostics: Option<Value>,
) -> Result<Value> {
    let contract = FeatureContract::standard();
    package.validate(&contract).map_err(failure)?;
    package.canonicalize();
    let numerical = package.numerical_digest(&contract).map_err(failure)?;
    let prior_numerical = package.predecessor.as_deref().map(|prior| {
        store::object::<ModelPackage>(db, prior)?.numerical_digest(&contract).map_err(failure)
    }).transpose()?;
    let numerical_change = prior_numerical.as_ref().map(|prior| prior != &numerical);
    let digest = store::put(db, &package)?;
    if digest != package.digest().map_err(failure)? {
        return Err(failure("canonical model digest mismatch"));
    }
    let mut body = json!({
        "owner": actor,
        "model": digest,
        "numerical": numerical,
        "prior_numerical": prior_numerical,
        "numerical_change": numerical_change,
        "development": development,
        "predecessor": package.predecessor,
        "intent": package.intent,
        "evidence": package.evidence,
        "probes": probes,
    });
    if let Some(goals) = non_goals {
        body["non_goals"] = json!(goals);
    }
    if let Some(diag) = &diagnostics {
        body["diagnostics"] = diag.clone();
    }
    let record = store::write(
        db,
        "candidate",
        &id("candidate")?,
        0,
        &body,
        Some(invocation),
    )?;
    let mut receipt = json!({
        "candidate": record.handle(),
        "model": digest,
        "numerical": numerical,
        "numerical_change": numerical_change,
        "model_object": format!("object:{digest}"),
        "probes": probes,
        "active": false,
    });
    if let Some(goals) = non_goals {
        receipt["non_goals"] = json!(goals);
    }
    if let Some(diag) = diagnostics {
        receipt["diagnostics"] = diag;
    }
    Ok(receipt)
}

fn is_not_found_error(err: &super::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

fn same_context_resource(a: &ContextResource, b: &ContextResource) -> bool {
    match (a, b) {
        (ContextResource::Full(ra), ContextResource::Full(rb)) => ra == rb,
        (
            ContextResource::Considered {
                reference: ra,
                considered: ca,
            },
            ContextResource::Considered {
                reference: rb,
                considered: cb,
            },
        ) => ra == rb && ca == cb,
        (
            ContextResource::Excerpt {
                reference: ra,
                start: sa,
                end: ea,
            },
            ContextResource::Excerpt {
                reference: rb,
                start: sb,
                end: eb,
            },
        ) => ra == rb && sa == sb && ea == eb,
        _ => false,
    }
}

fn same_context_resources(a: &[ContextResource], b: &[ContextResource]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| same_context_resource(x, y))
}

/// Preserve prior `part.context` reference order FIRST, then append newly added
/// references at the end (strictly append-only ordering for KV-cache prefix hits).
fn preserve_context_order(
    prior: &[ContextResource],
    requested: &[ContextResource],
) -> Vec<ContextResource> {
    let mut ordered = Vec::with_capacity(requested.len());
    for prev in prior {
        if requested.iter().any(|req| same_context_resource(prev, req))
            && !ordered.iter().any(|kept| same_context_resource(kept, prev))
        {
            ordered.push(prev.clone());
        }
    }
    for req in requested {
        if !ordered.iter().any(|kept| same_context_resource(kept, req)) {
            ordered.push(req.clone());
        }
    }
    ordered
}

fn normalize_expected_sha256(raw: Option<&str>) -> Option<&str> {
    raw.map(|s| s.strip_prefix("object:").unwrap_or(s))
}

fn workspace_occ_error(
    tool: &str,
    norm_path: &str,
    expected_sha256: Option<&str>,
    current_sha256: &str,
    current_bytes: usize,
    last_author: Option<&str>,
    actor: &str,
) -> super::Error {
    let same_author = last_author == Some(actor);
    let cross_peer = last_author.is_some_and(|a| a != actor);
    let conflict = json!({
        "path": norm_path,
        "expected_sha256": expected_sha256,
        "current_sha256": current_sha256,
        "actual_sha256": current_sha256,
        "actual_bytes": current_bytes,
        "last_author": last_author,
        "same_author": same_author,
        "cross_peer": cross_peer,
    });
    if same_author {
        failure(format!(
            "Workspace file optimistic-concurrency conflict on {tool}: {conflict}. You ({actor}) were the last author of {norm_path:?}; no workspace.open is required — retry {tool} directly with expected_sha256={current_sha256:?}."
        ))
    } else if cross_peer {
        let peer = last_author.unwrap_or("another participant");
        failure(format!(
            "Workspace file optimistic-concurrency conflict on {tool}: {conflict}. Peer {peer} last modified {norm_path:?}; inspect their changes with workspace.open first before retrying with expected_sha256={current_sha256:?}."
        ))
    } else {
        failure(format!(
            "Workspace file optimistic-concurrency conflict on {tool}: {conflict}. Inspect the current file on disk with workspace.open first before retrying with expected_sha256={current_sha256:?}."
        ))
    }
}

/// Phase-2 (`BEGIN IMMEDIATE`) optimistic concurrency & in-flight claim check
/// for `workspace.write` and `workspace.edit`. Returns `Some(WorkspaceFileHead)`
/// to upsert after inserting the `outbox` row with `effect_id`.
fn prepare_workspace_file_claim(
    db: &Connection,
    snapshot: &Snapshot,
    op: &Operation,
    effect_id: &str,
    working_dir: Option<&Path>,
) -> Result<Option<store::WorkspaceFileHead>> {
    if !matches!(op.tool.as_str(), "workspace.write" | "workspace.edit") {
        return Ok(None);
    }
    let root = working_dir.filter(|dir| dir.is_dir());

    let check_in_flight = |tracked: &Option<store::WorkspaceFileHead>, norm_path: &str| -> Result<()> {
        if let Some(head) = tracked {
            if let Some(in_flight) = head.outbox_id.as_deref() {
                let active: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM outbox WHERE id=?1 AND state IN ('pending','dispatched'))",
                    [in_flight],
                    |r| r.get(0),
                )?;
                if active {
                    let pending_by = head
                        .pending_author
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(head.author.as_str());
                    return Err(failure(format!(
                        "Workspace file conflict on {norm_path:?}: an in-flight write/edit ({in_flight}) by {pending_by} is already pending for this path; wait for it to finish and re-read before modifying"
                    )));
                }
            }
        }
        Ok(())
    };

    if op.tool == "workspace.write" {
        let w: tools::WorkspaceWrite = decode(&op.input)?;
        let norm_path = super::workspace::normalize_relative_path(&w.path)?;
        let tracked = store::get_workspace_file(db, &norm_path)?;
        check_in_flight(&tracked, &norm_path)?;
        let last_author = tracked
            .as_ref()
            .map(|h| h.author.as_str())
            .filter(|a| !a.is_empty());
        let cross_peer = last_author.is_some_and(|a| a != snapshot.actor);
        let expected_sha = normalize_expected_sha256(w.expected_sha256.as_deref());

        let (existing_sha256, existing_bytes) = if let Some(dir) = root {
            match super::workspace::hash_file_streaming(dir, &norm_path) {
                Ok((actual_sha256, actual_len)) => {
                    let actual_bytes = usize::try_from(actual_len).unwrap_or(usize::MAX);
                    let untracked_or_drifted = tracked
                        .as_ref()
                        .is_none_or(|head| head.sha256 != actual_sha256 || head.author.is_empty());
                    if (!w.overwrite || expected_sha.is_some() || cross_peer || untracked_or_drifted)
                        && expected_sha != Some(actual_sha256.as_str())
                    {
                        return Err(workspace_occ_error(
                            "workspace.write",
                            &norm_path,
                            expected_sha,
                            &actual_sha256,
                            actual_bytes,
                            if untracked_or_drifted { None } else { last_author },
                            &snapshot.actor,
                        ));
                    }
                    (actual_sha256, actual_bytes)
                }
                Err(err) if is_not_found_error(&err) => {
                    if let Some(expected) = expected_sha {
                        return Err(failure(format!(
                            "Workspace file conflict on {norm_path:?}: expected_sha256={expected:?} was provided, but the file does not exist on disk; pass expected_sha256: null to create a new file"
                        )));
                    }
                    (String::new(), 0)
                }
                Err(err) => return Err(err),
            }
        } else if let Some(head) = tracked.as_ref().filter(|h| !h.sha256.is_empty()) {
            let untracked_head = head.author.is_empty();
            if (!w.overwrite || expected_sha.is_some() || cross_peer || untracked_head)
                && expected_sha != Some(head.sha256.as_str())
            {
                return Err(workspace_occ_error(
                    "workspace.write",
                    &norm_path,
                    expected_sha,
                    &head.sha256,
                    head.bytes,
                    if untracked_head { None } else { last_author },
                    &snapshot.actor,
                ));
            }
            (head.sha256.clone(), head.bytes)
        } else {
            (String::new(), 0)
        };

        let claimed_author = tracked
            .as_ref()
            .map(|h| h.author.clone())
            .unwrap_or_default();
        return Ok(Some(store::WorkspaceFileHead {
            path: norm_path,
            sha256: existing_sha256,
            bytes: existing_bytes,
            author: claimed_author,
            work: snapshot.work.clone(),
            invocation: snapshot.invocation.clone(),
            operation: op.id.clone(),
            outbox_id: Some(effect_id.to_owned()),
            updated: now(),
            pending_author: Some(snapshot.actor.clone()),
        }));
    }

    // `workspace.edit`
    let e: tools::WorkspaceEdit = decode(&op.input)?;
    let norm_path = super::workspace::normalize_relative_path(&e.path)?;
    let tracked = store::get_workspace_file(db, &norm_path)?;
    check_in_flight(&tracked, &norm_path)?;
    let last_author = tracked
        .as_ref()
        .map(|h| h.author.as_str())
        .filter(|a| !a.is_empty());
    let cross_peer = last_author.is_some_and(|a| a != snapshot.actor);
    let expected_sha = normalize_expected_sha256(e.expected_sha256.as_deref());

    const MAX_WORKSPACE_EDIT_BYTES: u64 = 16 * 1024 * 1024;
    let (existing_sha256, existing_bytes) = if let Some(dir) = root {
        if let Ok(meta) = std::fs::symlink_metadata(dir.join(&norm_path)) {
            if meta.is_file()
                && !crate::platform::is_reparse_or_symlink(&meta)
                && meta.len() > MAX_WORKSPACE_EDIT_BYTES
            {
                return Err(failure(format!(
                    "workspace.edit target {norm_path:?} is {} bytes, exceeding the 16 MiB edit limit",
                    meta.len()
                )));
            }
        }
        let (_, stream_len) = match super::workspace::hash_file_streaming(dir, &norm_path) {
            Ok(v) => v,
            Err(err) if is_not_found_error(&err) => {
                return Err(failure(format!(
                    "workspace.edit target {norm_path:?} does not exist on disk; create it with workspace.write first"
                )));
            }
            Err(err) => return Err(err),
        };
        if stream_len > MAX_WORKSPACE_EDIT_BYTES {
            return Err(failure(format!(
                "workspace.edit target {norm_path:?} is {stream_len} bytes, exceeding the 16 MiB edit limit"
            )));
        }
        let (_, bytes) = match super::workspace::read_file(dir, &norm_path) {
            Ok(v) => v,
            Err(err) if is_not_found_error(&err) => {
                return Err(failure(format!(
                    "workspace.edit target {norm_path:?} does not exist on disk; create it with workspace.write first"
                )));
            }
            Err(err) => return Err(err),
        };
        if (bytes.len() as u64) > MAX_WORKSPACE_EDIT_BYTES {
            return Err(failure(format!(
                "workspace.edit target {norm_path:?} is {} bytes, exceeding the 16 MiB edit limit",
                bytes.len()
            )));
        }
        let actual_sha256 = crate::store::sha256_bytes(&bytes);
        let actual_bytes = bytes.len();
        let untracked_or_drifted = tracked
            .as_ref()
            .is_none_or(|head| head.sha256 != actual_sha256 || head.author.is_empty());
        if (expected_sha.is_some() || cross_peer || untracked_or_drifted)
            && expected_sha != Some(actual_sha256.as_str())
        {
            return Err(workspace_occ_error(
                "workspace.edit",
                &norm_path,
                expected_sha,
                &actual_sha256,
                actual_bytes,
                if untracked_or_drifted { None } else { last_author },
                &snapshot.actor,
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_| {
            failure(format!(
                "workspace.edit target {norm_path:?} is not valid UTF-8"
            ))
        })?;
        // Pre-validate exact edit deterministically during adoption.
        let _ = super::workspace::apply_exact_edit(content, &e.old_text, &e.new_text, e.replace_all)?;
        // Persist pre-edit bytes in content-addressed storage so Lane C crash
        // reconciliation can deterministically verify the post-edit file digest.
        store::put_bytes(db, "text/plain; charset=utf-8", &bytes)?;
        (actual_sha256, actual_bytes)
    } else if let Some(head) = tracked.as_ref().filter(|h| !h.sha256.is_empty()) {
        let untracked_head = head.author.is_empty();
        if (expected_sha.is_some() || cross_peer || untracked_head)
            && expected_sha != Some(head.sha256.as_str())
        {
            return Err(workspace_occ_error(
                "workspace.edit",
                &norm_path,
                expected_sha,
                &head.sha256,
                head.bytes,
                if untracked_head { None } else { last_author },
                &snapshot.actor,
            ));
        }
        (head.sha256.clone(), head.bytes)
    } else {
        (String::new(), 0)
    };

    let claimed_author = tracked
        .as_ref()
        .map(|h| h.author.clone())
        .unwrap_or_default();
    Ok(Some(store::WorkspaceFileHead {
        path: norm_path,
        sha256: existing_sha256,
        bytes: existing_bytes,
        author: claimed_author,
        work: snapshot.work.clone(),
        invocation: snapshot.invocation.clone(),
        operation: op.id.clone(),
        outbox_id: Some(effect_id.to_owned()),
        updated: now(),
        pending_author: Some(snapshot.actor.clone()),
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NormalizedUrl {
    host: String,
    path: String,
    query: Option<String>,
}

fn url_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r#"https?://[^\s<>"{}|\\^`']+"#)
            .expect("valid external URL extraction regex")
    })
}

fn trim_extracted_url(raw: &str) -> String {
    let mut s = raw
        .replace("\\/", "/")
        .replace("&amp;", "&");
    loop {
        let before = s.len();
        while s.ends_with([',', '.', ';', ':', '!', '?', '*', '\'', '"']) {
            s.pop();
        }
        while s.ends_with(')') {
            let opens = s.bytes().filter(|&b| b == b'(').count();
            let closes = s.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                s.pop();
            } else {
                break;
            }
        }
        while s.ends_with(']') {
            let opens = s.bytes().filter(|&b| b == b'[').count();
            let closes = s.bytes().filter(|&b| b == b']').count();
            if closes > opens {
                s.pop();
            } else {
                break;
            }
        }
        if s.len() == before {
            break;
        }
    }
    s
}

fn is_ignored_url(parsed: &url::Url) -> bool {
    let Some(raw_host) = parsed.host_str() else {
        return true;
    };
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return true;
    }
    // Localhost, loopback, non-FQDN internal hostnames, and private/test TLDs.
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "0.0.0.0"
        || host.starts_with("127.")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".test")
        || host.ends_with(".invalid")
        || host.ends_with(".example")
        || !host.contains('.')
    {
        return true;
    }
    // RFC-2606 example domains.
    if host == "example.com"
        || host.ends_with(".example.com")
        || host == "example.org"
        || host.ends_with(".example.org")
        || host == "example.net"
        || host.ends_with(".example.net")
    {
        return true;
    }
    // Standard XML / schema / SVG / Office / W3C namespaces.
    if host == "w3.org"
        || host.ends_with(".w3.org")
        || host == "schema.org"
        || host.ends_with(".schema.org")
        || host == "xmlns.com"
        || host.ends_with(".xmlns.com")
        || host == "purl.org"
        || host.ends_with(".purl.org")
        || host == "json-schema.org"
        || host.ends_with(".json-schema.org")
        || host.ends_with(".openxmlformats.org")
        || host.ends_with(".xmlsoap.org")
        || host == "schemas.microsoft.com"
        || host == "ns.adobe.com"
        || host == "sodipodi.sourceforge.net"
        || ((host == "inkscape.org" || host == "www.inkscape.org")
            && parsed.path().contains("/namespaces/"))
        || (host == "creativecommons.org" && parsed.path().starts_with("/ns"))
    {
        return true;
    }
    false
}

fn is_benign_tracking_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("utm_") || matches!(lower.as_str(), "ref" | "fbclid" | "gclid")
}

fn normalize_external_url(raw: &str) -> Option<(NormalizedUrl, String)> {
    let cleaned = trim_extracted_url(raw);
    let parsed = url::Url::parse(&cleaned).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || is_ignored_url(&parsed) {
        return None;
    }
    let raw_host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let base_host = raw_host.strip_prefix("www.").unwrap_or(&raw_host);
    let host = match parsed.port() {
        Some(port) => format!("{base_host}:{port}"),
        None => base_host.to_owned(),
    };
    let path = parsed.path().trim_end_matches('/').to_owned();
    let query = parsed.query().and_then(|q| {
        if q.is_empty() {
            return None;
        }
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        let mut kept = false;
        for (k, v) in parsed.query_pairs() {
            if is_benign_tracking_param(k.as_ref()) {
                continue;
            }
            ser.append_pair(k.as_ref(), v.as_ref());
            kept = true;
        }
        kept.then(|| ser.finish())
    });
    Some((NormalizedUrl { host, path, query }, cleaned))
}

fn collect_urls_from_str(
    text: &str,
    skip_unverified_and_xmlns_lines: bool,
    full: &mut BTreeMap<NormalizedUrl, String>,
    base: &mut BTreeSet<(String, String)>,
) {
    if skip_unverified_and_xmlns_lines {
        for line in text.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("[unverified premise") || lower.contains("xmlns") {
                continue;
            }
            for m in url_regex().find_iter(line) {
                if let Some((norm, cleaned)) = normalize_external_url(m.as_str()) {
                    base.insert((norm.host.clone(), norm.path.clone()));
                    full.entry(norm).or_insert(cleaned);
                }
            }
        }
    } else {
        for m in url_regex().find_iter(text) {
            if let Some((norm, cleaned)) = normalize_external_url(m.as_str()) {
                base.insert((norm.host.clone(), norm.path.clone()));
                full.entry(norm).or_insert(cleaned);
            }
        }
    }
}

fn collect_urls_from_json(
    value: &Value,
    skip_key: Option<&str>,
    full: &mut BTreeMap<NormalizedUrl, String>,
    base: &mut BTreeSet<(String, String)>,
) {
    match value {
        Value::String(s) => collect_urls_from_str(s, false, full, base),
        Value::Array(items) => {
            for item in items {
                collect_urls_from_json(item, skip_key, full, base);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if skip_key == Some(k.as_str()) {
                    continue;
                }
                collect_urls_from_json(v, skip_key, full, base);
            }
        }
        _ => {}
    }
}

fn scan_object_digest_urls(
    db: &Connection,
    raw_ref: &str,
    seen_digests: &mut BTreeSet<String>,
    remaining_budget: &mut usize,
    full: &mut BTreeMap<NormalizedUrl, String>,
    base: &mut BTreeSet<(String, String)>,
) {
    const MAX_SINGLE_OBJECT_BYTES: i64 = 8 * 1024 * 1024;
    let digest = raw_ref.strip_prefix("object:").unwrap_or(raw_ref);
    if !super::is_sha256_hex(digest) || !seen_digests.insert(digest.to_owned()) {
        return;
    }
    let size: Option<i64> = db
        .query_row(
            "SELECT length(bytes) FROM objects WHERE digest=?1",
            [digest],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(size) = size.filter(|&n| n > 0 && n <= MAX_SINGLE_OBJECT_BYTES) else {
        return;
    };
    let size_usize = size as usize;
    if size_usize > *remaining_budget {
        return;
    }
    let Ok(bytes) = store::bytes(db, digest) else {
        return;
    };
    *remaining_budget = remaining_budget.saturating_sub(bytes.len());
    if let Ok(text) = std::str::from_utf8(&bytes) {
        collect_urls_from_str(text, false, full, base);
    }
}

type GroundedUrlSets = (BTreeSet<NormalizedUrl>, BTreeSet<(String, String)>);

fn collect_grounded_work_urls(
    db: &Connection,
    work: &str,
    actor: &str,
    fully_read_archive_assets: &BTreeSet<String>,
) -> Result<GroundedUrlSets> {
    let mut full_map = BTreeMap::<NormalizedUrl, String>::new();
    let mut base_set = BTreeSet::<(String, String)>::new();
    let mut seen_digests = BTreeSet::<String>::new();
    let mut remaining_budget: usize = 64 * 1024 * 1024;

    // 1. Work brief, amendments, and attached UTF-8 materials.
    let work_rec = store::required(db, "work", work)?;
    collect_urls_from_json(&work_rec.body, None, &mut full_map, &mut base_set);
    if let Some(materials) = work_rec.body["materials"].as_array() {
        for mat in materials {
            for key in ["blob", "object", "reference"] {
                if let Some(r) = mat[key].as_str() {
                    scan_object_digest_urls(
                        db,
                        r,
                        &mut seen_digests,
                        &mut remaining_budget,
                        &mut full_map,
                        &mut base_set,
                    );
                }
            }
        }
    }

    // 2. Operator messages, requirement amendments, acceptances, and human request reports visible to this actor.
    {
        let mut stmt = db.prepare_cached(
            "SELECT o.bytes
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.target IN (?2, '*')
               AND e.kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'human_request_progress')
             ORDER BY e.seq DESC",
        )?;
        let rows = stmt
            .query_map(params![work, actor], |r| r.get::<_, Vec<u8>>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for raw in rows {
            if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                collect_urls_from_json(&val, None, &mut full_map, &mut base_set);
                for key in ["attachments", "files"] {
                    if let Some(items) = val[key].as_array() {
                        for item in items {
                            for field in ["blob", "object", "reference"] {
                                if let Some(r) = item[field].as_str() {
                                    scan_object_digest_urls(
                                        db,
                                        r,
                                        &mut seen_digests,
                                        &mut remaining_budget,
                                        &mut full_map,
                                        &mut base_set,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Completed web.search / web.browse / web.fetch / command.local / command.run /
    //    workspace.open / asset.import receipts & retained objects in this work.
    {
        let mut stmt = db.prepare_cached(
            "SELECT op.bytes, res.bytes
             FROM outbox o
             JOIN objects op ON op.digest = o.operation
             JOIN objects res ON res.digest = o.result
             WHERE o.work = ?1
               AND o.state = 'completed'
             ORDER BY o.rowid DESC",
        )?;
        let rows = stmt
            .query_map([work], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (op_bytes, res_bytes) in rows {
            let Ok(op_val) = serde_json::from_slice::<Value>(&op_bytes) else {
                continue;
            };
            let Some(tool) = op_val["tool"].as_str() else {
                continue;
            };
            if !matches!(
                tool,
                "web.search"
                    | "web.browse"
                    | "web.fetch"
                    | "command.local"
                    | "command.run"
                    | "workspace.open"
                    | "asset.import"
            ) {
                continue;
            }
            let Ok(res_val) = serde_json::from_slice::<Value>(&res_bytes) else {
                continue;
            };
            match tool {
                "web.search" | "web.browse" | "web.fetch" => {
                    if res_val["success"] != true {
                        continue;
                    }
                    collect_urls_from_json(&res_val, None, &mut full_map, &mut base_set);
                    for key in ["reference", "links_reference"] {
                        if let Some(r) = res_val[key].as_str() {
                            scan_object_digest_urls(
                                db,
                                r,
                                &mut seen_digests,
                                &mut remaining_budget,
                                &mut full_map,
                                &mut base_set,
                            );
                        }
                    }
                }
                "workspace.open" => {
                    if res_val["success"] == false {
                        continue;
                    }
                    if let Some(files) = res_val["files"].as_array() {
                        for file in files {
                            if let Some(r) = file["reference"]
                                .as_str()
                                .or_else(|| file["sha256"].as_str())
                            {
                                scan_object_digest_urls(
                                    db,
                                    r,
                                    &mut seen_digests,
                                    &mut remaining_budget,
                                    &mut full_map,
                                    &mut base_set,
                                );
                            }
                        }
                    }
                }
                "asset.import" => {
                    if !res_val["error"].is_null() {
                        continue;
                    }
                    if let Some(blob) = res_val["blob"].as_str() {
                        scan_object_digest_urls(
                            db,
                            blob,
                            &mut seen_digests,
                            &mut remaining_budget,
                            &mut full_map,
                            &mut base_set,
                        );
                    } else if let Some(blob) = res_val["reference"]
                        .as_str()
                        .filter(|r| r.starts_with("asset:"))
                        .and_then(|asset_ref| store::exact(db, asset_ref).ok())
                        .and_then(|rec| rec.body["blob"].as_str().map(str::to_owned))
                    {
                        scan_object_digest_urls(
                            db,
                            &blob,
                            &mut seen_digests,
                            &mut remaining_budget,
                            &mut full_map,
                            &mut base_set,
                        );
                    }
                }
                "command.local" | "command.run" => {
                    let ran = if tool == "command.local" {
                        res_val["result"]["process_started"] == true
                            || res_val["process_started"] == true
                    } else {
                        !res_val["result"]["exit_code"].is_null()
                            || !res_val["exit_code"].is_null()
                            || res_val["result"]["process_succeeded"] == true
                            || res_val["process_succeeded"] == true
                    };
                    if !ran {
                        continue;
                    }
                    collect_urls_from_json(&res_val, Some("intent"), &mut full_map, &mut base_set);
                    for stream in [
                        &res_val["result"]["stdout"],
                        &res_val["result"]["stderr"],
                        &res_val["stdout"],
                        &res_val["stderr"],
                    ] {
                        if let Some(r) = stream["object"]
                            .as_str()
                            .or_else(|| stream["reference"].as_str())
                        {
                            scan_object_digest_urls(
                                db,
                                r,
                                &mut seen_digests,
                                &mut remaining_budget,
                                &mut full_map,
                                &mut base_set,
                            );
                        }
                    }
                    for outputs_val in [&res_val["result"]["outputs"], &res_val["outputs"]] {
                        if let Some(outputs) = outputs_val.as_object() {
                            for entry in outputs.values() {
                                if let Some(r) = entry["object"]
                                    .as_str()
                                    .or_else(|| entry["reference"].as_str())
                                {
                                    scan_object_digest_urls(
                                        db,
                                        r,
                                        &mut seen_digests,
                                        &mut remaining_budget,
                                        &mut full_map,
                                        &mut base_set,
                                    );
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 3b. Completed delegated workcell results & progress events in this work.
    {
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT result_digest
             FROM delegated_tasks
             WHERE work = ?1 AND status = 'completed' AND result_digest IS NOT NULL
             ORDER BY updated DESC",
        ) {
            if let Ok(rows) = stmt.query_map([work], |r| r.get::<_, String>(0)) {
                for digest in rows.flatten() {
                    scan_object_digest_urls(
                        db,
                        &digest,
                        &mut seen_digests,
                        &mut remaining_budget,
                        &mut full_map,
                        &mut base_set,
                    );
                }
            }
        }
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT o.bytes
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.kind IN ('delegated_task_completed', 'delegated_task_progress')
             ORDER BY e.seq DESC",
        ) {
            if let Ok(rows) = stmt.query_map([work], |r| r.get::<_, Vec<u8>>(0)) {
                for raw in rows.flatten() {
                    if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                        collect_urls_from_json(&val, None, &mut full_map, &mut base_set);
                        if let Some(arts) = val.get("artifacts").and_then(Value::as_array) {
                            for art in arts {
                                if let Some(r) = art.get("content_reference").and_then(Value::as_str)
                                {
                                    scan_object_digest_urls(
                                        db,
                                        r,
                                        &mut seen_digests,
                                        &mut remaining_budget,
                                        &mut full_map,
                                        &mut base_set,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Fully-read cross-project archive assets (`asset:...` from earlier works)
    //    so verified URLs from previously saved archive assets count as grounded
    //    without allowing newly drafted assets in this work to self-ground URLs.
    for asset_ref in fully_read_archive_assets {
        let Ok(rec) = store::exact(db, asset_ref) else {
            continue;
        };
        if rec.reference.kind != "asset" || rec.body["work"].as_str() == Some(work) {
            continue;
        }
        if let Some(blob) = rec.body["blob"].as_str() {
            scan_object_digest_urls(
                db,
                blob,
                &mut seen_digests,
                &mut remaining_budget,
                &mut full_map,
                &mut base_set,
            );
        }
    }

    let full_set: BTreeSet<NormalizedUrl> = full_map.into_keys().collect();
    Ok((full_set, base_set))
}

struct PreloadedSnapshotObservations {
    max_accepted_rowid: i64,
    fully_observed: BTreeSet<String>,
    lead_only_seen: BTreeSet<String>,
    fully_read_assets: BTreeSet<String>,
    lead_only_promotable: Vec<(String, String)>,
}

struct PreloadedGroundedUrls {
    work_handle: String,
    max_event_seq: i64,
    completed_outbox_count: i64,
    max_completed_outbox_rowid: i64,
    prior_snapshot_observations: PreloadedSnapshotObservations,
    fully_read_archive_assets: BTreeSet<String>,
    full_set: BTreeSet<NormalizedUrl>,
    base_set: BTreeSet<(String, String)>,
}

struct SnapshotObservationSets<'a> {
    fully_observed: &'a mut BTreeSet<String>,
    lead_only_seen: &'a mut BTreeSet<String>,
    fully_read_assets: &'a mut BTreeSet<String>,
    lead_only_promotable: &'a mut Vec<(String, String)>,
}

fn scan_snapshot_observations(
    actor: &str,
    snap_invocation: &str,
    has_model: bool,
    data: &Value,
    out: &mut SnapshotObservationSets<'_>,
) {
    let fully_observed = &mut *out.fully_observed;
    let lead_only_seen = &mut *out.lead_only_seen;
    let fully_read_assets = &mut *out.fully_read_assets;
    let lead_only_promotable = &mut *out.lead_only_promotable;
    if !has_model || tray::has_context_recovery(data) {
        return;
    }
    fully_observed.insert(format!("experience:{snap_invocation}@1"));
    if let Some(work_ref) = data["work"]["reference"].as_str() {
        fully_observed.insert(work_ref.to_owned());
    }

    for source in context::supplied_resources(data) {
        let val = source.value;
        let is_lead_only = val["lead_only_not_full_read"] == true
            || val["truncated"] == true
            || val["body_complete"] == false
            || val["body_not_supplied"] == true;
        if is_lead_only {
            if let Some(r) = val["reference"].as_str() {
                lead_only_seen.insert(r.to_owned());
            }
            continue;
        }
        // Binary metadata stubs (`asset.read` on non-UTF-8 files without visual
        // image bytes) never supply content and must not grant read credit.
        if val["binary"] == true && !val["image_blob"].is_string() {
            continue;
        }
        if let Some(r) = val["reference"].as_str() {
            fully_observed.insert(r.to_owned());
            if r.starts_with("asset:") {
                fully_read_assets.insert(r.to_owned());
            }
        }
        if let Some(b) = val["metadata"]["blob"].as_str() {
            fully_observed.insert(format!("object:{b}"));
        }
        if let Some(b) = val["image_blob"].as_str() {
            fully_observed.insert(format!("object:{b}"));
        }
        if let Some(r) = val["record"]["reference"].as_str() {
            fully_observed.insert(r.to_owned());
        }
    }

    for event in tray::new_events(data) {
        if event["omitted"] == true {
            continue;
        }
        let exp_ref = event["experience"].as_str();
        if event["kind"] == "tool_result"
            && event["actor"] == actor
            && event["target"] == actor
        {
            let tool = event["body"]["tool"].as_str().unwrap_or("");
            let receipt_ref = event["body"]["result"].as_str();
            let res = &event["supplied_result"];
            if !res.is_object() {
                continue;
            }
            if matches!(tool, "web.browse" | "web.fetch") {
                let body_truncated = res["body_complete"] != true
                    || res["text_truncated"] == true
                    || (tool == "web.fetch"
                        && (res["inline_complete"] == false
                            || (res["inline_complete"] != true
                                && res["lead_only_not_full_read"] == true)));
                let body_ref = res["reference"].as_str();
                if body_truncated {
                    if let Some(r) = body_ref {
                        lead_only_seen.insert(r.to_owned());
                    }
                    if let Some(r) = receipt_ref {
                        lead_only_seen.insert(r.to_owned());
                        if let Some(b) = body_ref {
                            lead_only_promotable.push((r.to_owned(), b.to_owned()));
                        }
                    }
                    if let Some(e) = exp_ref {
                        lead_only_seen.insert(e.to_owned());
                        if let Some(b) = body_ref {
                            lead_only_promotable.push((e.to_owned(), b.to_owned()));
                        }
                    }
                } else {
                    if let Some(e) = exp_ref {
                        fully_observed.insert(e.to_owned());
                    }
                    if let Some(r) = receipt_ref {
                        fully_observed.insert(r.to_owned());
                    }
                    if let Some(r) = body_ref {
                        fully_observed.insert(r.to_owned());
                    }
                }
                if let Some(links_ref) = res["links_reference"].as_str() {
                    if res["links_complete"] == true {
                        fully_observed.insert(links_ref.to_owned());
                    } else {
                        lead_only_seen.insert(links_ref.to_owned());
                    }
                }
            } else if tool == "web.search" {
                if let Some(e) = exp_ref {
                    fully_observed.insert(e.to_owned());
                }
                if let Some(r) = receipt_ref {
                    fully_observed.insert(r.to_owned());
                }
                if let Some(r) = res["reference"].as_str() {
                    if res["results_truncated"] == true {
                        lead_only_seen.insert(r.to_owned());
                    } else {
                        fully_observed.insert(r.to_owned());
                    }
                }
            } else if matches!(tool, "command.local" | "command.run") {
                if let Some(e) = exp_ref {
                    fully_observed.insert(e.to_owned());
                }
                if let Some(r) = receipt_ref {
                    fully_observed.insert(r.to_owned());
                }
                if let Some(r) = res["receipt"].as_str() {
                    fully_observed.insert(r.to_owned());
                }
                for stream in [
                    &res["result"]["stdout"],
                    &res["result"]["stderr"],
                    &res["stdout"],
                    &res["stderr"],
                ] {
                    if !stream.is_object() {
                        continue;
                    }
                    let s_ref = stream["object"]
                        .as_str()
                        .or_else(|| stream["reference"].as_str());
                    let s_lead_only = stream["lead_only_not_full_read"] == true
                        || stream["truncated"] == true
                        || stream["body_complete"] == false
                        || stream["excerpt_complete"] == false;
                    if let Some(sr) = s_ref {
                        if s_lead_only {
                            lead_only_seen.insert(sr.to_owned());
                        } else if stream["text"].is_string()
                            || stream["excerpt"].is_string()
                            || stream["body_complete"] == true
                        {
                            fully_observed.insert(sr.to_owned());
                        }
                    }
                }
            } else {
                if let Some(e) = exp_ref {
                    fully_observed.insert(e.to_owned());
                }
                if let Some(r) = receipt_ref {
                    fully_observed.insert(r.to_owned());
                }
                match tool {
                    "workspace.write" | "workspace.edit" => {
                        if let Some(r) = res["object"]
                            .as_str()
                            .or_else(|| res["reference"].as_str())
                        {
                            fully_observed.insert(r.to_owned());
                        }
                    }
                    "asset.save" => {
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                        if let Some(b) = res["blob"].as_str() {
                            fully_observed.insert(format!("object:{b}"));
                        }
                    }
                    "work.outcome"
                    | "result.review"
                    | "result.deliver"
                    | "human.request"
                    | "human.issue_packet"
                    | "human.withdraw"
                    | "work.propose_agreement"
                    | "work.agreement_position"
                    | "asset.feedback" => {
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                    }
                    "image.read" | "geometry.render" => {
                        if let Some(b) = res["image_blob"].as_str() {
                            fully_observed.insert(format!("object:{b}"));
                        }
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                    }
                    "image.render_svg" if res["image_blob"].is_string() => {
                        if let Some(b) = res["image_blob"].as_str() {
                            fully_observed.insert(format!("object:{b}"));
                        }
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                        if let Some(s) = res["source"].as_str() {
                            fully_observed.insert(s.to_owned());
                        }
                        if let Some(s) = res["source_bytes"].as_str() {
                            fully_observed.insert(s.to_owned());
                        }
                    }
                    "document.render_pdf"
                        if res["success"] == true && res["image_blob"].is_string() =>
                    {
                        if let Some(b) = res["image_blob"].as_str() {
                            fully_observed.insert(format!("object:{b}"));
                        }
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                        if let Some(s) = res["source"].as_str() {
                            fully_observed.insert(s.to_owned());
                        }
                        if let Some(s) = res["source_bytes"].as_str() {
                            fully_observed.insert(s.to_owned());
                        }
                    }
                    "asset.read_zip_text" if res["text_supplied"] == true => {
                        if let Some(r) = res["archive"]["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                        if let Some(s) = res["archive"]["sha256"].as_str() {
                            fully_observed.insert(format!("object:{s}"));
                        }
                    }
                    "geometry.inspect_stl" | "geometry.profile_stl"
                        if res["error"].is_null() && res["mesh"].is_string() =>
                    {
                        if let Some(r) = res["reference"].as_str() {
                            fully_observed.insert(r.to_owned());
                        }
                        if let Some(m) = res["mesh"].as_str() {
                            fully_observed.insert(m.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        } else {
            if let Some(e) = exp_ref {
                fully_observed.insert(e.to_owned());
            }
            if event["kind"] == "package_review" && event["body"]["published_record"].is_string() {
                if let Some(r) = event["body"]["reference"].as_str() {
                    fully_observed.insert(r.to_owned());
                }
            }
            if matches!(
                event["kind"].as_str(),
                Some("delegated_task_completed" | "delegated_consultation")
            ) && event["omitted"] != true
                && event["body"].is_object()
            {
                if let Some(digest) = event["digest"].as_str().filter(|s| !s.trim().is_empty()) {
                    fully_observed.insert(format!("object:{digest}"));
                }
                if let Some(arts) = event["body"]["artifacts"].as_array() {
                    for art in arts {
                        for key in ["content_reference", "reference"] {
                            if let Some(r) = art
                                .get(key)
                                .and_then(Value::as_str)
                                .filter(|s| s.starts_with("object:") || s.starts_with("asset:"))
                            {
                                fully_observed.insert(r.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }

    for um in tray::user_messages(data) {
        if let Some(e) = um["experience"].as_str().filter(|s| !s.trim().is_empty()) {
            fully_observed.insert(e.to_owned());
        }
    }
}

/// Scan every prior accepted snapshot for `(work, actor)` once in Phase 1
/// (`BEGIN DEFERRED`) so Phase 2 (`BEGIN IMMEDIATE`) never rehydrates 150-500 KB
/// snapshots under the SQLite write lock.
fn preload_prior_snapshot_observations(
    db: &Connection,
    work: &str,
    actor: &str,
    after_rowid: i64,
) -> Result<PreloadedSnapshotObservations> {
    let mut fully_observed = BTreeSet::<String>::new();
    let mut lead_only_seen = BTreeSet::<String>::new();
    let mut fully_read_assets = BTreeSet::<String>::new();
    let mut lead_only_promotable: Vec<(String, String)> = Vec::new();
    let mut max_accepted_rowid = after_rowid;

    let snaps: Vec<(i64, String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT rowid, id, snapshot FROM invocations
             WHERE work = ?1 AND actor = ?2 AND state = 'accepted' AND rowid > ?3
             ORDER BY rowid ASC",
        )?;
        let collected = stmt
            .query_map(params![work, actor, after_rowid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    for (rowid, snap_call, digest) in snaps {
        if rowid > max_accepted_rowid {
            max_accepted_rowid = rowid;
        }
        let snap: Value = store::object(db, &digest)?;
        let mut obs = SnapshotObservationSets {
            fully_observed: &mut fully_observed,
            lead_only_seen: &mut lead_only_seen,
            fully_read_assets: &mut fully_read_assets,
            lead_only_promotable: &mut lead_only_promotable,
        };
        scan_snapshot_observations(
            actor,
            &snap_call,
            !snap["model"].is_null(),
            &snap["data"],
            &mut obs,
        );
    }

    Ok(PreloadedSnapshotObservations {
        max_accepted_rowid,
        fully_observed,
        lead_only_seen,
        fully_read_assets,
        lead_only_promotable,
    })
}

fn preload_grounded_work_urls(
    db: &Connection,
    work: &str,
    actor: &str,
    snapshot: &Snapshot,
) -> Result<PreloadedGroundedUrls> {
    let work_handle = store::required(db, "work", work)?.reference.handle();
    let max_event_seq: i64 = db.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work = ?1",
        [work],
        |r| r.get(0),
    )?;
    let (completed_outbox_count, max_completed_outbox_rowid): (i64, i64) = db.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0)
         FROM outbox
         WHERE work = ?1 AND state = 'completed'",
        [work],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let prior_snapshot_observations = preload_prior_snapshot_observations(db, work, actor, 0)?;
    let mut fully_read_archive_assets = prior_snapshot_observations.fully_read_assets.clone();
    let mut cur_observed = BTreeSet::new();
    let mut cur_lead_only = BTreeSet::new();
    let mut cur_promotable = Vec::new();
    let mut obs = SnapshotObservationSets {
        fully_observed: &mut cur_observed,
        lead_only_seen: &mut cur_lead_only,
        fully_read_assets: &mut fully_read_archive_assets,
        lead_only_promotable: &mut cur_promotable,
    };
    scan_snapshot_observations(
        actor,
        &snapshot.invocation,
        snapshot.model.is_some(),
        &snapshot.data,
        &mut obs,
    );
    let (full_set, base_set) =
        collect_grounded_work_urls(db, work, actor, &fully_read_archive_assets)?;
    Ok(PreloadedGroundedUrls {
        work_handle,
        max_event_seq,
        completed_outbox_count,
        max_completed_outbox_rowid,
        prior_snapshot_observations,
        fully_read_archive_assets,
        full_set,
        base_set,
    })
}

/// Returns `true` when an asset's content was retained via `asset.import`
/// (outbox) or `asset.register` (`events` `tool_result`) rather than authored
/// directly by the actor (e.g. `asset.save`). Neither grants self-authorship
/// read credit without genuine content observation.
pub(super) fn is_imported_or_registered_asset(db: &Connection, body: &Value) -> Result<bool> {
    let (Some(origin_call), Some(origin_op)) = (
        body["origin_decision"].as_str(),
        body["origin_operation"].as_str(),
    ) else {
        return Ok(false);
    };
    let imported: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM outbox o JOIN objects op ON op.digest = o.operation
            WHERE o.invocation = ?1
              AND json_valid(CAST(op.bytes AS TEXT))
              AND json_extract(CAST(op.bytes AS TEXT), '$.id') = ?2
              AND json_extract(CAST(op.bytes AS TEXT), '$.tool') = 'asset.import'
        )",
        params![origin_call, origin_op],
        |r| r.get(0),
    )?;
    if imported {
        return Ok(true);
    }
    let registered: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events e JOIN objects ev ON ev.digest = e.digest
            WHERE e.invocation = ?1
              AND e.kind = 'tool_result'
              AND json_valid(CAST(ev.bytes AS TEXT))
              AND json_extract(CAST(ev.bytes AS TEXT), '$.operation') = ?2
              AND json_extract(CAST(ev.bytes AS TEXT), '$.tool') = 'asset.register'
        )",
        params![origin_call, origin_op],
        |r| r.get(0),
    )?;
    Ok(registered)
}

type ObservedEvidenceSets = (
    BTreeSet<String>,
    BTreeSet<String>,
    BTreeSet<String>,
    BTreeMap<String, String>,
);

fn collect_actor_observed_evidence(
    db: &Connection,
    work: &str,
    actor: &str,
    call: &str,
    current_snapshot: &Snapshot,
    preloaded_prior: Option<&PreloadedSnapshotObservations>,
) -> Result<ObservedEvidenceSets> {
    let mut fully_observed = BTreeSet::<String>::new();
    let mut lead_only_seen = BTreeSet::<String>::new();
    let mut fully_read_assets = BTreeSet::<String>::new();
    let mut lead_only_promotable: Vec<(String, String)> = Vec::new();

    // 1. Records and events written earlier in this same turn by this decision.
    {
        let rows: Vec<(String, String, i64, Vec<u8>)> = {
            let mut stmt = db.prepare_cached(
                "SELECT v.kind, v.id, v.revision, o.bytes
                 FROM versions v
                 JOIN objects o ON o.digest = v.digest
                 WHERE v.invocation = ?1",
            )?;
            let collected = stmt
                .query_map([call], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        for (kind, rec_id, rev, raw) in rows {
            let handle = format!("{kind}:{rec_id}@{rev}");
            if kind == "asset" {
                if let Ok(body) = serde_json::from_slice::<Value>(&raw) {
                    let authored = body["last_content_author"].as_str() == Some(actor);
                    if authored && !is_imported_or_registered_asset(db, &body)? {
                        fully_observed.insert(handle);
                        if let Some(blob) = body["blob"].as_str() {
                            fully_observed.insert(format!("object:{blob}"));
                        }
                    }
                }
            } else {
                fully_observed.insert(handle);
            }
        }
        let mut ev_stmt =
            db.prepare_cached("SELECT seq FROM events WHERE invocation = ?1 AND actor = ?2")?;
        for seq in ev_stmt.query_map(params![call, actor], |r| r.get::<_, i64>(0))? {
            fully_observed.insert(format!("experience:event-{}@1", seq?));
        }
    }

    // 2. Non-imported records authored directly by this actor in this work.
    {
        let rows: Vec<(String, String, i64, Vec<u8>)> = {
            let mut stmt = db.prepare_cached(
                "SELECT v.kind, v.id, v.revision, o.bytes
                 FROM versions v
                 JOIN objects o ON o.digest = v.digest
                 WHERE v.kind IN ('asset', 'package_review', 'outcome', 'delivery', 'human_request', 'asset_feedback')
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1",
            )?;
            let collected = stmt
                .query_map([work], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        for (kind, rec_id, rev, raw) in rows {
            let Ok(body) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            let handle = format!("{kind}:{rec_id}@{rev}");
            if kind == "asset" {
                let authored = body["last_content_author"].as_str() == Some(actor);
                if !authored {
                    continue;
                }
                if !is_imported_or_registered_asset(db, &body)? {
                    fully_observed.insert(handle);
                    if let Some(blob) = body["blob"].as_str() {
                        fully_observed.insert(format!("object:{blob}"));
                    }
                }
            } else {
                let is_author = body["author"].as_str() == Some(actor)
                    || body["owner"].as_str() == Some(actor)
                    || body["requester"].as_str() == Some(actor);
                if is_author {
                    fully_observed.insert(handle);
                }
            }
        }
    }

    // 3. Reuse Phase-1 preloaded prior accepted snapshot observations (only scanning
    //    any delta rowids if an accepted invocation landed between Phase 1 and Phase 2),
    //    then scan the in-memory current decision snapshot.
    let cur_max_accepted_rowid: i64 = {
        let mut stmt = db.prepare_cached(
            "SELECT COALESCE(MAX(rowid), 0) FROM invocations
             WHERE work = ?1 AND actor = ?2 AND state = 'accepted'",
        )?;
        stmt.query_row(params![work, actor], |r| r.get(0))?
    };
    let delta_after_rowid = if let Some(pre) = preloaded_prior {
        fully_observed.extend(pre.fully_observed.iter().cloned());
        lead_only_seen.extend(pre.lead_only_seen.iter().cloned());
        fully_read_assets.extend(pre.fully_read_assets.iter().cloned());
        lead_only_promotable.extend(pre.lead_only_promotable.iter().cloned());
        pre.max_accepted_rowid
    } else {
        0
    };
    if cur_max_accepted_rowid > delta_after_rowid {
        let extra = preload_prior_snapshot_observations(db, work, actor, delta_after_rowid)?;
        fully_observed.extend(extra.fully_observed);
        lead_only_seen.extend(extra.lead_only_seen);
        fully_read_assets.extend(extra.fully_read_assets);
        lead_only_promotable.extend(extra.lead_only_promotable);
    }
    let mut obs = SnapshotObservationSets {
        fully_observed: &mut fully_observed,
        lead_only_seen: &mut lead_only_seen,
        fully_read_assets: &mut fully_read_assets,
        lead_only_promotable: &mut lead_only_promotable,
    };
    scan_snapshot_observations(
        actor,
        &current_snapshot.invocation,
        current_snapshot.model.is_some(),
        &current_snapshot.data,
        &mut obs,
    );

    let mut lead_only_targets = BTreeMap::<String, String>::new();
    for (handle, body_ref) in &lead_only_promotable {
        lead_only_targets.insert(handle.clone(), body_ref.clone());
    }
    // Close loophole: reading only an event/receipt metadata envelope via
    // asset.read must never bypass lead_only_promotable; strip every truncated
    // lead handle before promoting only those whose retained body was genuinely
    // observed in full.
    for handle in lead_only_targets.keys() {
        fully_observed.remove(handle);
    }

    // Promote truncated web event/receipt handles only when the actor later read
    // that exact retained body object in full.
    for (handle, body_ref) in lead_only_promotable {
        if fully_observed.contains(&body_ref) {
            fully_observed.insert(handle);
        }
    }

    Ok((
        fully_observed,
        lead_only_seen,
        fully_read_assets,
        lead_only_targets,
    ))
}

#[derive(Clone, Debug, Default)]
struct DeliveryVerificationMeta {
    unresolved_concerns: Vec<Value>,
    failed_checks: Vec<Value>,
}

impl DeliveryVerificationMeta {
    fn verification_status(&self) -> &'static str {
        match (!self.unresolved_concerns.is_empty(), !self.failed_checks.is_empty()) {
            (false, false) => "clean",
            (true, false) => "unresolved_concerns",
            (false, true) => "failed_checks",
            (true, true) => "unresolved_concerns_and_failed_checks",
        }
    }

    fn has_findings(&self) -> bool {
        !self.unresolved_concerns.is_empty() || !self.failed_checks.is_empty()
    }
}

fn parse_asset_id_from_handle(handle: &str) -> Option<&str> {
    let rest = handle.trim().strip_prefix("asset:")?;
    let (id, rev) = rest.rsplit_once('@')?;
    if id.is_empty() || rev.is_empty() || !rev.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(id)
}

fn validate_grounded_delivery(
    db: &Connection,
    snapshot: &Snapshot,
    declared: &tools::Deliver,
    preloaded_grounded_urls: Option<&PreloadedGroundedUrls>,
    aliasable_asset_op_ids: &[&str],
) -> Result<DeliveryVerificationMeta> {
    let work = &snapshot.work;
    let actor = &snapshot.actor;
    let call = &snapshot.invocation;

    // 1. Scoped shared-record delivery freshness fence (excluding deliveries
    //    written earlier in this same decision so same-turn multi-delivery succeeds).
    let current_delivery_head: Option<i64> = db.query_row(
        "SELECT MAX(v.rowid)
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'delivery'
           AND (v.invocation IS NULL OR v.invocation != ?2)
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1",
        params![work, call],
        |r| r.get(0),
    )?;
    if snapshot.work_delivery_head != current_delivery_head {
        let mut stmt = db.prepare_cached(
            "SELECT o.bytes
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'delivery'
               AND v.rowid > ?3
               AND (v.invocation IS NULL OR v.invocation != ?2)
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
             ORDER BY v.rowid ASC",
        )?;
        let newer_bytes: Vec<Vec<u8>> = stmt
            .query_map(
                params![work, call, snapshot.work_delivery_head.unwrap_or(0)],
                |r| r.get::<_, Vec<u8>>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !newer_bytes.is_empty() {
            let mut has_conflict =
                matches!(declared.scope, tools::DeliveryScope::ClaimedComplete);
            let mut newer_asset_ids = BTreeSet::<String>::new();
            let mut newer_paths = BTreeSet::<String>::new();
            if !has_conflict {
                for raw in &newer_bytes {
                    let Ok(body) = serde_json::from_slice::<Value>(raw) else {
                        has_conflict = true;
                        break;
                    };
                    if body["owner"].as_str() == Some(actor.as_str())
                        || body["scope"].as_str() == Some("claimed_complete")
                    {
                        has_conflict = true;
                        break;
                    }
                    for art in body["artifacts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        match store::exact(db, art) {
                            Ok(rec) => {
                                newer_asset_ids.insert(rec.reference.id);
                                if let Some(p) = rec.body["path"].as_str() {
                                    newer_paths.insert(p.to_owned());
                                }
                            }
                            Err(_) => {
                                if let Some(aid) = parse_asset_id_from_handle(art) {
                                    newer_asset_ids.insert(aid.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            if !has_conflict && (!newer_asset_ids.is_empty() || !newer_paths.is_empty()) {
                for art in &declared.artifacts {
                    match store::exact(db, art) {
                        Ok(rec) => {
                            if newer_asset_ids.contains(&rec.reference.id)
                                || rec
                                    .body["path"]
                                    .as_str()
                                    .is_some_and(|p| newer_paths.contains(p))
                            {
                                has_conflict = true;
                                break;
                            }
                        }
                        Err(_) => {
                            if let Some(aid) = parse_asset_id_from_handle(art) {
                                if newer_asset_ids.contains(aid) {
                                    has_conflict = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if has_conflict {
                return Err(Box::new(ConcurrentDeliveryConflict(
                    "A newer conflicting delivery was recorded in this activity after your input snapshot was prepared; inspect the latest delivery (work.deliveries / asset.read) before issuing another delivery".into(),
                )));
            }
        }
    }

    // 2. Partial deliveries must state what remains; claimed_complete deliveries must not.
    if matches!(declared.scope, tools::DeliveryScope::Partial)
        && !declared
            .remaining
            .iter()
            .any(|r| outcome::is_substantive_remaining_text(r))
    {
        return Err(failure(
            "A partial delivery (scope: \"partial\") must include at least one nonblank item in remaining describing what is still unfinished",
        ));
    }
    if matches!(declared.scope, tools::DeliveryScope::ClaimedComplete)
        && declared
            .remaining
            .iter()
            .any(|r| outcome::is_substantive_remaining_text(r))
    {
        return Err(failure(
            "A claimed_complete delivery (scope: \"claimed_complete\") must have an empty remaining list (use scope: \"partial\" while work remains)",
        ));
    }

    // Resolve candidate artifacts -> (path -> blob_sha256) and exact revisions.
    let candidate_paths = package_paths_with_aliases(db, &declared.artifacts, aliasable_asset_op_ids)?;
    let mut candidate_path_blobs = BTreeMap::<String, String>::new();
    let mut candidate_revisions = BTreeSet::<String>::new();
    for (path, asset_ref) in &candidate_paths {
        let rec = store::exact(db, asset_ref)?;
        let blob = rec.body["blob"]
            .as_str()
            .ok_or_else(|| failure("Delivered asset is missing its content blob"))?
            .to_owned();
        candidate_path_blobs.insert(path.to_string_lossy().into_owned(), blob);
        candidate_revisions.insert(asset_ref.clone());
    }

    // 3. Reject exact duplicate (path -> blob_sha256) deliveries in this work.
    for prior in store::in_work(db, "delivery", work)? {
        let mut prior_path_blobs = BTreeMap::<String, String>::new();
        let mut valid_prior = true;
        for art in prior.body["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            match store::exact(db, art) {
                Ok(rec) => {
                    if let (Some(p), Some(b)) =
                        (rec.body["path"].as_str(), rec.body["blob"].as_str())
                    {
                        prior_path_blobs.insert(p.to_owned(), b.to_owned());
                    } else {
                        valid_prior = false;
                        break;
                    }
                }
                Err(_) => {
                    valid_prior = false;
                    break;
                }
            }
        }
        let prior_scope = prior.body["scope"].as_str().unwrap_or("");
        let is_scope_upgrade = prior_scope == "partial"
            && matches!(declared.scope, tools::DeliveryScope::ClaimedComplete);
        if valid_prior
            && !prior_path_blobs.is_empty()
            && prior_path_blobs == candidate_path_blobs
            && !is_scope_upgrade
        {
            return Err(failure(format!(
                "Duplicate delivery rejected: these exact artifact paths and content hashes were already delivered in {} (owner: {}, scope: {}). Revise the artifacts rather than re-delivering identical bytes.",
                prior.reference.handle(),
                prior.body["owner"].as_str().unwrap_or("unknown"),
                prior_scope,
            )));
        }
    }

    // 4. Candid verification metadata (Crossroad 10 / Ch. V):
    //    Peer criticism ("concern" package_review) and failed receiving checks
    //    NEVER automatically veto or block a delivery from being issued.
    //    Record them candidly on the delivery metadata so the Delivery Desk
    //    and user always see the unmasked truth.
    let mut verification = DeliveryVerificationMeta::default();
    let receiving_checks = super::commands::local::receiving::latest(db, work)?;
    for (prior_handle, check_view) in receiving_checks {
        if check_view["run_succeeded"] != false {
            continue;
        }
        let Ok(prior) = store::exact(db, &prior_handle) else {
            continue;
        };
        let prior_revs: BTreeSet<String> = prior.body["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if !prior_revs.is_empty() && prior_revs.is_subset(&candidate_revisions) {
            verification.failed_checks.push(json!({
                "delivery": prior_handle,
                "event": check_view["event"],
                "actor": check_view["actor"],
                "receipt": check_view["receipt"],
                "exit_code": check_view["exit_code"],
                "process_started": check_view["process_started"],
                "run_succeeded": false,
            }));
        }
    }

    {
        let mut stmt = db.prepare_cached(
            "SELECT v.id, v.revision, o.bytes
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'package_review'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
             ORDER BY v.rowid ASC",
        )?;
        let rows = stmt
            .query_map([work], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut latest_verdicts =
            BTreeMap::<(String, String, Vec<String>), (String, String, String, String)>::new();
        for (rev_id, rev_num, raw) in rows {
            let Ok(body) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            let reviewed_revs: BTreeSet<String> = body["subject"]["members"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, member)| member["reference"].as_str().map(str::to_owned))
                .collect();
            if reviewed_revs.is_empty() || !reviewed_revs.is_subset(&candidate_revisions) {
                continue;
            }
            let author = body["author"].as_str().unwrap_or("").to_owned();
            let criterion = body["criterion"].as_str().unwrap_or("").to_owned();
            let verdict = body["verdict"].as_str().unwrap_or("").to_owned();
            let finding = body["finding"].as_str().unwrap_or("").to_owned();
            let handle = format!("package_review:{rev_id}@{rev_num}");
            let reviewed_revs_key: Vec<String> = reviewed_revs.into_iter().collect();
            latest_verdicts.insert(
                (author, criterion.trim().to_ascii_lowercase(), reviewed_revs_key),
                (verdict, handle, criterion, finding),
            );
        }
        for ((author, _, _), (verdict, review_handle, criterion, finding)) in latest_verdicts {
            if verdict == "concern" {
                verification.unresolved_concerns.push(json!({
                    "review": review_handle,
                    "author": author,
                    "criterion": criterion,
                    "verdict": verdict,
                    "finding": finding,
                }));
            }
        }
    }

    // 5. Leads != Read Pages: every delivered artifact and cited evidence handle
    //    must have been authored directly (asset.save) or genuinely observed/read.
    let (fully_observed, lead_only_seen, fully_read_assets, lead_only_targets) =
        collect_actor_observed_evidence(
            db,
            work,
            actor,
            call,
            snapshot,
            preloaded_grounded_urls.map(|p| &p.prior_snapshot_observations),
        )?;
    for (path, asset_ref) in &candidate_paths {
        let path_str = path.to_string_lossy();
        let blob_ref = candidate_path_blobs
            .get(path_str.as_ref())
            .map(|b| format!("object:{b}"));
        let artifact_observed = fully_observed.contains(asset_ref)
            || blob_ref
                .as_deref()
                .is_some_and(|b| fully_observed.contains(b));
        if !artifact_observed {
            return Err(failure(format!(
                "Delivered artifact {asset_ref:?} ({path_str}) was neither authored directly via asset.save nor observed/read by you in an earlier turn of this activity (unread asset.import, asset.register, peer assets, and binary metadata stubs do not count as read, and same-turn asset.read outputs arrive on the next turn). Inspect its actual content in an earlier turn first (asset.read for text/images, document.render_pdf for PDFs, asset.read_zip_text for ZIPs, or geometry.inspect_stl/profile_stl for STLs) before delivering it."
            )));
        }
    }
    for ev in &declared.evidence {
        let asset_blob_observed = ev.starts_with("asset:")
            && !lead_only_seen.contains(ev)
            && store::exact(db, ev)
                .ok()
                .and_then(|rec| {
                    rec.body["blob"]
                        .as_str()
                        .map(|b| format!("object:{b}"))
                })
                .is_some_and(|b| fully_observed.contains(&b));
        if !fully_observed.contains(ev) && !asset_blob_observed {
            if let Some(body_ref) = lead_only_targets.get(ev) {
                return Err(failure(format!(
                    "Evidence handle {ev:?} is a truncated lead/preview (lead_only_not_full_read: true). Do NOT call asset.read on {ev:?} (that returns only the event/receipt metadata envelope); read its full retained body via asset.read({{\"reference\": {body_ref:?}}}) (or add {body_ref:?} to next_context.references) in an earlier turn (same-turn asset.read outputs arrive on the next turn) before citing {body_ref:?} (or {ev:?}) in result.deliver.evidence."
                )));
            }
            if lead_only_seen.contains(ev) {
                return Err(failure(format!(
                    "Evidence handle {ev:?} was only observed as a truncated lead/preview (lead_only_not_full_read: true), not read in full; inspect its full retained content via asset.read or next_context.references in an earlier turn (same-turn asset.read outputs arrive on the next turn) before citing it in result.deliver.evidence"
                )));
            }
            return Err(failure(format!(
                "Evidence handle {ev:?} was never observed or read by you in an earlier turn of this activity (unopened handles, directory listings, peer leads, and metadata stubs are not read evidence, and same-turn asset.read outputs arrive on the next turn); read it via asset.read or next_context.references in an earlier turn first, or remove it from result.deliver.evidence"
            )));
        }
    }

    // 6. Authentic URL grounding & non-empty evidence when external URLs appear in delivered artifacts.
    let mut delivered_urls = BTreeMap::<NormalizedUrl, String>::new();
    let mut dummy_base = BTreeSet::<(String, String)>::new();
    for blob in candidate_path_blobs.values() {
        let size: Option<i64> = db
            .query_row(
                "SELECT length(bytes) FROM objects WHERE digest=?1",
                [blob],
                |r| r.get(0),
            )
            .optional()?;
        if size.is_some_and(|n| n > 0 && n <= 16 * 1024 * 1024) {
            let bytes = store::bytes(db, blob)?;
            if let Ok(text) = std::str::from_utf8(&bytes) {
                collect_urls_from_str(text, true, &mut delivered_urls, &mut dummy_base);
            }
        }
    }

    if !delivered_urls.is_empty() {
        let find_ungrounded = |full: &BTreeSet<NormalizedUrl>,
                               base: &BTreeSet<(String, String)>|
         -> Vec<String> {
            let mut missing = Vec::new();
            for (norm, raw) in &delivered_urls {
                let ok = if norm.query.is_some() {
                    full.contains(norm)
                } else {
                    base.contains(&(norm.host.clone(), norm.path.clone()))
                };
                if !ok {
                    missing.push(raw.clone());
                }
            }
            missing
        };

        let ungrounded = if let Some(pre) = preloaded_grounded_urls.filter(|pre| {
            pre.fully_read_archive_assets == fully_read_assets
                && store::required(db, "work", work)
                    .ok()
                    .is_some_and(|w| w.reference.handle() == pre.work_handle)
        }) {
            let initial_missing = find_ungrounded(&pre.full_set, &pre.base_set);
            if initial_missing.is_empty() {
                initial_missing
            } else {
                // Only re-scan under the write lock if a concurrent event or
                // completed outbox row landed between Phase 1 and Phase 2.
                let cur_max_event_seq: i64 = db.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work = ?1",
                    [work],
                    |r| r.get(0),
                )?;
                let (cur_completed_count, cur_max_completed_rowid): (i64, i64) = db.query_row(
                    "SELECT COUNT(*), COALESCE(MAX(rowid), 0)
                     FROM outbox
                     WHERE work = ?1 AND state = 'completed'",
                    [work],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if cur_max_event_seq == pre.max_event_seq
                    && cur_completed_count == pre.completed_outbox_count
                    && cur_max_completed_rowid == pre.max_completed_outbox_rowid
                {
                    initial_missing
                } else {
                    let (grounded_full, grounded_base) =
                        collect_grounded_work_urls(db, work, actor, &fully_read_assets)?;
                    find_ungrounded(&grounded_full, &grounded_base)
                }
            }
        } else {
            let (grounded_full, grounded_base) =
                collect_grounded_work_urls(db, work, actor, &fully_read_assets)?;
            find_ungrounded(&grounded_full, &grounded_base)
        };

        if !ungrounded.is_empty() {
            let sample: Vec<&str> = ungrounded.iter().take(5).map(String::as_str).collect();
            let more = if ungrounded.len() > 5 {
                format!(" (+{} more)", ungrounded.len() - 5)
            } else {
                String::new()
            };
            return Err(failure(format!(
                "Delivered artifact(s) contain unverified external URL(s) not grounded in this work's brief, operator messages, fully-read cross-project archive assets, or completed web/command receipts: {}{more}. Verify each URL with web.browse/web.fetch, remove unverified URLs, or mark unverified lines with [unverified premise]. If verification was blocked by a login wall, CAPTCHA, or bot check, delegate live browser inspection via workcell.dispatch(surface: \"gemini_web_agent\", mode: \"agent\") or escalate via human.request instead of citing unverified URLs.",
                sample.join(", ")
            )));
        }
        if declared.evidence.is_empty() {
            return Err(failure(
                "result.deliver requires non-empty evidence citing the observed retained handles (such as object:<sha256>, experience:event-<seq>@1, or asset:<id>@<rev>) whenever external URLs appear in the delivered artifacts",
            ));
        }
    }

    // 7. Secret hygiene gate: scan delivery prose, dispatch slips, URL userinfo,
    //    and every delivered artifact's bytes (including ZIP members).
    {
        let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
        let mut report = crate::secret_hygiene::ScanReport::default();
        scan_text_hygiene("result.deliver.title", &declared.title, &live, &mut report);
        scan_text_hygiene(
            "result.deliver.supported_use",
            &declared.supported_use,
            &live,
            &mut report,
        );
        for (i, item) in declared.remaining.iter().enumerate() {
            scan_text_hygiene(
                &format!("result.deliver.remaining[{i}]"),
                item,
                &live,
                &mut report,
            );
        }
        for (i, slip) in declared.dispatches.iter().enumerate() {
            scan_text_hygiene(
                &format!("result.deliver.dispatches[{i}].recipient"),
                &slip.recipient,
                &live,
                &mut report,
            );
            scan_text_hygiene(
                &format!("result.deliver.dispatches[{i}].instructions"),
                &slip.instructions,
                &live,
                &mut report,
            );
        }
        for (path, asset_ref) in &candidate_paths {
            let path_str = path.to_string_lossy();
            if let Some(blob) = candidate_path_blobs.get(path_str.as_ref()) {
                let bytes = store::bytes(db, blob)?;
                scan_bytes_hygiene(
                    &format!("delivery artifact {path_str} ({asset_ref})"),
                    &bytes,
                    &live,
                    &mut report,
                );
            }
        }
        if !report.is_clean() {
            return Err(failure(report.format_block_error(
                "result.deliver",
                "Remove or redact credentials, API keys, private keys, live provider tokens, and URL userinfo (user:pass@) from delivered artifacts and delivery prose before issuing.",
            )));
        }
    }

    Ok(verification)
}

/// Language-agnostic Unicode text normalizer: lowercases Unicode characters,
/// strips inline markdown emphasis/code delimiters (`*`, `_`, `` ` ``), and
/// collapses whitespace into single ASCII spaces.
fn normalize_reply_unicode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = true;
    for ch in text.chars() {
        if matches!(ch, '*' | '_' | '`') {
            continue;
        }
        if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            last_was_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Deterministic voice-separation guard: reject self-addressing openings
/// (`"<own_label>,"` / `"<own_id>,"` / `"<own_label>:"` / `"<own_id>:"`) and
/// normalized verbatim echoes (len >= 40) of visible peer messages or the
/// actor's own unanswered replies to `recipient`.
fn check_voice_echo_and_self_address(
    db: &Connection,
    work: &str,
    persona: &Persona,
    recipient: &str,
    text: &str,
    surface: &str,
) -> Result<()> {
    let trimmed_lower = text.trim_start().to_lowercase();
    let own_label = persona.label.trim().to_lowercase();
    let own_id = persona.id.trim().to_lowercase();
    let self_addressed = (!own_label.is_empty()
        && (trimmed_lower.starts_with(&format!("{own_label},"))
            || trimmed_lower.starts_with(&format!("{own_label}:"))))
        || (!own_id.is_empty()
            && (trimmed_lower.starts_with(&format!("{own_id},"))
                || trimmed_lower.starts_with(&format!("{own_id}:"))));
    if self_addressed {
        return Err(failure(format!(
            "{surface} rejected: your text opens by addressing yourself ({} / {}). You ARE {} — address the user or a colleague instead, not yourself.",
            persona.label, persona.id, persona.label
        )));
    }
    let normalized = normalize_reply_unicode(text);
    if normalized.len() >= 40 {
        let recent_peers: Vec<(String, String)> = {
            let mut stmt = db.prepare_cached(
                "SELECT e.actor, e.digest
                 FROM events e
                 WHERE e.work = ?1
                   AND e.actor != ?2
                   AND e.target IN (?2, 'user', '*')
                   AND e.kind IN ('reply', 'message')
                 ORDER BY e.seq DESC
                 LIMIT 20",
            )?;
            let rows = stmt
                .query_map(params![work, persona.id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for (peer_actor, digest) in recent_peers {
            if let Ok(body) = store::object::<Value>(db, &digest) {
                if let Some(peer_text) = body["text"].as_str() {
                    if normalize_reply_unicode(peer_text) == normalized {
                        return Err(failure(format!(
                            "{surface} rejected: verbatim echo of peer {peer_actor}'s recent message. Write in your own voice as {} (id: {}), or set reply: null if you have nothing new to add.",
                            persona.label, persona.id
                        )));
                    }
                }
            }
        }
        let latest_inbound_seq: i64 = if recipient == "user" {
            let mut stmt = db.prepare_cached(
                "SELECT COALESCE(MAX(seq), 0) FROM events
                 WHERE work = ?1
                   AND target IN (?2, '*')
                   AND kind IN (
                       'user_message',
                       'requirements_amended',
                       'user_acceptance',
                       'explicit_resume',
                       'human_request_progress',
                       'activity_reopened'
                   )",
            )?;
            stmt.query_row(params![work, persona.id], |r| r.get(0))?
        } else {
            let mut stmt = db.prepare_cached(
                "SELECT COALESCE(MAX(seq), 0) FROM events
                 WHERE work = ?1
                   AND (
                       (actor = ?3 AND target IN (?2, '*'))
                       OR (
                           target IN (?2, '*')
                           AND kind IN ('user_message', 'requirements_amended', 'explicit_resume')
                       )
                   )",
            )?;
            stmt.query_row(params![work, persona.id, recipient], |r| r.get(0))?
        };
        let own_unanswered: Vec<String> = {
            let mut stmt = db.prepare_cached(
                "SELECT e.digest
                 FROM events e
                 WHERE e.work = ?1
                   AND e.actor = ?2
                   AND e.target = ?3
                   AND e.seq > ?4
                   AND e.kind IN ('reply', 'message')
                 ORDER BY e.seq DESC
                 LIMIT 20",
            )?;
            let rows = stmt
                .query_map(
                    params![work, persona.id, recipient, latest_inbound_seq],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for digest in own_unanswered {
            if let Ok(body) = store::object::<Value>(db, &digest) {
                if let Some(own_text) = body["text"].as_str() {
                    if normalize_reply_unicode(own_text) == normalized {
                        return Err(failure(format!(
                            "{surface} rejected: verbatim echo of your own unanswered message to {recipient}. Set reply: null if you have nothing new to add, or write a genuinely new update."
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn require_active_peer_participation(
    db: &Connection,
    snapshot: &Snapshot,
    work: &str,
    actor: &str,
    target: &str,
    is_root_activity: bool,
    field_prefix: &str,
) -> Result<Participation> {
    let key = format!("{work}/{target}");
    // Check active participation FIRST so if a persona shares a name with the
    // host operator, the real participating persona still resolves as a peer.
    let target_record = match store::head(db, "participation", &key)? {
        Some(record) => record,
        None => {
            let mut active_peers: Vec<String> = store::in_work(db, "participation", work)?
                .into_iter()
                .filter_map(|rec| decode::<Participation>(&rec.body).ok())
                .filter(|p| {
                    p.persona != actor
                        && !p.declined
                        && p.departure.is_none()
                        && p.closed_by_activity.is_none()
                })
                .map(|p| p.persona)
                .collect();
            active_peers.sort();
            active_peers.dedup();

            let is_human_requester = (is_root_activity
                && (store::head(db, "work", work)?
                    .and_then(|rec| rec.body["requester"].as_str().map(|r| r == target))
                    .unwrap_or(false)
                    || snapshot.data["work"]["record"]["requester"].as_str() == Some(target)))
                || tray::reply_targets(&snapshot.data).iter().any(|t| {
                    t["recipient_for_reply"].as_str() == Some("user")
                        && t["author"].as_str() == Some(target)
                })
                || super::experience::reply_targets(db, actor, work)?
                    .iter()
                    .any(|t| {
                        t["recipient_for_reply"].as_str() == Some("user")
                            && t["author"].as_str() == Some(target)
                    });
            if is_human_requester {
                return Err(failure(format!(
                    "{field_prefix} cannot target \"{target}\": \"{target}\" is the human requester, not an invited peer persona; use top-level \"reply\" (not peer.message) to respond to the human requester. Active peers: {active_peers:?}"
                )));
            }
            if store::head(db, "persona", target)?.is_some() {
                return Err(failure(format!(
                    "{field_prefix} cannot target \"{target}\": \"{target}\" is not an active participant in this activity. Active peers: {active_peers:?}"
                )));
            }
            return Err(failure(format!(
                "{field_prefix} cannot target \"{target}\": missing participation:{key}. Active peers: {active_peers:?}"
            )));
        }
    };
    let target_part: Participation = decode(&target_record.body)?;
    if target_part.declined
        || target_part.departure.is_some()
        || target_part.closed_by_activity.is_some()
    {
        return Err(failure(format!(
            "{field_prefix} cannot target {target}: that participation is declined, departed, or closed"
        )));
    }
    Ok(target_part)
}

fn internal(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &mut Persona,
    part: &mut Participation,
    operation: &Operation,
    operations: &[Operation],
    preloaded_grounded_urls: Option<&PreloadedGroundedUrls>,
) -> Result<Value> {
    let input = &operation.input;
    let actor = &snapshot.actor;
    let work = &snapshot.work;
    let call = &snapshot.invocation;
    let contract = FeatureContract::standard();
    match operation.tool.as_str() {
        "tools.search" => {
            let q: tools::Search = decode(input)?;
            let hits = tools::NAMES
                .iter()
                .filter_map(|(name, purpose)| {
                    match tools::matches(&q, &format!("{name} {purpose}")) {
                        Ok(true) => Some(Ok(tools::summary(name, purpose))),
                        Ok(false) => None,
                        Err(e) => Some(Err(e)),
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            let total = hits.len();
            let items: Vec<_> = hits.into_iter().skip(q.offset).take(q.page_size).collect();
            if total == 0 {
                Ok(json!({
                    "total": 0,
                    "offset": q.offset,
                    "items": items,
                    "note": "tools.search only searches built-in runtime tool names/descriptions (not the internet). For live internet search, call web.search(query: ...); to open a webpage, call web.browse(url: ...)."
                }))
            } else {
                Ok(json!({"total": total, "offset": q.offset, "items": items}))
            }
        }
        "tools.describe" => {
            let x: tools::Describe = decode(input)?;
            // Ephemeral inspection: only tools explicitly placed in next_context.tools persist.
            Ok(
                json!({"tools":x.names.iter().map(|n|tools::describe(n)).collect::<Result<Vec<_>>>()?}),
            )
        }
        "development.update" => super::development::update(db,snapshot,decode(input)?),
        "development.close" => super::development::close(db,snapshot,decode(input)?),
        "development.search" => {
            let query:tools::Search=decode(input)?;
            let mut matches=Vec::new();
            for item in super::development::index(db,actor)? {
                if tools::matches(&query,&item.to_string())? { matches.push(item); }
            }
            Ok(json!({"total":matches.len(),"items":matches.into_iter().skip(query.offset).take(query.page_size).collect::<Vec<_>>()}))
        }
        "work.briefs" => Ok(serde_json::to_value(super::briefs::search(db, actor, &decode(input)?)?)?),
        "experience.search" => super::experience::search(db, actor, &decode(input)?),
        "experience.images" => Ok(serde_json::to_value(super::visual_history::search(db, actor, &decode(input)?)?)?),
        "history.search" => {
            let query: tools::Search = decode(input)?;
            let acceptance_seq = store::latest_acceptance_seq(db, work, actor)?;
            let mut statement = db.prepare_cached(
                "SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created,i.snapshot,i.response,i.receipt
                 FROM events e
                 LEFT JOIN invocations i ON i.id=e.invocation AND i.actor=?2
                 WHERE e.work=?1
                   AND (
                     e.actor=?2
                     OR e.target=?2
                     OR (
                       e.target='user'
                       AND e.kind IN ('reply','message')
                       AND e.invocation IS NOT NULL
                       AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?2 AND j.kind='invitation')
                     )
                     OR (
                       e.target='*'
                       AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?2 AND j.kind='invitation' AND j.seq<=e.seq)
                       AND (
                         e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                         OR (?3 IS NOT NULL AND e.seq>=?3)
                       )
                     )
                   )
                 ORDER BY e.seq DESC",
            )?;
            let rows = statement
                .query_map(params![work, actor, acceptance_seq], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut hits = Vec::new();
            for (
                seq,
                author,
                target,
                kind,
                digest,
                invocation,
                created,
                request,
                response,
                receipt,
            ) in rows
            {
                let body: Value = store::object(db, &digest)?;
                let searchable = format!(
                    "{seq} {author} {target} {kind} {} {}",
                    invocation.as_deref().unwrap_or(""),
                    serde_json::to_string(&body)?
                );
                if tools::matches(&query, &searchable)? {
                    let object = |digest: Option<String>| digest.map(|d| format!("object:{d}"));
                    hits.push(json!({"event":seq,"experience":format!("experience:event-{seq}@1"),"work":work,"actor":author,"target":target,"kind":kind,"created_unix":created,
                        "body_reference":format!("object:{digest}"),"invocation":invocation,"request_reference":object(request),
                        "response_reference":object(response),"provider_receipt_reference":object(receipt),
                        "tool":body["tool"],"operation":body["operation"],"tool_result_reference":body["result"]}));
                }
            }
            Ok(
                json!({"total":hits.len(),"offset":query.offset,"items":hits.into_iter().skip(query.offset).take(query.page_size).collect::<Vec<_>>(),"body_supplied":false,"scope":"Events you sent or received in this activity. Read an experience handle with asset.read for the attributed exchange and its body."}),
            )
        }
        "asset.history" => super::asset_history::shared(db,&decode(input)?),
        "asset.deliveries" => {
            let query: super::asset_history::Lookup = decode(input)?;
            super::asset_history::deliveries(db, &query.reference, query.offset, query.page_size)
        }
        "asset.list" => super::discovery::folder(db,&decode(input)?),
        "asset.search" => super::discovery::catalog_for(db, Some(actor), &decode(input)?),
        "asset.find" => super::discovery::find(db,Some(actor),&decode(input)?),
        "asset.zip_members" => decode::<super::issued_zip::Members>(input)?.inspect(db,Some(actor)),
        "asset.read_zip_text" => decode::<super::issued_zip::MemberText>(input)?.inspect(db,Some(actor)),
        "asset.compare_zips" => super::issued_zip::compare_registered(db,actor,&decode(input)?),
        "asset.read" | "persona.read" => {
            let x: tools::Read = decode(input)?;
            if persona.model.is_none() {
                context::bootstrap_reference(db, actor, &x.reference)?;
            }
            context::read_for(db, Some(actor), &x.reference, x.start, x.end).map_err(|error| {
                let hint = closest_object_hint(
                    db,
                    persona.model.is_some().then_some(actor.as_str()),
                    &x.reference,
                    &snapshot.supplied_references,
                );
                if hint.is_empty() {
                    error
                } else {
                    failure(format!("{error}{hint}"))
                }
            })
        }
        "asset.save" => {
            let x: tools::Save = decode(input)?;
            let trimmed = x.text.trim();
            if (trimmed.starts_with('$')
                && trimmed.len() > 1
                && trimmed.len() <= 64
                && !trimmed.contains(char::is_whitespace))
                || trimmed.starts_with("workspace.write(")
                || trimmed.starts_with("$workspace.write(")
                || trimmed.starts_with("workspace.edit(")
                || trimmed.starts_with("$workspace.edit(")
            {
                return Err(failure(
                    "asset.save.text takes literal UTF-8 content, not an operation alias or workspace.write(...) expression; pass the full text directly (or use asset.register / asset.import on a subsequent turn).",
                ));
            }
            let blob = store::put_bytes(db, "text/plain; charset=utf-8", x.text.as_bytes())?;
            let r = save_asset_with_supplied(
                db,
                actor,
                call,
                &operation.id,
                &x.path,
                x.base.as_deref(),
                &blob,
                &x.cues,
                &x.qualifications,
                x.resource.as_ref(),
                x.pegboard.as_ref(),
                &snapshot.supplied_references,
            )?;
            let handle = r.handle();
            Ok(json!({
                "reference": handle,
                "blob": blob,
                "bytes": x.text.len(),
                "host_file_written": false,
                "storage": "studio_asset_library",
                "read_via": format!("asset.read(\"{handle}\")"),
            }))
        }
        "asset.register" => {
            let x: tools::Register = decode(input)?;
            if !x.reference.starts_with("object:") {
                return Err(failure(
                    "Register the exact object:<sha256> reference returned with the retained bytes (wait for workspace.write's receipt on the next turn, or use asset.import for an existing host workspace file on disk)",
                ));
            }
            let previous = if snapshot.supplied_references.contains(&x.reference) {
                None
            } else {
                Some(capture::previous(db, snapshot, &x.reference)?.ok_or_else(|| failure("Read or select the receipt containing this object before registering its bytes. For an earlier command output, command.history with its exact object reference finds the retained capture; select the matching command_run receipt in next_context.references. You need not rerun the command or recapture the current file."))?)
            };
            let source = context::byte_resource_for(db, Some(actor), &x.reference)?;
            let asset = save_asset_with_supplied(
                db,
                actor,
                call,
                &operation.id,
                &x.path,
                x.base.as_deref(),
                &source.digest,
                &x.cues,
                &x.qualifications,
                x.resource.as_ref(),
                x.pegboard.as_ref(),
                &snapshot.supplied_references,
            )?;
            let mut result = json!({"reference":asset.handle(),"blob":source.digest,"bytes":source.bytes.len(),"registered_from":x.reference});
            if let Some(witness) = previous { result["previous_capture"] = witness; }
            Ok(result)
        }
        "asset.feedback" => super::asset_feedback::publish(db, work, actor, Some(call), &decode(input)?),
        "asset.feedback_history" => super::asset_feedback::history(db, &decode(input)?),
        "geometry.history" => super::geometry::history::lookup_for(db, Some(actor), &decode(input)?),
        "command.history" => super::commands::history_for(db, Some(actor), &decode(input)?),
        "persona.revision_uses" => super::revision_uses::inspect(db,Some(actor),&decode(input)?),
        "persona.paths" => super::character_paths::inspect(db, Some(actor), &decode(input)?),
        "persona.replay_input" => super::assessment::inspect(db, actor, decode(input)?),
        "relationship.contacts" => super::relationships::contacts(db, actor, &decode(input)?),
        "relationship.history" => super::relationships::history(db, actor, &decode(input)?),
        "relationship.record" => super::relationships::record(db, snapshot, decode(input)?),
        "relationship.retire" => super::relationships::retire(db, snapshot, decode(input)?),
        "asset.organize" => {
            let x: tools::AssetMetadata = decode(input)?;
            let record = store::exact(db, &x.reference)?;
            check_library_path(&x.path, &x.cues)?;
            let adapted_from_author = match &x.pegboard {
                Some(meta) => validate_pegboard_meta(db, meta)?,
                None => None,
            };
            if record.reference.kind != "asset"
                || record.reference.handle() != x.reference
                || x.reason.trim().is_empty()
            {
                return Err(failure("invalid asset metadata change"));
            }
            {
                let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
                let mut report = crate::secret_hygiene::ScanReport::default();
                scan_text_hygiene("asset.organize.path", &x.path, &live, &mut report);
                scan_text_hygiene("asset.organize.reason", &x.reason, &live, &mut report);
                for (i, cue) in x.cues.iter().enumerate() {
                    scan_text_hygiene(&format!("asset.organize.cues[{i}]"), cue, &live, &mut report);
                }
                if let Some(meta) = &x.pegboard {
                    let meta_val = serde_json::to_value(meta)?;
                    scan_json_hygiene("asset.organize.pegboard", &meta_val, &live, &mut report);
                }
                if !report.is_clean() {
                    return Err(failure(report.format_block_error(
                        "asset.organize",
                        "Remove or redact credentials, API keys, private keys, live provider tokens, and URL userinfo (user:pass@) before updating shared library or Pegboard metadata.",
                    )));
                }
            }
            if !x.retired {
                let asset_work = record.body["work"].as_str().unwrap_or(work);
                check_active_asset_path_unique(db, asset_work, &x.path, Some(&record.reference.id))?;
            }
            let mut body = record.body;
            apply_organization(&mut body, &record.reference.handle(), actor, work, &x);
            if let Some(adapted) = x.pegboard.as_ref().and_then(|m| m.adapted_from.as_deref()) {
                body["pegboard_lineage"] = json!({
                    "adapted_from": adapted,
                    "adapted_from_author": adapted_from_author.as_deref().unwrap_or("unknown"),
                });
            }
            let r = store::write(
                db,
                "asset",
                &record.reference.id,
                record.reference.revision,
                &body,
                Some(call),
            )?;
            db.execute(
                "UPDATE asset_index SET path=?1,cues=?2 WHERE id=?3",
                params![x.path, serde_json::to_string(&x.cues)?, record.reference.id],
            )?;
            Ok(json!({"reference":r.handle()}))
        }
        "persona.initialize" => {
            let x: InitializeModel = decode(input)?;
            if persona.model.is_some() {
                return Err(failure(
                    "persona.initialize is only for an uninitialized persona (your identity already has an active model); use persona.patch to propose revisions",
                ));
            }
            // Bounded Beat-2 birth repair gate: allow at most 2 unadopted initial
            // (predecessor == null) birth candidates total (Beat 1 initial + at most
            // 1 Beat 2 repair if Beat 1 diagnostics are saturated/dead-unit/unfaithful).
            let existing_initials = unadopted_initial_birth_candidates(db, actor)?;
            if existing_initials.len() >= MAX_UNADOPTED_BIRTH_CANDIDATES {
                let latest_handle = existing_initials
                    .last()
                    .map(|rec| rec.reference.handle())
                    .unwrap_or_default();
                return Err(failure(format!(
                    "Maximum of {MAX_UNADOPTED_BIRTH_CANDIDATES} unadopted initial birth candidates already exist for {actor} (latest: {latest_handle}); do not call persona.initialize again. Complete Beat 2 in an operation-free activation turn with operations: [], reply: null, next_model: {{\"kind\":\"activate\",\"candidate\":\"{latest_handle}\",\"expected_model\":null,\"reason\":\"...\"}} (use persona.patch only after activation if later evidence warrants a character revision)."
                )));
            }
            if x.package.persona != *actor {
                return Err(failure(format!(
                    "package.persona must be your bare identity.id \"{actor}\" (not handle \"persona:{actor}@1\"); got {:?}",
                    x.package.persona
                )));
            }
            if x.package.predecessor.is_some() {
                return Err(failure(
                    "initial model package.predecessor must be null (no predecessor on initial birth)",
                ));
            }
            let resolved = x.resolve_package_with_report(&contract).map_err(failure)?;
            let mut package = resolved.package;
            check_references_with_supplied(
                db,
                Some(actor.as_str()),
                &package.evidence,
                &snapshot.supplied_references,
            )?;
            package.validate(&contract).map_err(failure)?;
            package.canonicalize();
            let mut output_biases = vec![0.0_f64; contract.outputs.len()];
            let mut nonzero_bias_axes = 0usize;
            for p in &package.parameters {
                if p.tensor == crate::persona_model::Tensor::Bias && p.value != 0.0 {
                    output_biases[p.row] = clean_zero_f64(p.value);
                    nonzero_bias_axes += 1;
                }
            }
            let distinct_bias_values: BTreeSet<u64> = output_biases
                .iter()
                .map(|&v| clean_zero_f64(v).to_bits())
                .collect();
            if nonzero_bias_axes < 3 || distinct_bias_values.len() < 3 {
                return Err(failure(
                    "persona.initialize requires a non-degenerate initial compass with at least 3 distinct output biases (at least 3 nonzero output bias axes and at least 3 distinct bias values across your outputs; supply them via the biases map or {\"bias\":\"<output_axis>\",\"value\":<weight>} in named_parameters) rather than a flat or nearly-zero compass.",
                ));
            }
            let (disconnected_hidden_units, conditional_wire_count) =
                validate_network_connectivity_and_wires(&package, &contract, "persona.initialize")?;
            let wrapper_hash = package.digest().map_err(failure)?;
            let weight_digest = package.numerical_digest(&contract).map_err(failure)?;
            let baseline = package
                .evaluate(&contract, &Appraisal::default())
                .map_err(failure)?;
            let (diagnostic_probes, dead_hidden_units, saturated_axes) =
                run_standard_diagnostic_probes(&package, &contract, &[&baseline])?;
            let diagnostics = json!({
                "wrapper_hash": wrapper_hash,
                "weight_digest": weight_digest,
                "hidden_units": package.hidden_units,
                "conditional_wire_count": conditional_wire_count,
                "disconnected_hidden_units": disconnected_hidden_units,
                "pruned_zero_effect_hidden_units": resolved.pruned_hidden_units,
                "trimmed_unused_hidden_units": x.package.hidden_units.saturating_sub(package.hidden_units),
                "deduplicated_coordinates": resolved.deduplicated_coordinates,
                "dead_hidden_units": dead_hidden_units,
                "saturated_axes": saturated_axes,
            });
            candidate(
                db,
                actor,
                call,
                package,
                json!({"baseline": baseline, "diagnostic_probes": diagnostic_probes, "diagnostics": diagnostics}),
                None,
            )
        }
        "persona.patch" => {
            let x: PatchModel = decode(input)?;
            x.patch.validate_pinned_expected().map_err(failure)?;
            if x.patch.evidence.is_empty() {
                return Err(failure(
                    "parameter revision requires at least one exact reference in evidence",
                ));
            }
            if x.non_goals.iter().any(|g| g.trim().is_empty()) {
                return Err(failure(
                    "persona.patch non_goals entries must be nonblank",
                ));
            }
            check_references_with_supplied(
                db,
                Some(actor.as_str()),
                &x.patch.evidence,
                &snapshot.supplied_references,
            )?;
            if let Some(question) = &x.development {
                let dev_record = super::development::owned(db, actor, question)?;
                if !super::development::observed(snapshot, question)
                    && !super::development::observed_development_input(db, snapshot, question, &dev_record.body)?
                    && !store::written_by(db, &dev_record, call)?
                {
                    return Err(failure("Read your current development question before proposing the patch"));
                }
            } else {
                return Err(failure("Link a parameter revision to your exact development question"));
            }
            let mut contextual_count = 0usize;
            for appraisal in &x.probes {
                check_appraisal_with_supplied(
                    db,
                    Some(actor.as_str()),
                    appraisal,
                    &snapshot.supplied_references,
                )?;
                if appraisal.features.values().any(|f| f.value.is_some()) {
                    contextual_count += 1;
                }
            }
            if contextual_count == 0 {
                return Err(failure(
                    "persona.patch requires at least 1 contextual probe with at least one known situational feature (the all-unknown baseline probe is always evaluated automatically in addition)",
                ));
            }
            let old = context::model(db, persona)?;
            let new = old.patch(&contract, &x.patch).map_err(failure)?;
            let before_num = old.numerical_digest(&contract).map_err(failure)?;
            let after_num = new.numerical_digest(&contract).map_err(failure)?;
            if before_num == after_num {
                return Err(failure(
                    "No-op character patch rejected: wrapper-only edits without literal numerical weight changes (identical numerical_digest) are not real character revisions. Modify at least one literal weight, bias, or hidden_units, or choose maintenance.character kind=\"no_change\".",
                ));
            }
            let (disconnected_hidden_units, conditional_wire_count) =
                validate_network_connectivity_and_wires(&new, &contract, "persona.patch")?;
            let mut probes = Vec::with_capacity(x.probes.len() + 1);
            let mut after_evals = Vec::with_capacity(x.probes.len() + 1);
            let baseline_appraisal = Appraisal::default();
            let baseline_before = old.evaluate(&contract, &baseline_appraisal).map_err(failure)?;
            let baseline_after = new.evaluate(&contract, &baseline_appraisal).map_err(failure)?;
            let (baseline_diffs, baseline_changed) =
                axis_diffs_map(&contract, &baseline_before, &baseline_after);
            probes.push(json!({
                "kind": "baseline",
                "before": baseline_before,
                "after": baseline_after,
                "axis_diffs": baseline_diffs,
                "changed_outputs_on_this_appraisal": baseline_changed,
            }));
            after_evals.push(baseline_after);
            for appraisal in x.probes {
                let is_contextual = appraisal.features.values().any(|f| f.value.is_some());
                let before = old.evaluate(&contract, &appraisal).map_err(failure)?;
                let after = new.evaluate(&contract, &appraisal).map_err(failure)?;
                let (axis_diffs, changed) = axis_diffs_map(&contract, &before, &after);
                probes.push(json!({
                    "kind": if is_contextual { "contextual" } else { "baseline" },
                    "before": before,
                    "after": after,
                    "axis_diffs": axis_diffs,
                    "changed_outputs_on_this_appraisal": changed,
                }));
                after_evals.push(after);
            }
            let eval_refs: Vec<&crate::persona_model::Evaluation> = after_evals.iter().collect();
            let (_diagnostic_probes, dead_hidden_units, saturated_axes) =
                run_standard_diagnostic_probes(&new, &contract, &eval_refs)?;
            let diagnostics = json!({
                "hidden_units": new.hidden_units,
                "conditional_wire_count": conditional_wire_count,
                "disconnected_hidden_units": disconnected_hidden_units,
                "dead_hidden_units": dead_hidden_units,
                "saturated_axes": saturated_axes,
            });
            write_candidate(
                db,
                actor,
                call,
                new,
                json!(probes),
                x.development.as_deref(),
                Some(&x.non_goals),
                Some(diagnostics),
            )
        }
        "peer.respond" => {
            let x: tools::Respond = decode(input)?;
            if part.accepted || part.declined || x.reason.trim().is_empty() {
                return Err(failure("invitation already answered or missing reason"));
            }
            let work_record = store::required(db, "work", work)?;
            let is_social = work_record.body["kind"].as_str() == Some("social");
            if x.accept && !is_social && x.commitment.trim().is_empty() {
                return Err(failure("acceptance requires your own commitment"));
            }
            part.accepted = x.accept;
            part.declined = !x.accept;
            let body = serde_json::to_value(&x)?;
            let source=store::event(db, work, actor, "*", "invitation_response", &body, Some(call))?;
            super::activity_requests::return_participation(db,snapshot,source,
                if x.accept {"request_joined"} else {"request_declined"},&body)?;
            Ok(json!({"accepted":x.accept,"commitment":x.commitment}))
        }
        "work.commitment" => {
            let x: tools::Commitment = decode(input)?;
            if !part.accepted
                || part.declined
                || x.commitment.trim().is_empty()
                || x.reason.trim().is_empty()
            {
                return Err(failure("revising a commitment requires an accepted participation, current contribution and reason"));
            }
            let previous = context::commitment(db, work, actor)?;
            let body = json!({"commitment":x.commitment,"reason":x.reason,"previous":previous.as_ref().map(|p|p["reference"].clone())});
            let digest = store::put(db, &body)?;
            store::event(
                db,
                work,
                actor,
                "*",
                "commitment_changed",
                &body,
                Some(call),
            )?;
            Ok(
                json!({"reference":format!("object:{digest}"),"commitment":x.commitment,"original_need_unchanged":true}),
            )
        }
        "peer.invite" => {
            let x: tools::Invite = decode(input)?;
            if x.persona == *actor {
                return Err(failure(
                    "peer.invite cannot invite yourself; invite another studio persona ID",
                ));
            }
            store::required(db, "persona", &x.persona)?;
            let key = format!("{work}/{}", x.persona);
            if let Some(existing) = store::head(db, "participation", &key)? {
                let part: Participation = decode(&existing.body)?;
                if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
                    invite(db,work,&x.persona,actor,&x.contribution,Some(call))?;
                    return Ok(json!({"invited":x.persona,"accepted":false,"previous_participation":existing.reference.handle()}));
                }
                store::event(
                    db,
                    work,
                    actor,
                    &x.persona,
                    "contribution_proposal",
                    &json!({"contribution":x.contribution,"existing_participation":existing.reference.handle(),"acceptance_or_resume_implied":false}),
                    Some(call),
                )?;
                return Ok(
                    json!({"persona":x.persona,"existing_work_acceptance":part.accepted,"additional_proposal_accepted":false,"continuation_preserved":part.continuation}),
                );
            }
            invite(db, work, &x.persona, actor, &x.contribution, Some(call))?;
            Ok(json!({"invited":x.persona,"accepted":false}))
        }
        "peer.message" => {
            let x: tools::Message = decode(input)?;
            if x.text.trim().is_empty() {
                return Err(failure("peer.message requires nonblank text"));
            }
            if x.to == "*" {
                return Err(failure(
                    "peer.message does not support room broadcasts (to=\"*\"); address a specific active participant persona ID",
                ));
            }
            let origin = super::activity_requests::origin(db, work)?;
            if x.to == "user" && origin.is_none() {
                return Err(failure(
                    "Use top-level reply (and optional reply_to) to speak to the user; reserve peer.message strictly for peer persona IDs.",
                ));
            }
            check_voice_echo_and_self_address(db, work, persona, &x.to, &x.text, "peer.message")?;
            check_references_with_supplied(
                db,
                Some(actor.as_str()),
                &x.references,
                &snapshot.supplied_references,
            )?;
            let requester = origin.as_ref().filter(|o| o.requester == x.to);
            if x.to == *actor && requester.is_none() {
                return Err(failure("peer.message cannot be addressed to yourself; address another active participant persona ID"));
            }
            for reference in x.references.iter().filter(|r|r.starts_with("relationship:")) {
                super::relationships::attachment(db,actor,&x.to,reference)?;
            }
            let mut target_part_opt: Option<Participation> = None;
            if x.to != "user" && requester.is_none() {
                let target_part = require_active_peer_participation(
                    db,
                    snapshot,
                    work,
                    actor,
                    &x.to,
                    origin.is_none(),
                    "peer.message",
                )?;
                target_part_opt = Some(target_part);
            }
            let mut cc_targets: Vec<(String, Participation)> = Vec::new();
            if !x.cc.is_empty() {
                let mut seen_recipients = BTreeSet::<String>::new();
                seen_recipients.insert(x.to.clone());
                for cc_raw in &x.cc {
                    if cc_raw.trim().is_empty() {
                        return Err(failure(
                            "peer.message.cc entries must be nonblank active participant persona IDs",
                        ));
                    }
                    if cc_raw == "*" {
                        return Err(failure(
                            "peer.message.cc does not support room broadcasts (\"*\"); address specific active participant persona IDs",
                        ));
                    }
                    if cc_raw == "user" {
                        return Err(failure(
                            "peer.message.cc cannot target \"user\"; use top-level reply for the user and reserve peer.message strictly for peer persona IDs",
                        ));
                    }
                    if cc_raw == actor {
                        return Err(failure(
                            "peer.message.cc cannot be addressed to yourself; address other active participant persona IDs",
                        ));
                    }
                    if !seen_recipients.insert(cc_raw.clone()) {
                        continue;
                    }
                    if seen_recipients.len() > 12 {
                        return Err(failure(
                            "peer.message supports at most 12 recipients (to + deduplicated cc)",
                        ));
                    }
                    check_voice_echo_and_self_address(
                        db,
                        work,
                        persona,
                        cc_raw,
                        &x.text,
                        "peer.message",
                    )?;
                    for reference in x.references.iter().filter(|r| r.starts_with("relationship:")) {
                        super::relationships::attachment(db, actor, cc_raw, reference)?;
                    }
                    let cc_part = require_active_peer_participation(
                        db,
                        snapshot,
                        work,
                        actor,
                        cc_raw,
                        origin.is_none(),
                        "peer.message.cc",
                    )?;
                    cc_targets.push((cc_raw.clone(), cc_part));
                }
            }
            if let Some(parent) = &x.reply_to {
                check_observed_reply(db,snapshot,&x.to,parent)?;
            }
            let event = store::event(db, work, actor, &x.to, "message", &x, Some(call))?;
            let notice = requester.map(|o| super::activity_requests::return_to_parent(
                db, snapshot, o, event, "request_reply", &serde_json::to_value(&x)?,
            )).transpose()?;
            let mut receipt = json!({"event":event,"returned_to_requester":notice,"delivered_to_inbox":true,"read_or_accepted":false});
            let wake_status_for = |target: &str, target_part: &Participation| -> Result<(bool, bool, Option<String>)> {
                if let Some(control) = store::stopped(db, work, target)? {
                    let state = control["state"].as_str().unwrap_or("paused");
                    return Ok((
                        true,
                        false,
                        Some(format!(
                            "Recipient is currently {state} by control and will not wake until resumed."
                        )),
                    ));
                }
                match &target_part.continuation {
                    Continuation::Stop { .. } if target_part.pending_resume.is_none() => Ok((
                        true,
                        false,
                        Some(
                            "Recipient explicitly stopped and stays asleep until resumed by operator."
                                .to_owned(),
                        ),
                    )),
                    Continuation::Wait { .. } if target_part.pending_resume.is_none() => {
                        let cont_val = serde_json::to_value(&target_part.continuation)?;
                        let will_wake = super::peer_wait::wait_matches_inbox_event(
                            &cont_val,
                            target,
                            "message",
                            target,
                            actor.as_str() != target,
                        );
                        let note = (!will_wake).then(|| {
                            format!(
                                "{target} is currently waiting on filters that do not wake on peer messages; this note is recorded in their inbox and will be seen when their wait condition, timer, or an explicit resume fires."
                            )
                        });
                        Ok((false, will_wake, note))
                    }
                    Continuation::Wait { .. }
                    | Continuation::Ready { .. }
                    | Continuation::Stop { .. } => Ok((false, true, None)),
                }
            };
            if let Some(target_part) = &target_part_opt {
                let (stopped, will_wake, wake_note) = wake_status_for(&x.to, target_part)?;
                if stopped {
                    receipt["recipient_stopped"] = json!(true);
                }
                receipt["recipient_will_wake"] = json!(will_wake);
                if let Some(note) = wake_note {
                    receipt["wake_note"] = json!(note);
                }
            }
            if let Some(cue) = super::peer_timing::before_send(db, work, actor, &x.to,
                snapshot.observation_through, snapshot.cursor, event)?.and_then(|w| w.cue()) {
                receipt["from_recipient_after_your_input"] = cue;
            }
            if !cc_targets.is_empty() {
                let mut cc_deliveries = Vec::with_capacity(cc_targets.len());
                for (cc_id, cc_part) in &cc_targets {
                    let cc_event = store::event(db, work, actor, cc_id, "message", &x, Some(call))?;
                    let (stopped, will_wake, wake_note) = wake_status_for(cc_id, cc_part)?;
                    let mut entry = json!({
                        "to": cc_id,
                        "event": cc_event,
                        "delivered_to_inbox": true,
                        "read_or_accepted": false,
                        "recipient_will_wake": will_wake,
                    });
                    if stopped {
                        entry["recipient_stopped"] = json!(true);
                    }
                    if let Some(note) = wake_note {
                        entry["wake_note"] = json!(note);
                    }
                    if let Some(cue) = super::peer_timing::before_send(
                        db,
                        work,
                        actor,
                        cc_id,
                        snapshot.observation_through,
                        snapshot.cursor,
                        cc_event,
                    )?
                    .and_then(|w| w.cue())
                    {
                        entry["from_recipient_after_your_input"] = cue;
                    }
                    cc_deliveries.push(entry);
                }
                receipt["cc_deliveries"] = json!(cc_deliveries);
            }
            Ok(receipt)
        }
        "work.agreements" => super::agreements::inspect(db, work, &super::relationships::Contact::persona(actor), &decode(input)?),
        "work.propose_agreement" => super::agreements::propose(db, work, super::agreements::Author::Participant(snapshot), &decode(input)?),
        "work.agreement_position" => super::agreements::respond(db, work, super::agreements::Author::Participant(snapshot), &decode(input)?),
        "work.leave" => super::membership::leave(db,snapshot,part,decode(input)?),
        "work.assume" => super::membership::assume(db,snapshot,part,decode(input)?),
        "work.handoff" => super::handoff::execute(db,snapshot,decode(input)?),
        "work.outcome" => outcome::record(db, snapshot, &operation.id, decode(input)?),
        "work.outcomes" => {
            let query: tools::Search = decode(input)?;
            let mut order = BTreeMap::<String, i64>::new();
            let mut q = db.prepare_cached("SELECT id, MAX(rowid) FROM versions WHERE kind='outcome' GROUP BY id")?;
            for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (oid, rowid) = row?;
                order.insert(oid, rowid);
            }
            let mut records = store::in_work(db, "outcome", work)?;
            records.sort_by(|a, b| {
                order.get(&b.reference.id).copied().unwrap_or(0)
                    .cmp(&order.get(&a.reference.id).copied().unwrap_or(0))
            });
            let ownership = super::handoff::ownership(db, &records)?;
            let mut hits = Vec::new();
            for r in records {
                let handle = r.reference.handle();
                let searchable = format!(
                    "{handle} {} {} {}",
                    r.body["owner"].as_str().unwrap_or(""),
                    r.body["state"].as_str().unwrap_or(""),
                    r.body["description"].as_str().unwrap_or("")
                );
                if tools::matches(&query, &searchable)? {
                    hits.push(json!({
                        "reference": handle,
                        "owner": r.body["owner"],
                        "state": r.body["state"],
                        "description": r.body["description"],
                        "remaining": r.body["remaining"],
                        "assumptions": r.body["assumptions"],
                        "dependencies": r.body["dependencies"],
                        "follow_through": ownership.get(&handle),
                        "artifact_count": r.body["artifacts"].as_array().map(Vec::len),
                        "evidence_count": r.body["evidence"].as_array().map(Vec::len),
                    }));
                }
            }
            let total = hits.len();
            let items: Vec<_> = hits.into_iter().skip(query.offset).take(query.page_size).collect();
            Ok(json!({
                "total": total,
                "offset": query.offset,
                "items": items,
                "body_supplied": false,
                "scope": "Outcomes in this activity, newest first. Read an exact outcome handle with asset.read for full artifacts and evidence."
            }))
        }
        "work.deliveries" => {
            let query: tools::Search = decode(input)?;
            let mut order = BTreeMap::<String, i64>::new();
            let mut q = db.prepare_cached("SELECT id, MAX(rowid) FROM versions WHERE kind='delivery' GROUP BY id")?;
            for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (did, rowid) = row?;
                order.insert(did, rowid);
            }
            let reviews = store::delivery_reviews(db)?;
            let peer_reviews = store::delivery_package_reviews(db)?;
            let mandates = store::delivery_mandates(db, Some(work))?;
            let mut records = store::in_work(db, "delivery", work)?;
            records.sort_by(|a, b| {
                order.get(&b.reference.id).copied().unwrap_or(0)
                    .cmp(&order.get(&a.reference.id).copied().unwrap_or(0))
            });
            let mut hits = Vec::new();
            for r in records {
                let handle = r.reference.handle();
                let searchable = format!(
                    "{handle} {} {} {}",
                    r.body["owner"].as_str().unwrap_or(""),
                    r.body["title"].as_str().unwrap_or(""),
                    r.body["scope"].as_str().unwrap_or("")
                );
                if tools::matches(&query, &searchable)? {
                    let mut item = json!({
                        "reference": handle,
                        "owner": r.body["owner"],
                        "title": r.body["title"],
                        "scope": r.body["scope"],
                        "review": reviews.get(&handle),
                        "peer_reviews": peer_reviews.get(&handle).cloned().unwrap_or_else(|| json!({"total": 0, "supported": 0, "concern": 0, "inconclusive": 0})),
                        "verification_status": r.body.get("verification_status").cloned().unwrap_or_else(|| json!("clean")),
                        "remaining": r.body["remaining"],
                        "mandate": mandates.get(&handle),
                        "artifacts": r.body["artifacts"],
                        "artifact_count": r.body["artifacts"].as_array().map(Vec::len),
                        "evidence_count": r.body["evidence"].as_array().map(Vec::len),
                    });
                    if let Some(concerns) = r.body.get("unresolved_concerns").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                        item["unresolved_concerns"] = concerns.clone();
                    }
                    if let Some(failed) = r.body.get("failed_checks").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                        item["failed_checks"] = failed.clone();
                    }
                    hits.push(item);
                }
            }
            let total = hits.len();
            let items: Vec<_> = hits.into_iter().skip(query.offset).take(query.page_size).collect();
            Ok(json!({
                "total": total,
                "offset": query.offset,
                "items": items,
                "body_supplied": false,
                "scope": "Deliveries in this activity, newest first. Read an exact delivery handle with asset.read for full artifacts and evidence."
            }))
        }
        "human.requests" => super::human_requests::register::list(db, &snapshot.work, decode(input)?),
        "human.request" => super::human_requests::create(db, snapshot, decode(input)?),
        "human.issue_packet" => super::human_requests::issue_packet(db,snapshot,decode(input)?),
        "human.withdraw" => super::human_requests::withdraw(db,snapshot,decode(input)?),
        "result.review" => super::package_review::publish(db,work,actor,super::package_review::Publisher::Persona(call),&decode(input)?),
        "result.reviews" => super::package_review::lookup_for(db, Some(work), Some(snapshot), &decode(input)?),
        "result.deliver" => {
            let x: tools::Deliver = decode(input)?;
            if x.title.trim().is_empty()
                || x.artifacts.is_empty()
                || x.supported_use.trim().is_empty()
            {
                return Err(failure(
                    "delivery requires a non-empty title, at least one artifact reference, and non-empty supported_use",
                ));
            }
            let aliasable_evidence_ids: Vec<&str> = operations
                .iter()
                .filter(|o| o.id != operation.id && returns_alias(&o.tool))
                .map(|o| o.id.as_str())
                .collect();
            let aliasable_asset_ids: Vec<&str> = operations
                .iter()
                .filter(|o| {
                    o.id != operation.id
                        && matches!(
                            o.tool.as_str(),
                            "asset.save" | "asset.register" | "asset.organize"
                        )
                })
                .map(|o| o.id.as_str())
                .collect();
            check_delivery_evidence(
                db,
                Some(actor.as_str()),
                &x.evidence,
                &aliasable_evidence_ids,
                &snapshot.supplied_references,
            )?;
            x.validate_dispatches()?;
            super::human_requests::files(db, &x.artifacts)?;
            for r in &x.review_inputs {
                check_shared_evidence(db, Some(actor), std::slice::from_ref(r)).map_err(
                    |error| {
                        let hint = if context::reference_exists(db, r).is_err() {
                            closest_object_hint(
                                db,
                                Some(actor.as_str()),
                                r,
                                &snapshot.supplied_references,
                            )
                        } else {
                            String::new()
                        };
                        failure(format!("result.deliver.review_inputs: {error}{hint}"))
                    },
                )?;
            }
            if !x.outcomes.is_empty() {
                for outcome_ref in &x.outcomes {
                    let rec = store::exact(db, outcome_ref).map_err(|error| {
                        failure(format!(
                            "Invalid result.deliver.outcomes reference {outcome_ref:?}: {error}. Supply exact outcome:<id>@<rev> handles in this activity (or same-turn \"$op_id\" aliases from work.outcome)."
                        ))
                    })?;
                    if rec.reference.kind != "outcome"
                        || rec.reference.handle() != *outcome_ref
                        || rec.body["work"] != *work
                    {
                        return Err(failure(format!(
                            "result.deliver.outcomes entry {outcome_ref:?} must be an exact outcome:<id>@<rev> handle belonging to this activity"
                        )));
                    }
                }
            }
            let verification = validate_grounded_delivery(
                db,
                snapshot,
                &x,
                preloaded_grounded_urls,
                &aliasable_asset_ids,
            )?;
            if !x.reviews.is_empty() {
                let mandate=snapshot.data["work"]["reference"].as_str().ok_or_else(||failure("Missing delivery mandate"))?;
                super::package_review::check_reliance(db,&x.artifacts,mandate,&x.review_inputs,&x.reviews,call)?;
            }
            let mut body = delivery_body(&x, snapshot)?;
            if verification.has_findings() {
                body["verification_status"] = json!(verification.verification_status());
                body["unresolved_concerns"] = json!(verification.unresolved_concerns);
                body["failed_checks"] = json!(verification.failed_checks);
            }
            let r = store::write(db, "delivery", &id("delivery")?, 0, &body, Some(call))?;
            store::event(
                db,
                work,
                actor,
                "*",
                "delivery",
                &PublicationKind::Delivery.notice(&r.handle(), &body),
                Some(call),
            )?;
            let origin = super::activity_requests::origin(db, work)?;
            let recipient = origin.as_ref().map_or("user", |o| o.requester.as_str());
            let source = store::event(db, work, actor, recipient, "delivery",
                &json!({"reference":r.handle(),"record":body}), Some(call))?;
            let notice = origin.as_ref().map(|o| super::activity_requests::return_to_parent(
                db, snapshot, o, source, "request_delivery", &super::activity_requests::delivery_summary(&r.handle(),&body),
            )).transpose()?;
            let mut receipt = json!({
                "reference": r.handle(),
                "returned_to_requester": notice,
                "user_accepted": false,
                "verification_status": verification.verification_status(),
            });
            if !verification.unresolved_concerns.is_empty() {
                receipt["unresolved_concerns"] = json!(verification.unresolved_concerns);
            }
            if !verification.failed_checks.is_empty() {
                receipt["failed_checks"] = json!(verification.failed_checks);
            }
            let closing_outcome_ids: BTreeSet<String> = operations
                .iter()
                .filter(|op| {
                    op.tool == "work.outcome"
                        && matches!(
                            op.input["state"].as_str(),
                            Some("claimed_complete" | "withdrawn")
                        )
                })
                .filter_map(|op| op.input["id"].as_str())
                .filter_map(|raw_id| {
                    let trimmed = raw_id.trim();
                    let without_prefix = trimmed.strip_prefix("outcome:").unwrap_or(trimmed);
                    let bare = match without_prefix.rsplit_once('@') {
                        Some((head, rev))
                            if !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()) =>
                        {
                            head
                        }
                        _ => without_prefix,
                    }
                    .trim();
                    (!bare.is_empty()).then(|| bare.to_owned())
                })
                .collect();
            let your_open_outcomes: Vec<Value> = store::in_work(db, "outcome", work)?
                .into_iter()
                .filter(|rec| {
                    rec.body["owner"] == *actor
                        && super::handoff::unfinished(&rec.body)
                        && !closing_outcome_ids.contains(&rec.reference.id)
                })
                .map(|rec| {
                    json!({
                        "reference": rec.reference.handle(),
                        "id": rec.reference.id,
                        "expected_revision": rec.reference.revision,
                        "state": rec.body["state"],
                        "description": rec.body["description"],
                    })
                })
                .collect();
            if !your_open_outcomes.is_empty() {
                receipt["your_open_outcomes"] = json!(your_open_outcomes);
                receipt["outcome_note"] = json!(
                    "You still own unfinished outcome(s) in this activity. Close completed outcome(s) with work.outcome(id, expected_revision, state:\"claimed_complete\", remaining:[], artifacts:[...], evidence:[...]) or withdraw superseded ones."
                );
            }
            Ok(receipt)
        }
        "persona.create" => {
            let x: tools::CreatePersona = decode(input)?;
            if x.label.trim().is_empty() || x.seed.trim().is_empty() || x.reason.trim().is_empty() {
                return Err(failure(
                    "new persona requires label, initial character seed and reason",
                ));
            }
            let new = Persona {
                id: id("persona")?,
                label: x.label,
                seed: x.seed,
                seed_author: actor.clone(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "pending".into(),
                provider: persona.provider.clone(),
            };
            let r = store::write(db, "persona", &new.id, 0, &new, Some(call))?;
            Ok(json!({"persona":new.id,"reference":r.handle(),"invited":false}))
        }
        "work.requests" => super::activity_requests::history(db,work,Some(actor),&decode(input)?),
        "work.sources" => super::activity_sources::own(db,work,actor,&decode(input)?),
        "result.after_issue" => super::package_review::after_issue::inspect(db, &decode(input)?),
        "result.prior_checks" => super::activity_sources::prior_checks(db,Some(actor),&decode(input)?),
        "work.respond" => super::activity_requests::respond(db,snapshot,decode(input)?),
        "work.request" => {
            let x: tools::RequestWork = decode(input)?;
            let materials = x.retained_materials(db, Some(actor))?;
            let mut result = create_activity(db, x.kind, x.need, &x.invitees, actor, Some(call), materials, x.from_edition)?;
            result["returns"] = json!({"activity":work,"recipient":actor,"on_events":["request_return"],
                "correspond":"work.respond","history":"work.requests"});
            Ok(result)
        }
        "workcell.dispatch" => {
            super::workcell::assert_not_blind_twin_assessment(
                super::workcell::is_blind_twin_assessment_invocation(db, call)?,
            )?;
            let mut x: super::workcell::WorkcellDispatchInput = decode(input)?;
            let runtime_cfg = store::head(db, "config", "runtime").ok().flatten();
            let cfg_confidential = runtime_cfg
                .as_ref()
                .and_then(|c| c.body["confidential_workspace"].as_bool())
                .unwrap_or(false);
            x.confidential_workspace |= cfg_confidential;
            let working_dir = runtime_cfg
                .as_ref()
                .and_then(|c| c.body["working_directory"].as_str().map(PathBuf::from));
            let workspace_root = super::workcell::workspace_root_from_conn(db);
            super::workcell::dispatch_task_conn_with_root_and_workdir_deferred(
                db,
                work,
                actor,
                call,
                &x,
                workspace_root.as_deref(),
                working_dir.as_deref(),
                true,
            )
        }
        "workcell.answer_consultation" => {
            super::workcell::assert_not_blind_twin_assessment(
                super::workcell::is_blind_twin_assessment_invocation(db, call)?,
            )?;
            let x: super::workcell::WorkcellAnswerConsultationInput = decode(input)?;
            let out = super::workcell::answer_consultation_conn_scoped(
                db,
                work,
                actor,
                &x.consultation_id,
                call,
                &x.reply,
            )?;
            if let Some(root) = super::workcell::workspace_root_from_conn(db) {
                super::workcell::stage_consultation_notification(call, root);
            }
            Ok(out)
        }
        "workcell.cancel" => {
            super::workcell::assert_not_blind_twin_assessment(
                super::workcell::is_blind_twin_assessment_invocation(db, call)?,
            )?;
            let x: super::workcell::WorkcellCancelInput = decode(input)?;
            super::workcell::cancel_task_conn(db, work, actor, &x)
        }
        "workcell.status" => {
            super::workcell::assert_not_blind_twin_assessment(
                super::workcell::is_blind_twin_assessment_invocation(db, call)?,
            )?;
            let x: super::workcell::WorkcellStatusReadInput = decode(input)?;
            let mut out = super::workcell::list_tasks_and_consultations(db, Some(work))?;
            if let Some(tid) = x.task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(arr) = out.get_mut("tasks").and_then(Value::as_array_mut) {
                    arr.retain(|t| t.get("task_id").and_then(Value::as_str) == Some(tid));
                }
            }
            Ok(out)
        }
        _ => Err(failure("not an internal tool")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_activity(
    db: &Connection,
    kind: ActivityKind,
    need: String,
    invitees: &[String],
    requester: &str,
    invocation: Option<&str>,
    materials: Vec<super::input_files::Material>,
    from_edition: Option<String>,
) -> Result<Value> {
    if kind == ActivityKind::Task && need.trim().is_empty() {
        return Err(failure("Describe what you would like the task to accomplish"));
    }
    if invitees.iter().collect::<BTreeSet<_>>().len() != invitees.len() {
        return Err(failure("Each persona may appear only once in an invitation"));
    }
    if let Some(reference) = &from_edition {
        super::activity_sources::delivery::edition(db, reference)?;
    }
    let invitation = kind.founding_invitation();
    let activity = Work { id: id("work")?, kind, original_need: need, from_edition, requester: requester.into(),
        phase: "open".into(), last_dissolution:None, amendments: Vec::new(), materials };
    let reference = store::write(db, "work", &activity.id, 0, &activity, invocation)?;
    for actor in invitees {
        invite(db, &activity.id, actor, requester, invitation, invocation)?;
    }
    let mut result=json!({"work":activity.id,"kind":kind,"reference":reference.handle(),"invited":invitees,"need":activity.original_need});
    if !activity.materials.is_empty() {result["materials"]=json!(activity.materials);}
    if let Some(reference) = activity.from_edition { result["from_edition"] = json!(reference); }
    Ok(result)
}

pub fn invite(
    db: &Connection,
    work: &str,
    actor: &str,
    from: &str,
    contribution: &str,
    invocation: Option<&str>,
) -> Result<()> {
    store::open_activity(db, work)?;
    let target = store::required(db, "persona", actor)?;
    if target.body["lifecycle"].as_str() == Some("retired") {
        return Err(failure(format!("Cannot invite retired persona {actor}")));
    }
    if contribution.trim().is_empty() {return Err(failure("Describe the invitation"));}
    let key=format!("{work}/{actor}");
    let previous=store::head(db,"participation",&key)?;
    let (part,expected,prior_reference,prior_departure,prior_closure)=if let Some(existing)=previous {
        let mut member:Participation=decode(&existing.body)?;
        if !member.declined && member.departure.is_none() && member.closed_by_activity.is_none() {
            return Err(failure("This invitation already has a participation. Send a contribution proposal, or explicitly resume a stopped member"));
        }
        let cursor: i64 = db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
        let departure=member.departure.take();
        let closure=member.closed_by_activity.take();
        member.accepted=false;
        member.declined=false;
        member.cursor=cursor;
        member.turn=0;
        member.context.clear();
        member.tools.clear();
        member.last_judgment=None;
        member.last_evaluation=None;
        member.appraisal_use=None;
        member.pending_resume=None;
        member.peer_request_cursors.clear();
        member.peer_publication_bases.clear();
        member.continuation=Continuation::Ready{purpose:"Consider the new invitation".into()};
        (member,existing.reference.revision,Some(existing.reference.handle()),departure,closure)
    } else {
        let cursor=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
        let member=Participation {persona:actor.into(),work:work.into(),accepted:false,declined:false,departure:None,closed_by_activity:None,
            continuation:Continuation::Ready{purpose:"Consider the invitation and initialize my character if needed".into()},
            peer_request_cursors:BTreeMap::new(),peer_publication_bases:BTreeMap::new(),pending_resume:None,cursor,turn:0,context:vec![],tools:vec![],last_judgment:None,last_evaluation:None,appraisal_use:None};
        (member,0,None,None,None)
    };
    store::write(db,"participation",&key,expected,&part,invocation)?;
    let mut invitation=json!({"contribution":contribution});
    if let Some(previous)=prior_reference {
        invitation["previous_participation"]=json!(previous);
        invitation["previous_departure"]=json!(prior_departure);
        invitation["previous_dissolution"]=json!(prior_closure);
        invitation["previous_responsibilities_reassigned"]=json!(false);
    }
    store::event(db,work,from,actor,"invitation",&invitation,invocation)?;
    Ok(())
}

fn validate_activation_development_gate(
    db: &Connection,
    persona_id: &str,
    candidate: &str,
    question: &str,
    current_development: Option<&str>,
    snapshot: &Snapshot,
) -> Result<store::Record> {
    let origin = store::exact(db, question)?;
    let current = store::required(db, "development", &origin.reference.id)?;
    if origin.reference.kind != "development" || current.body["owner"] != persona_id {
        return Err(failure(
            "The proposal and development question must belong to this persona",
        ));
    }
    if let Some(disp @ ("closed_no_change" | "rejected")) =
        current.body["interpretation"]["disposition"].as_str()
    {
        return Err(failure(format!(
            "Cannot activate candidate {candidate} on development question {} whose disposition is \"{disp}\"; revise or reopen the development question first.",
            current.reference.handle()
        )));
    }
    let latest_candidate_review_disposition = current.body["candidate_reviews"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .rev()
                .find(|row| row["review"]["candidate"].as_str() == Some(candidate))
                .and_then(|row| row["disposition"].as_str())
        });
    if latest_candidate_review_disposition == Some("rejected") {
        return Err(failure(format!(
            "Cannot activate candidate {candidate} because it is marked \"rejected\" in candidate_reviews on {}; propose and assess a fresh candidate revision instead.",
            current.reference.handle()
        )));
    }
    if current.body["adoptions"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["candidate"].as_str() == Some(candidate))
    }) {
        return Err(failure(format!(
            "Candidate {candidate} is already recorded in adoptions on {}; cannot re-activate a previously adopted candidate.",
            current.reference.handle()
        )));
    }
    if current_development.is_some_and(|r| r != current.reference.handle())
        || (origin.reference != current.reference
            && (current_development != Some(current.reference.handle().as_str())
                || (!super::development::observed(snapshot, &current.reference.handle())
                    && super::character::observed_input(
                        db,
                        snapshot,
                        &current.reference.handle(),
                        "development",
                    )?
                    .is_none())))
    {
        return Err(failure(
            "Read the updated development question and supply its latest handle in current_development when activating",
        ));
    }
    Ok(current)
}

#[allow(clippy::too_many_arguments)]
fn apply_development_activation(
    db: &Connection,
    mut current: store::Record,
    candidate: &str,
    question: &str,
    snapshot: &Snapshot,
    model_val: &Value,
    candidate_input: &Value,
    assessment: Option<&Value>,
    new_epoch: u64,
    reason: &str,
    follow_up: Option<&str>,
) -> Result<String> {
    current.body["adoptions"]
        .as_array_mut()
        .ok_or_else(|| failure("Invalid development history"))?
        .push(json!({
            "candidate": candidate,
            "origin": question,
            "reviewed_question": current.reference.handle(),
            "decision": snapshot.invocation,
            "work": snapshot.work,
            "model": model_val,
            "candidate_input": candidate_input,
            "assessment": assessment.map(|s| &s["reference"]),
            "assessment_input": assessment,
            "epoch": new_epoch,
            "reason": reason,
            "follow_up": follow_up,
        }));
    if let Some(fields) = current.body.as_object_mut() {
        fields.remove("closure");
    }
    current.body["interpretation"]["disposition"] = json!("adopted_and_under_observation");
    if current.body["interpretation"]["revisit"].is_null() {
        if let Some(plan) = follow_up.map(str::trim).filter(|s| !s.is_empty()) {
            current.body["interpretation"]["revisit"] = json!({"condition": plan});
        }
    }
    current.body["revisit_after_event"] = json!(snapshot.observation_through);
    let written_dev = store::write(
        db,
        "development",
        &current.reference.id,
        current.reference.revision,
        &current.body,
        Some(&snapshot.invocation),
    )?;
    Ok(written_dev.handle())
}

fn build_vault_adoption_export(
    db: &Connection,
    switching: bool,
    prior_epoch_for_vault: u64,
    persona: &Persona,
    next_model: &NextModel,
    prior_numerical_digest: Option<String>,
    workspace_root: &Path,
) -> Result<Option<super::vault::VaultAdoptionExport>> {
    let confidential_workspace = store::head(db, "config", "runtime")?
        .and_then(|c| c.body["confidential_workspace"].as_bool())
        .unwrap_or(false);
    if !switching || persona.epoch < 1 || confidential_workspace {
        return Ok(None);
    }
    let Some(package) = persona
        .model
        .as_deref()
        .and_then(|digest| store::object::<ModelPackage>(db, digest).ok())
    else {
        return Ok(None);
    };
    let (transition, reason) = match next_model {
        NextModel::Activate { reason, .. } => (
            if prior_epoch_for_vault == 0 {
                "initial_activation".to_owned()
            } else {
                "activation".to_owned()
            },
            Some(reason.clone()),
        ),
        NextModel::Rollback { reason, .. } => ("rollback".to_owned(), Some(reason.clone())),
        NextModel::Preserve => ("preserve".to_owned(), None),
    };
    Ok(Some(super::vault::VaultAdoptionExport {
        persona: persona.clone(),
        package,
        prior_numerical_digest,
        transition,
        reason,
        workspace_root: workspace_root.to_path_buf(),
    }))
}

fn switch_model(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &mut Persona,
    part: &mut Participation,
    next: &NextModel,
    prior_eval: Option<&str>,
    prior_use: Option<&AppraisalUse>,
) -> Result<()> {
    struct SwitchContext {
        replacement: String,
        transition: AdoptionTransition,
        candidate: Option<String>,
        development: Option<String>,
        assessment: Option<String>,
        reason: String,
        inspected_evidence: Vec<String>,
        follow_up_plan: Option<String>,
        restored_from_epoch: Option<u64>,
    }

    let prior_epoch = persona.epoch;
    let new_epoch = prior_epoch
        .checked_add(1)
        .ok_or_else(|| failure("epoch overflow"))?;

    let ctx = match next {
        NextModel::Preserve => return Ok(()),
        NextModel::Activate {
            candidate,
            current_development,
            follow_up,
            expected_model,
            reason,
        } => {
            let expected_norm = expected_model
                .as_deref()
                .map(|m| m.strip_prefix("object:").unwrap_or(m));
            if expected_norm != persona.model.as_deref() || reason.trim().is_empty() {
                return Err(failure("Activation needs the exact current model and a reason"));
            }
            let mut observed_candidates: Vec<&str> = snapshot
                .supplied_references
                .iter()
                .map(String::as_str)
                .filter(|r| r.starts_with("candidate:"))
                .collect();
            observed_candidates.sort_unstable();
            observed_candidates.dedup();
            let record =
                super::revision_uses::issued_candidate(db, &persona.id, candidate).map_err(
                    |err| {
                        if observed_candidates.is_empty() {
                            failure(format!("Unknown or invalid candidate {candidate:?}: {err}"))
                        } else {
                            failure(format!(
                                "Unknown or invalid candidate {candidate:?}: {err}. Observed candidate handle(s) supplied to this decision: {}",
                                observed_candidates.join(", ")
                            ))
                        }
                    },
                )?;
            if record.reference.kind != "candidate"
                || record.body["owner"] != persona.id
                || record.body["predecessor"] != json!(persona.model)
            {
                return Err(failure("candidate owner or predecessor mismatch"));
            }
            if let Some(prev_adoption) =
                adoption::candidate_already_adopted(db, &persona.id, candidate)?
            {
                return Err(failure(format!(
                    "Candidate {candidate} was already adopted in epoch {} (status: {:?}); cannot re-activate a previously adopted or rolled-back candidate. Propose and assess a fresh candidate revision instead.",
                    prev_adoption.epoch, prev_adoption.status
                )));
            }
            let candidate_input = super::character::observed_input(
                db, snapshot, candidate, "candidate",
            )?
            .ok_or_else(|| {
                if observed_candidates.is_empty() {
                    failure(format!(
                        "Read or select {candidate} in a preceding decision so its full record reaches you before activation"
                    ))
                } else {
                    failure(format!(
                        "Read or select {candidate} in a preceding decision so its full record reaches you before activation (observed candidate handle(s) supplied here: {})",
                        observed_candidates.join(", ")
                    ))
                }
            })?;
            let mut assessment = None;
            let mut verify_err: Option<String> = None;
            if persona.model.is_some() {
                if follow_up.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    return Err(failure(
                        "State what later behavior or outcome you intend to observe",
                    ));
                }
                for r in store::list(db, "assessment")? {
                    if r.body["candidate"] == *candidate
                        && r.body["completed"] == true
                        && r.body["owner"] == persona.id
                        && r.body["predecessor"] == json!(persona.model)
                    {
                        let observed = super::character::observed_input(
                            db,
                            snapshot,
                            &r.reference.handle(),
                            "assessment",
                        )?;
                        if observed.is_some() {
                            let authored_epoch: Option<u64> = db
                                .query_row(
                                    "SELECT i.snapshot
                                     FROM versions v
                                     JOIN invocations i ON i.id = v.invocation
                                     WHERE v.kind = 'assessment' AND v.id = ?1 AND v.revision = ?2",
                                    params![r.reference.id, r.reference.revision],
                                    |row| row.get::<_, String>(0),
                                )
                                .optional()?
                                .and_then(|snap_digest| store::object::<Snapshot>(db, &snap_digest).ok())
                                .map(|auth_snap| auth_snap.epoch);
                            if let Some(auth_epoch) = authored_epoch {
                                if auth_epoch != persona.epoch {
                                    verify_err = Some(format!(
                                        "Assessment {} was authored in epoch {auth_epoch}, not current epoch {}; run a fresh persona.assess in the current epoch before activating.",
                                        r.reference.handle(),
                                        persona.epoch
                                    ));
                                    continue;
                                }
                            }
                            match super::assessment::verify(db, &r) {
                                Ok(_) => {
                                    assessment = observed;
                                    break;
                                }
                                Err(err) => {
                                    verify_err = Some(format!(
                                        "Assessment {} failed validation: {err}",
                                        r.reference.handle()
                                    ));
                                }
                            }
                        }
                    }
                }
                if assessment.is_none() {
                    return Err(failure(verify_err.unwrap_or_else(|| {
                        "read a completed comparative assessment before activating a revision"
                            .into()
                    })));
                }
            }
            let assessment_handle = assessment
                .as_ref()
                .and_then(|s| s["reference"].as_str())
                .map(str::to_owned);
            let mut development_handle = None;
            if let Some(question) = record.body["development"].as_str() {
                let current = validate_activation_development_gate(
                    db,
                    &persona.id,
                    candidate,
                    question,
                    current_development.as_deref(),
                    snapshot,
                )?;
                let written_handle = apply_development_activation(
                    db,
                    current,
                    candidate,
                    question,
                    snapshot,
                    &record.body["model"],
                    &candidate_input,
                    assessment.as_ref(),
                    new_epoch,
                    reason,
                    follow_up.as_deref(),
                )?;
                development_handle = Some(written_handle);
            }
            let replacement = record.body["model"]
                .as_str()
                .ok_or_else(|| failure("candidate has no model"))?
                .to_owned();
            let mut inspected_evidence = Vec::new();
            let mut seen_ev = BTreeSet::new();
            let mut push_ev = |item: String| {
                if !item.trim().is_empty() && seen_ev.insert(item.clone()) {
                    inspected_evidence.push(item);
                }
            };
            push_ev(candidate.clone());
            if let Some(ref a) = assessment_handle {
                push_ev(a.clone());
            }
            if let Some(ref d) = development_handle {
                push_ev(d.clone());
            }
            for ev in record.body["evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                push_ev(ev.to_owned());
            }
            let transition = if prior_epoch == 0 {
                AdoptionTransition::InitialActivation
            } else {
                AdoptionTransition::Activation
            };
            SwitchContext {
                replacement,
                transition,
                candidate: Some(candidate.clone()),
                development: development_handle,
                assessment: assessment_handle,
                reason: reason.clone(),
                inspected_evidence,
                follow_up_plan: follow_up.clone(),
                restored_from_epoch: None,
            }
        }
        NextModel::Rollback {
            model,
            expected_model,
            reason,
            evidence,
        } => {
            let target_model = model.strip_prefix("object:").unwrap_or(model);
            let expected_norm = expected_model
                .strip_prefix("object:")
                .unwrap_or(expected_model);
            if persona.model.as_deref() != Some(expected_norm) || reason.trim().is_empty() {
                return Err(failure("rollback requires exact current model and reason"));
            }
            check_references_with_supplied(
                db,
                Some(snapshot.actor.as_str()),
                evidence,
                &snapshot.supplied_references,
            )?;
            if !evidence
                .iter()
                .any(|r| r.starts_with("experience:") && super::development::observed(snapshot, r))
            {
                return Err(failure(
                    "Rollback requires at least one supplied experience: reference in evidence",
                ));
            }
            let mut ancestor = context::model(db, persona)?.predecessor;
            let mut found = false;
            while let Some(digest) = ancestor {
                if digest == target_model {
                    found = true;
                    break;
                }
                let package: ModelPackage = store::object(db, &digest)?;
                ancestor = package.predecessor;
            }
            if !found {
                return Err(failure(
                    "rollback target is not an ancestor of your current model",
                ));
            }
            let mut restored_from_epoch: Option<u64> = adoption::list_for(db, Some(&persona.id))?
                .into_iter()
                .rev()
                .find(|rec| rec["wrapper_digest"].as_str() == Some(target_model))
                .and_then(|rec| rec["epoch"].as_u64());
            for mut question in store::list(db, "development")? {
                if question.body["owner"] != persona.id {
                    continue;
                }
                let mut changed = false;
                let rolled_back_this_question =
                    question.body["adoptions"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|a| a["model"] == expected_norm && a["epoch"] == prior_epoch)
                    });
                if rolled_back_this_question {
                    let rollback_entry = json!({
                        "decision": snapshot.invocation,
                        "from": expected_norm,
                        "to": target_model,
                        "work": snapshot.work,
                        "reason": reason,
                        "evidence": evidence,
                    });
                    if let Some(rollbacks) = question
                        .body
                        .get_mut("rollbacks")
                        .and_then(Value::as_array_mut)
                    {
                        rollbacks.push(rollback_entry);
                    } else if let Some(obj) = question.body.as_object_mut() {
                        obj.insert("rollbacks".to_owned(), json!([rollback_entry]));
                    } else {
                        return Err(failure("Development record body is not a JSON object"));
                    }
                    if question.body["interpretation"]["disposition"].as_str()
                        != Some("closed_no_change")
                    {
                        question.body["interpretation"]["disposition"] = json!("regressed");
                    }
                    question.body["revisit_after_event"] = json!(snapshot.observation_through);
                    changed = true;
                }
                if let Some(prev) = question.body["adoptions"]
                    .as_array()
                    .and_then(|rows| rows.iter().rev().find(|a| a["model"] == target_model))
                    .cloned()
                {
                    if restored_from_epoch.is_none() {
                        restored_from_epoch = prev["epoch"].as_u64();
                    }
                    if let Some(adoptions) = question.body["adoptions"].as_array_mut() {
                        adoptions.push(json!({
                            "candidate": prev["candidate"],
                            "origin": prev["origin"],
                            "reviewed_question": question.reference.handle(),
                            "decision": snapshot.invocation,
                            "work": snapshot.work,
                            "model": target_model,
                            "epoch": new_epoch,
                            "restored_from_epoch": prev["epoch"],
                            "kind": "rollback_restore",
                            "reason": reason,
                        }));
                        if !rolled_back_this_question
                            && question.body["interpretation"]["disposition"].as_str()
                                == Some("regressed")
                        {
                            question.body["interpretation"]["disposition"] = json!("uncertain");
                        }
                        question.body["revisit_after_event"] = json!(snapshot.observation_through);
                        changed = true;
                    }
                }
                if changed {
                    store::write(
                        db,
                        "development",
                        &question.reference.id,
                        question.reference.revision,
                        &question.body,
                        Some(&snapshot.invocation),
                    )?;
                }
            }
            if restored_from_epoch.is_none() {
                restored_from_epoch = db
                    .query_row(
                        "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END
                         FROM events e
                         JOIN objects o ON o.digest = e.digest
                         WHERE e.actor = ?1
                           AND e.target = ?1
                           AND e.kind = 'model_changed'
                           AND json_valid(CAST(o.bytes AS TEXT))
                           AND json_extract(CAST(o.bytes AS TEXT), '$.model') = ?2
                         ORDER BY e.seq DESC
                         LIMIT 1",
                        params![persona.id, target_model],
                        |r| r.get::<_, Option<i64>>(0),
                    )
                    .optional()?
                    .flatten()
                    .and_then(|e| u64::try_from(e).ok());
            }
            SwitchContext {
                replacement: target_model.to_owned(),
                transition: AdoptionTransition::Rollback,
                candidate: None,
                development: None,
                assessment: None,
                reason: reason.clone(),
                inspected_evidence: evidence.clone(),
                follow_up_plan: None,
                restored_from_epoch,
            }
        }
    };
    let package: ModelPackage = store::object(db, &ctx.replacement)?;
    package
        .validate(&FeatureContract::standard())
        .map_err(failure)?;
    if package.persona != persona.id {
        return Err(failure("replacement model belongs to another persona"));
    }
    let contract = FeatureContract::standard();
    let baseline_eval = package
        .evaluate(&contract, &Appraisal::default())
        .map_err(failure)?;
    store::put(db, &baseline_eval)?;
    let numerical = package.numerical_digest(&contract).map_err(failure)?;
    let previous_package = persona.model.clone();
    let prior_numerical = previous_package
        .as_deref()
        .map(|prior| {
            store::object::<ModelPackage>(db, prior)?
                .numerical_digest(&contract)
                .map_err(failure)
        })
        .transpose()?;
    let numerical_change = prior_numerical.as_ref().map(|n| n != &numerical);
    persona.model = Some(ctx.replacement.clone());
    persona.epoch = new_epoch;
    persona.lifecycle = "active".into();
    // The model belongs to the identity, not one task. Every cached appraisal
    // contains outputs from its former weights, including on stopped tasks.
    // Invalidate those pointers in this same activation transaction while
    // retaining their immutable evidence and each task's continuation.
    let mut invalidated = Vec::new();
    part.appraisal_use = None;
    let current_eval = part
        .last_evaluation
        .take()
        .or_else(|| prior_eval.map(str::to_owned))
        .or_else(|| prior_use.map(|u| u.evaluation.clone()));
    if let Some(reference) = current_eval {
        invalidated.push(json!({"work": part.work, "evaluation": reference}));
    }
    let other_participations: Vec<store::Record> = {
        let refs: Vec<Reference> = {
            let mut stmt = db.prepare_cached(
                "SELECT h.id, h.revision, h.digest
                 FROM heads h
                 JOIN objects o ON o.digest = h.digest
                 WHERE h.kind = 'participation'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT), '$.persona') = ?1
                   AND json_extract(CAST(o.bytes AS TEXT), '$.work') != ?2
                 ORDER BY h.id",
            )?;
            let collected = stmt
                .query_map(params![persona.id, snapshot.work], |row| {
                    Ok(Reference {
                        kind: "participation".into(),
                        id: row.get(0)?,
                        revision: row.get(1)?,
                        digest: row.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        refs.into_iter()
            .map(|reference| {
                Ok(store::Record {
                    body: store::object(db, &reference.digest)?,
                    reference,
                })
            })
            .collect::<Result<Vec<_>>>()?
    };
    for record in other_participations {
        if record.body["persona"] != persona.id || record.body["work"] == snapshot.work {
            continue;
        }
        let mut other: Participation = decode(&record.body)?;
        let had_use_eval = other.appraisal_use.take().map(|u| u.evaluation);
        let invalidated_eval = other.last_evaluation.take().or(had_use_eval);
        let mut bootstrap_cleaned = false;
        if ctx.transition == AdoptionTransition::InitialActivation {
            if !other.context.is_empty() {
                other.context.clear();
                bootstrap_cleaned = true;
            }
            if !other.tools.is_empty() {
                other.tools.clear();
                bootstrap_cleaned = true;
            }
            if !other.accepted
                && !other.declined
                && other.departure.is_none()
                && other.closed_by_activity.is_none()
            {
                if let Continuation::Ready { purpose } = &mut other.continuation {
                    if purpose.as_str() != "Consider the invitation" {
                        *purpose = "Consider the invitation".to_owned();
                        bootstrap_cleaned = true;
                    }
                }
            }
        }
        if invalidated_eval.is_some() || bootstrap_cleaned {
            store::write(
                db,
                "participation",
                &record.reference.id,
                record.reference.revision,
                &other,
                Some(&snapshot.invocation),
            )?;
            if let Some(reference) = invalidated_eval {
                invalidated.push(json!({"work": other.work, "evaluation": reference}));
            }
        }
    }
    let model_changed_seq = store::event(
        db,
        &snapshot.work,
        &snapshot.actor,
        &snapshot.actor,
        "model_changed",
        &json!({
            "choice": next,
            "previous_package": previous_package,
            "prior_numerical": prior_numerical,
            "numerical": numerical,
            "numerical_change": numerical_change,
            "epoch": persona.epoch,
            "model": persona.model,
            "invalidated_contextual_evaluations": invalidated,
        }),
        Some(&snapshot.invocation),
    )?;
    let next_persona_revision = snapshot
        .persona_revision
        .checked_add(1)
        .ok_or_else(|| failure("persona revision overflow"))?;
    let adoption_record = AdoptionRecord {
        owner: persona.id.clone(),
        epoch: persona.epoch,
        transition: ctx.transition,
        status: AdoptionStatus::ActiveUnderObservation,
        decision: format!("experience:{}@1", snapshot.invocation),
        model_changed_event: format!("experience:event-{model_changed_seq}@1"),
        work: snapshot.work.clone(),
        identity: format!("persona:{}@{next_persona_revision}", persona.id),
        wrapper_digest: ctx.replacement,
        numerical_digest: numerical,
        prior_wrapper_digest: previous_package,
        prior_numerical_digest: prior_numerical,
        numerical_change,
        candidate: ctx.candidate,
        development: ctx.development,
        assessment: ctx.assessment,
        reason: ctx.reason.clone(),
        inspected_evidence: ctx.inspected_evidence.clone(),
        follow_up_plan: ctx.follow_up_plan,
        restored_from_epoch: ctx.restored_from_epoch,
        invalidated_contextual_evaluations: invalidated,
        status_updated_by: None,
        status_reason: None,
        status_evidence: Vec::new(),
        superseded_by_adoption: None,
        created_unix: now(),
    };
    let adoption_ref = adoption::record_switch(db, &snapshot.invocation, &adoption_record)?;
    if ctx.transition == AdoptionTransition::Rollback && prior_epoch > 0 {
        let start_epoch = ctx.restored_from_epoch.unwrap_or(0).saturating_add(1);
        for epoch in start_epoch..=prior_epoch {
            adoption::mark_rolled_back(
                db,
                &persona.id,
                epoch,
                &snapshot.invocation,
                &adoption_ref.handle(),
                &ctx.reason,
                &ctx.inspected_evidence,
            )?;
        }
    }
    Ok(())
}

const RESULT_REVIEWS_UNACCEPTED_HINT: &str = "Note: result.reviews is read-only listing; to submit a review (result.review) or use work tools, first accept your invitation with peer.respond({\"accept\": true, \"commitment\": \"...\", \"reason\": \"...\"}) (or decline with accept: false).";
const RESULT_REVIEWS_ACCEPTED_HINT: &str = "Note: result.reviews is read-only listing; to submit a review, use result.review (singular) instead.";

fn input_has_review_submission_keys(input: &Value, unknown_only: bool) -> bool {
    const ALLOWED_TOP: &[&str] = &["offset", "page_size", "review", "subject"];
    const ALLOWED_SUBJECT: &[&str] = &["delivery", "artifacts", "inputs"];
    const SUBMISSION_KEYS: &[&str] = &[
        "verdict",
        "criterion",
        "finding",
        "expected_mandate",
        "evidence",
        "subject",
        "artifacts",
        "review",
        "comments",
        "package",
        "delivery",
    ];
    let Some(obj) = input.as_object() else {
        return false;
    };
    if obj.keys().any(|k| {
        let key = k.as_str();
        SUBMISSION_KEYS.contains(&key) && (!unknown_only || !ALLOWED_TOP.contains(&key))
    }) {
        return true;
    }
    if let Some(sub) = obj.get("subject").and_then(Value::as_object) {
        if sub.keys().any(|k| {
            let key = k.as_str();
            SUBMISSION_KEYS.contains(&key) && (!unknown_only || !ALLOWED_SUBJECT.contains(&key))
        }) {
            return true;
        }
    }
    false
}

fn enrich_result_reviews_validation_error(
    msg: &str,
    input: &Value,
    has_model: bool,
    accepted: bool,
) -> Option<String> {
    let is_unknown = msg.contains("unknown member") || msg.contains("unknown field");
    if has_model && !accepted {
        if is_unknown || input_has_review_submission_keys(input, false) {
            return Some(format!("{msg}. {RESULT_REVIEWS_UNACCEPTED_HINT}"));
        }
    } else if input_has_review_submission_keys(input, false) {
        return Some(format!("{msg}. {RESULT_REVIEWS_ACCEPTED_HINT}"));
    }
    None
}

fn is_user_facing_milestone_tool(tool: &str) -> bool {
    matches!(
        tool,
        "result.deliver" | "human.request" | "human.issue_packet" | "work.leave"
    )
}

fn unicode_char_5grams(normalized: &str) -> HashSet<[char; 5]> {
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() < 5 {
        return HashSet::new();
    }
    chars
        .windows(5)
        .map(|w| [w[0], w[1], w[2], w[3], w[4]])
        .collect()
}

fn collect_work_prompt_5grams(
    db: &Connection,
    work: &str,
    actor: &str,
    work_body: &Value,
) -> Result<HashSet<[char; 5]>> {
    let mut grams = HashSet::new();
    if let Some(need) = work_body["original_need"].as_str() {
        grams.extend(unicode_char_5grams(&normalize_reply_unicode(need)));
    }
    let digests: Vec<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT digest FROM events
             WHERE work = ?1
               AND target IN (?2, '*')
               AND kind IN ('user_message', 'requirements_amended')
             ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![work, actor], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for digest in digests {
        let Ok(body) = store::object::<Value>(db, &digest) else {
            continue;
        };
        for field in ["text", "amendment", "reason"] {
            if let Some(text) = body[field].as_str().filter(|s| !s.trim().is_empty()) {
                grams.extend(unicode_char_5grams(&normalize_reply_unicode(text)));
            }
        }
    }
    Ok(grams)
}

fn ensure_prompt_5grams<'a>(
    cache: &'a mut Option<HashSet<[char; 5]>>,
    db: &Connection,
    work: &str,
    actor: &str,
    work_body: &Value,
) -> Result<&'a HashSet<[char; 5]>> {
    if cache.is_none() {
        *cache = Some(collect_work_prompt_5grams(db, work, actor, work_body)?);
    }
    cache
        .as_ref()
        .ok_or_else(|| failure("prompt 5-gram cache unavailable"))
}

fn is_unicode_echo_or_near_duplicate(
    candidate: &str,
    existing: &str,
    prompt_5grams: &HashSet<[char; 5]>,
) -> bool {
    let cand_norm = normalize_reply_unicode(candidate);
    let exist_norm = normalize_reply_unicode(existing);
    if cand_norm.is_empty() || exist_norm.is_empty() {
        return false;
    }
    if cand_norm == exist_norm {
        return true;
    }
    if cand_norm.chars().count() < 24 || exist_norm.chars().count() < 24 {
        return false;
    }
    let cand_grams: HashSet<[char; 5]> = unicode_char_5grams(&cand_norm)
        .into_iter()
        .filter(|g| !prompt_5grams.contains(g))
        .collect();
    let exist_grams: HashSet<[char; 5]> = unicode_char_5grams(&exist_norm)
        .into_iter()
        .filter(|g| !prompt_5grams.contains(g))
        .collect();
    if cand_grams.len() < 10 || exist_grams.len() < 10 {
        return false;
    }
    let overlap = cand_grams.intersection(&exist_grams).count();
    let dice = (2.0 * overlap as f64) / (cand_grams.len() + exist_grams.len()) as f64;
    dice >= 0.55
}

/// Prevent duplicate unanswered user-facing replies from the same actor or
/// across peers (including `peer.message(to="user")`). Exploratory/internal
/// operations never bypass this gate; only user-facing milestone operations
/// (`result.deliver`, `human.request`, `human.issue_packet`, `work.leave`) do.
fn check_duplicate_user_reply(
    db: &Connection,
    snapshot: &Snapshot,
    part: &Participation,
    decision: &DecisionV5,
    work_body: &Value,
    is_social: bool,
) -> Result<()> {
    if snapshot.model.is_none() {
        return Ok(());
    }
    let origin = super::activity_requests::origin(db, &snapshot.work)?;
    let has_nonblank_reply = decision
        .reply
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let reply_targets_user = if has_nonblank_reply {
        let base_is_user = origin.as_ref().is_none_or(|o| o.requester == "user");
        base_is_user
            || decision.reply_to.as_deref().is_some_and(|parent| {
                super::experience::check_reply(
                    db,
                    &snapshot.work,
                    Some(&snapshot.actor),
                    "user",
                    parent,
                )
                .is_ok()
            })
    } else {
        false
    };
    let peer_msg_to_user_texts: Vec<&str> = if origin.is_some() {
        decision
            .operations
            .iter()
            .filter_map(|op| {
                (op.tool == "peer.message" && op.input["to"].as_str() == Some("user"))
                    .then(|| op.input["text"].as_str())
                    .flatten()
                    .filter(|t| !t.trim().is_empty())
            })
            .collect()
    } else {
        Vec::new()
    };
    let peer_msg_targets_user = !peer_msg_to_user_texts.is_empty();
    if !reply_targets_user && !peer_msg_targets_user {
        return Ok(());
    }
    if decision
        .operations
        .iter()
        .any(|op| is_user_facing_milestone_tool(&op.tool))
    {
        return Ok(());
    }
    let mut user_reply_texts: Vec<&str> = Vec::new();
    if reply_targets_user {
        if let Some(reply_text) = decision.reply.as_deref() {
            user_reply_texts.push(reply_text);
        }
    }
    user_reply_texts.extend(peer_msg_to_user_texts);

    let latest_user_seq: i64 = {
        let mut stmt = db.prepare_cached(
            "SELECT COALESCE(MAX(seq), 0) FROM events
             WHERE work = ?1
               AND target IN (?2, '*')
               AND kind IN (
                   'user_message',
                   'requirements_amended',
                   'user_acceptance',
                   'human_request_progress',
                   'activity_reopened'
               )",
        )?;
        stmt.query_row(params![snapshot.work, snapshot.actor], |r| r.get(0))?
    };
    let latest_own_reset_seq: i64 = {
        let mut stmt = db.prepare_cached(
            "SELECT COALESCE(MAX(seq), 0) FROM events
             WHERE work = ?1
               AND target IN (?2, '*')
               AND kind IN (
                   'user_message',
                   'requirements_amended',
                   'user_acceptance',
                   'explicit_resume',
                   'human_request_progress',
                   'activity_reopened',
                   'invitation'
               )",
        )?;
        stmt.query_row(params![snapshot.work, snapshot.actor], |r| r.get(0))?
    };

    let mut prompt_5grams: Option<HashSet<[char; 5]>> = None;

    // 1. Structural same-actor gate: an actor with an unanswered user reply
    //    since the last user input cannot send another non-milestone reply
    //    unless a direct peer message or peer delivery/review arrived since
    //    their previous reply (and even then, never echoing their own reply).
    let own_unanswered: Vec<(i64, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT seq, digest FROM events
             WHERE work = ?1
               AND seq > ?2
               AND actor = ?3
               AND target = 'user'
               AND kind IN ('reply', 'message')
             ORDER BY seq DESC
             LIMIT 10",
        )?;
        let collected = stmt
            .query_map(
                params![snapshot.work, latest_own_reset_seq, snapshot.actor],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    if let Some(&(last_own_user_reply_seq, _)) = own_unanswered.first() {
        let accepted_flag: i64 = if part.accepted { 1 } else { 0 };
        let peer_signal_since: bool = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events
                    WHERE work = ?1 AND seq > ?2 AND seq <= ?5
                      AND actor != ?3
                      AND (
                          (
                              target = ?3
                              AND kind IN (
                                  'message',
                                  'reply',
                                  'handoff_offered',
                                  'contribution_proposal',
                                  'asset_feedback',
                                  'request_reply',
                                  'request_delivery',
                                  'requester_message',
                                  'requester_review',
                                  'request_declined',
                                  'request_left',
                                  'request_joined'
                              )
                          )
                          OR (
                              target = '*'
                              AND ?4 = 1
                              AND kind IN ('delivery', 'package_review')
                          )
                      )
                )",
            )?;
            stmt.query_row(
                params![
                    snapshot.work,
                    last_own_user_reply_seq,
                    snapshot.actor,
                    accepted_flag,
                    snapshot.observation_through
                ],
                |r| r.get(0),
            )?
        };
        if !peer_signal_since {
            if is_social {
                return Err(failure(
                    "You already have an unanswered message to the user since the last user input; set reply: null, converse via peer.message, wait, or stop.",
                ));
            }
            if !part.accepted {
                return Err(failure(
                    "You already have an unanswered message to the user since the last user input; set reply: null and call peer.respond to accept or decline your invitation.",
                ));
            }
            return Err(failure(
                "You already have an unanswered message to the user since the last user input; set reply: null and continue working, coordinate via peer.message, or deliver via result.deliver.",
            ));
        }
        let p5 = ensure_prompt_5grams(
            &mut prompt_5grams,
            db,
            &snapshot.work,
            &snapshot.actor,
            work_body,
        )?;
        for (_, digest) in &own_unanswered {
            let Ok(body) = store::object::<Value>(db, digest) else {
                continue;
            };
            let Some(own_text) = body["text"].as_str().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            if user_reply_texts
                .iter()
                .any(|cand| is_unicode_echo_or_near_duplicate(cand, own_text, p5))
            {
                return Err(failure(
                    "Your reply repeats your own unanswered message to the user since the last user input; set reply: null and continue working, coordinate via peer.message, or deliver via result.deliver.",
                ));
            }
        }
    }

    // 2. Language-agnostic cross-peer gate (no `observation_through` cap so
    //    concurrent commits in `BEGIN IMMEDIATE` are caught deterministically).
    if !is_social {
        let peer_user_replies: Vec<(String, String)> = {
            let mut stmt = db.prepare_cached(
                "SELECT actor, digest FROM events
                 WHERE work = ?1
                   AND seq > ?2
                   AND actor != ?3
                   AND target = 'user'
                   AND kind IN ('reply', 'message')
                 ORDER BY seq DESC
                 LIMIT 20",
            )?;
            let collected = stmt
                .query_map(
                    params![snapshot.work, latest_user_seq, snapshot.actor],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        if !peer_user_replies.is_empty() {
            let p5 = ensure_prompt_5grams(
                &mut prompt_5grams,
                db,
                &snapshot.work,
                &snapshot.actor,
                work_body,
            )?;
            for (peer_actor, digest) in &peer_user_replies {
                let Ok(body) = store::object::<Value>(db, digest) else {
                    continue;
                };
                let Some(peer_text) = body["text"].as_str().filter(|s| !s.trim().is_empty()) else {
                    continue;
                };
                if user_reply_texts
                    .iter()
                    .any(|cand| is_unicode_echo_or_near_duplicate(cand, peer_text, p5))
                {
                    return Err(failure(format!(
                        "Your reply duplicates peer {peer_actor}'s unanswered message to the user since the last user input (see tray_2_commission.open_user_communications). Set reply: null and continue working, coordinate via peer.message, deliver via result.deliver, or ask a genuinely distinct question."
                    )));
                }
            }
        }
    }

    Ok(())
}

fn normalize_workspace_open_path(dir: Option<&Path>, raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = match dir {
        Some(base) => Path::new(trimmed)
            .strip_prefix(base)
            .unwrap_or_else(|_| Path::new(trimmed)),
        None => Path::new(trimmed),
    };
    stripped
        .to_str()
        .and_then(|s| super::workspace::normalize_relative_path(s).ok())
        .unwrap_or_else(|| {
            let mut s = stripped.to_string_lossy().into_owned();
            while let Some(rest) = s.strip_prefix("./") {
                s = rest.to_owned();
            }
            s
        })
}

fn workspace_open_disk_path_missing(dir: &Path, norm_path: &str) -> bool {
    let Ok(rel) = super::workspace::normalize_relative_path(norm_path) else {
        return false;
    };
    match std::fs::symlink_metadata(dir.join(&rel)) {
        Ok(_) => false,
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

fn has_pending_workspace_write(db: &Connection, work: &str, norm_path: &str) -> Result<bool> {
    if let Some(head) = store::get_workspace_file(db, norm_path)? {
        if let Some(outbox_id) = head.outbox_id.as_deref() {
            let active: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE id=?1 AND state IN ('pending','dispatched'))",
                [outbox_id],
                |r| r.get(0),
            )?;
            if active {
                return Ok(true);
            }
        }
    }
    let mut stmt = db.prepare_cached(
        "SELECT o.bytes FROM outbox x JOIN objects o ON o.digest = x.operation
         WHERE x.work = ?1 AND x.state IN ('pending', 'dispatched')",
    )?;
    let mut rows = stmt.query([work])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        if let Ok(op) = serde_json::from_slice::<Operation>(&bytes) {
            if op.tool == "workspace.write" {
                if let Some(p) = op.input["path"].as_str() {
                    if super::workspace::normalize_relative_path(p)
                        .is_ok_and(|np| np == norm_path)
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

fn extract_cannot_open_quoted_paths(error_text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let needle = "Cannot open \"";
    let mut rest = error_text;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        let mut out = String::new();
        let mut chars = after.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => {
                    if let Some(esc) = chars.next() {
                        match esc {
                            '\\' => out.push('\\'),
                            '"' => out.push('"'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => {
                                out.push('\\');
                                out.push(other);
                            }
                        }
                    }
                }
                other => out.push(other),
            }
        }
        if closed && !out.is_empty() {
            found.push(out);
        }
        rest = after;
    }
    found
}

fn new_events_has_failed_workspace_open(
    data: &Value,
    dir: Option<&Path>,
    norm_path: &str,
    raw_path: &str,
) -> bool {
    for ev in tray::new_events(data) {
        if ev["kind"].as_str() != Some("tool_result")
            || ev["body"]["tool"].as_str() != Some("workspace.open")
        {
            continue;
        }
        let res = &ev["supplied_result"];
        if res.is_null() {
            continue;
        }
        if let Some(missing) = res["missing_paths"].as_array() {
            if missing.iter().filter_map(Value::as_str).any(|p| {
                normalize_workspace_open_path(dir, p) == norm_path || p == norm_path || p == raw_path
            }) {
                return true;
            }
        }
        if let Some(err) = res["error"].as_str() {
            let quoted_matches = extract_cannot_open_quoted_paths(err)
                .into_iter()
                .any(|p| {
                    normalize_workspace_open_path(dir, &p) == norm_path
                        || p == norm_path
                        || p == raw_path
                });
            if quoted_matches {
                return true;
            }
            let mentions_not_found = err.contains("Cannot open")
                || err.contains("NotFound")
                || err.contains("No such file")
                || err.contains("os error 2");
            if mentions_not_found
                && (err.contains(&format!("{norm_path:?}"))
                    || err.contains(&format!("\"./{norm_path}\""))
                    || err.contains(&format!("{raw_path:?}")))
            {
                return true;
            }
        }
    }
    false
}

fn guard_workspace_open(
    db: &Connection,
    snapshot: &Snapshot,
    op: &Operation,
    working_dir: Option<&Path>,
    written_workspace_paths: &HashSet<String>,
) -> Result<()> {
    let open_req: super::workspace::open::Open = decode(&op.input)?;
    if open_req.paths.is_empty() {
        return Ok(());
    }
    let Some(dir) = working_dir.filter(|d| d.is_dir()) else {
        return Ok(());
    };
    for source in &open_req.paths {
        let raw_path = match source {
            super::workspace::open::Source::File(p) => p.as_str(),
            super::workspace::open::Source::Range { path, .. } => path.as_str(),
        };
        let norm_path = normalize_workspace_open_path(Some(dir), raw_path);
        if norm_path.is_empty() {
            continue;
        }
        if written_workspace_paths.contains(&norm_path)
            || has_pending_workspace_write(db, &snapshot.work, &norm_path)?
        {
            continue;
        }
        if !workspace_open_disk_path_missing(dir, &norm_path) {
            continue;
        }
        if let Some((handle, asset_path, owner)) =
            super::workspace::open::find_active_studio_asset_by_path(
                db,
                &snapshot.work,
                &norm_path,
            )?
        {
            return Err(failure(format!(
                "workspace.open({norm_path:?}) rejected: \"{asset_path}\" is not a host disk file — it is a virtual Studio library asset ({handle}, owner: {owner}) created by asset.save. Read it with asset.read({{\"reference\":\"{handle}\"}}) or add \"{handle}\" to next_context.references instead of workspace.open."
            )));
        }
        if new_events_has_failed_workspace_open(&snapshot.data, Some(dir), &norm_path, raw_path) {
            let diag = super::workspace::open::suggest_missing_path_diagnostics(
                db,
                &snapshot.work,
                dir,
                std::slice::from_ref(&norm_path),
            );
            return Err(failure(format!(
                "Repeated workspace.open({norm_path:?}) rejected: that path already failed as missing on disk in new_events and still does not exist. {} Do not repeat failed workspace.open calls; call workspace.list({{\"directory\":\".\"}}) first or open an existing disk path.",
                diag["message"].as_str().unwrap_or("")
            )));
        }
    }
    Ok(())
}

fn read_body_satisfies_request(
    view: &Value,
    req_start: Option<usize>,
    req_end: Option<usize>,
) -> Option<(usize, usize, usize)> {
    use super::context::read_observations::{ByteView, ReadBody};
    match ReadBody::from_result(view)? {
        ReadBody::Record => {
            if req_start.is_none() && req_end.is_none() {
                let total = serde_json::to_string(&view["record"])
                    .map(|s| s.len())
                    .unwrap_or(0);
                Some((total, 0, total))
            } else {
                None
            }
        }
        ReadBody::Bytes {
            view: ByteView::Text | ByteView::Image,
            range,
            total,
        } => {
            let s = usize::try_from(range.start).ok()?;
            let e = usize::try_from(range.end).ok()?;
            let total = usize::try_from(total).ok()?;
            let raw_s = req_start.unwrap_or(0);
            if req_end.is_some_and(|end| raw_s > end) {
                return None;
            }
            let want_s = raw_s.min(total);
            let want_e = req_end.unwrap_or(total).min(total);
            if want_s <= want_e && want_s >= s && want_e <= e {
                Some((total, s, e))
            } else {
                None
            }
        }
        ReadBody::Bytes {
            view: ByteView::NoText,
            ..
        } => None,
    }
}

type TurnReadEntry = (String, String, Option<usize>, Option<usize>, Value);

fn find_already_supplied_read(
    data: &Value,
    seen_in_this_turn: &[TurnReadEntry],
    reference: &str,
    req_start: Option<usize>,
    req_end: Option<usize>,
) -> Option<(String, usize, usize, usize)> {
    // 1. tray_3_chosen_pages.selected_resources (exact reference match only;
    //    never collapse asset:<id>@<rev> onto object:<sha256>).
    for (idx, item) in tray::selected_resources(data).iter().enumerate() {
        if item["reference"].as_str() != Some(reference) {
            continue;
        }
        if let Some((total, s, e)) = read_body_satisfies_request(item, req_start, req_end) {
            return Some((
                format!("tray_3_chosen_pages.selected_resources[{idx}]"),
                total,
                s,
                e,
            ));
        }
    }

    // 2. tray_2_commission.new_events (tool_result from asset.read / persona.read).
    for (idx, ev) in tray::new_events(data).iter().enumerate() {
        if ev["kind"].as_str() != Some("tool_result") {
            continue;
        }
        if !matches!(
            ev["body"]["tool"].as_str(),
            Some("asset.read" | "persona.read")
        ) {
            continue;
        }
        let res = &ev["supplied_result"];
        if res["reference"].as_str() != Some(reference) {
            continue;
        }
        if let Some((total, s, e)) = read_body_satisfies_request(res, req_start, req_end) {
            return Some((
                format!("tray_2_commission.new_events[{idx}].supplied_result"),
                total,
                s,
                e,
            ));
        }
    }

    // 3. Top-level work record when requesting the exact work handle without byte range.
    if req_start.is_none()
        && req_end.is_none()
        && data["work"]["reference"].as_str() == Some(reference)
        && data["work"]["record"].is_object()
        && data["work"]["body_not_supplied"] != true
    {
        let total = serde_json::to_string(&data["work"]["record"])
            .map(|s| s.len())
            .unwrap_or(0);
        return Some(("work.record".to_owned(), total, 0, total));
    }

    // 4. Earlier read executed in this same decision.
    for (prev_op_id, prev_ref, prev_start, prev_end, prev_result) in seen_in_this_turn {
        if prev_ref != reference {
            continue;
        }
        if let Some((total, s, e)) = read_body_satisfies_request(prev_result, req_start, req_end) {
            return Some((
                format!("earlier operation {prev_op_id} in this decision"),
                total,
                s,
                e,
            ));
        }
        if *prev_start == req_start && *prev_end == req_end {
            let total = prev_result["bytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let s = req_start.unwrap_or(0).min(total);
            let e = req_end.unwrap_or(total).min(total);
            return Some((
                format!("earlier operation {prev_op_id} in this decision"),
                total,
                s,
                e,
            ));
        }
    }

    None
}

/// Read both authorities inside the same transaction that records their effects.
/// Reopening an already adopted call returns its original choice.
pub fn adopt(store: &mut Store, call: &str) -> Result<DecisionV5> {
    // Phase 1 (`BEGIN DEFERRED` read snapshot — zero SQLite write lock):
    // deserialize the retained snapshot, verify completion + provider_outputs
    // (zstd decompression + SHA-256 + JSON verification), and parse DecisionV5.
    let (
        work,
        actor,
        state,
        source,
        response,
        receipt,
        snapshot,
        retained,
        preloaded_grounded_urls,
    ) = store.snapshot(|db| {
            let (work, actor, state, source, response, receipt): (
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
            ) = db.query_row(
                "SELECT work,actor,state,snapshot,response,receipt FROM invocations WHERE id=?1",
                [call],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?;
            if !matches!(state.as_str(), "responded" | "accepted") {
                return Err(failure("invocation has no adoptable retained response"));
            }
            let snapshot = store::object::<Snapshot>(db, &source)?;
            if snapshot.invocation != call || snapshot.work != work || snapshot.actor != actor {
                return Err(failure("retained snapshot does not own this invocation"));
            }
            let response = response.ok_or_else(|| failure("missing retained response"))?;
            let bytes = store::bytes(db, &response)?;
            let receipt_digest = receipt
                .as_deref()
                .ok_or_else(|| failure("Missing completed provider receipt"))?;
            store::verify_completion(
                db,
                call,
                &actor,
                &work,
                &source,
                &response,
                receipt_digest,
                "responded",
            )?;
            let receipt_body: Value = store::object(db, receipt_digest)?;
            super::provider_evidence::check_final(db, receipt_digest, &receipt_body, &bytes)?;
            let retained = parse_decision(&bytes)?;
            if retained.invocation != call {
                return Err(failure("response must name the invocation that produced it"));
            }
            let preloaded_grounded_urls = if state != "accepted"
                && retained
                    .operations
                    .iter()
                    .any(|op| op.tool == "result.deliver")
            {
                preload_grounded_work_urls(db, &work, &actor, &snapshot).ok()
            } else {
                None
            };
            Ok((
                work,
                actor,
                state,
                source,
                response,
                receipt,
                snapshot,
                retained,
                preloaded_grounded_urls,
            ))
        })?;
    if state == "accepted" {
        return Ok(retained);
    }

    // Pure CPU pre-validation outside any SQLite transaction. Results are stored
    // and checked at their original positions inside `BEGIN IMMEDIATE` so every
    // freshness/control error retains exact precedence.
    let pre_ops_validation: std::result::Result<Vec<usize>, (Option<usize>, super::Error)> = (|| {
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        for (ordinal, op) in retained.operations.iter().enumerate() {
            if op.id.trim().is_empty() {
                return Err((
                    Some(ordinal),
                    failure(format!("operations[{ordinal}].id must be nonblank")),
                ));
            }
            if let Some(prior) = ids.insert(op.id.as_str(), ordinal) {
                return Err((
                    Some(ordinal),
                    failure(format!(
                        "operations[{ordinal}].id {:?} duplicates operations[{prior}].id; every operation in a decision must have a distinct id",
                        op.id
                    )),
                ));
            }
            if let Err(error) = tools::validate(&op.tool, &op.input) {
                return Err((
                    Some(ordinal),
                    failure(format!("operations[{ordinal}] ({}): {error}", op.tool)),
                ));
            }
        }
        order_operations_for_aliases(&retained.operations).map_err(|err| (None, err))
    })();
    let pre_next_tools_result: Result<()> = (|| {
        for name in &retained.next_context.tools {
            tools::describe(name)?;
        }
        Ok(())
    })();

    // Phase 2 (`BEGIN IMMEDIATE`): re-verify invocation row atomically and commit effects.
    let workspace_root = store.root.clone();
    let tx_result = store.transaction(|db| {
        let (work_tx, actor_tx, state_tx, source_tx, response_tx, receipt_tx): (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
        ) = db.query_row(
            "SELECT work,actor,state,snapshot,response,receipt FROM invocations WHERE id=?1",
            [call],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;
        if !matches!(state_tx.as_str(), "responded" | "accepted") {
            return Err(failure("invocation has no adoptable retained response"));
        }
        if work_tx != work
            || actor_tx != actor
            || source_tx != source
            || response_tx.as_deref() != Some(response.as_str())
            || receipt_tx != receipt
        {
            return Err(failure("invocation record changed before adoption"));
        }
        if state_tx == "accepted" {
            return Ok((retained, None));
        }
        let adopt_now = now();
        let snapshot = &snapshot;
        let decision = &retained;
        let first_event_exclusive:i64=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
        if store::stopped(db,&snapshot.work,&snapshot.actor)?.is_some(){return Err(failure("control changed before adoption"));}
        if snapshot.data["control_versions"]!=store::control_versions(db,&snapshot.work,&snapshot.actor)?{
            return Err(failure("control revision changed during this decision"));
        }
        let work_record = store::required(db, "work", &snapshot.work)?;
        if work_record.reference.handle() != snapshot.data["work"]["reference"].as_str().unwrap_or("") {
            return Err(failure("requirements changed during this decision; reconsider the amended need"));
        }
        let p=store::required(db,"persona",&snapshot.actor)?;
        let part_record=store::required(db,"participation",&format!("{}/{}",snapshot.work,snapshot.actor))?;
        let mut persona:Persona=decode(&p.body)?;let mut part:Participation=decode(&part_record.body)?;
        if p.reference.revision!=snapshot.persona_revision||part_record.reference.revision!=snapshot.participation_revision||persona.epoch!=snapshot.epoch||persona.model!=snapshot.model {return Err(failure("stale decision authority"));}
        let leaving_or_declining = decision.operations.iter().any(|op| {
            op.tool == "work.leave"
                || (op.tool == "peer.respond" && op.input["accept"].as_bool() == Some(false))
        });
        if snapshot.model.is_some()
            && matches!(decision.continuation, Continuation::Stop { .. })
            && part.departure.is_none()
            && !part.declined
            && !leaving_or_declining
        {
            let acceptance_seq = store::latest_acceptance_seq(db, &snapshot.work, &snapshot.actor)?;
            let concurrent_operator_event: bool = db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM events e
                    WHERE e.work = ?1
                      AND e.seq > ?2
                      AND e.kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume', 'delegated_consultation', 'delegated_task_completed')
                      AND (
                        e.target = ?3
                        OR (
                          e.target = '*'
                          AND EXISTS(SELECT 1 FROM events j WHERE j.work = e.work AND j.target = ?3 AND j.kind = 'invitation' AND j.seq <= e.seq)
                          AND (
                            e.kind = 'requirements_amended'
                            OR (?4 IS NOT NULL AND e.seq >= ?4)
                          )
                        )
                      )
                )",
                params![snapshot.work, snapshot.cursor, snapshot.actor, acceptance_seq],
                |r| r.get(0),
            )?;
            if concurrent_operator_event {
                return Err(Box::new(ConcurrentOperatorEvent(
                    "A new operator event arrived while you were deciding to stop; observe it before stopping".into(),
                )));
            }
            let dispatching_workcell = decision
                .operations
                .iter()
                .any(|op| op.tool == "workcell.dispatch");
            let active_delegated_task: bool = db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM delegated_tasks
                    WHERE work = ?1
                      AND actor = ?2
                      AND status IN ('queued', 'running', 'waiting_consultation')
                )",
                params![snapshot.work, snapshot.actor],
                |r| r.get(0),
            )?;
            if dispatching_workcell || active_delegated_task {
                return Err(failure(
                    "Cannot choose continuation=stop while you own active delegated workcell tasks (`queued`/`running`/`waiting_consultation`) or are calling `workcell.dispatch`. Use `continuation=wait` (with `on_events: ['delegated_consultation', 'delegated_task_completed']`) or `continuation=ready` so consultations and task completions wake you.",
                ));
            }
        }
        if decision.version!=5{return Err(failure("DecisionV5.version must be 5 and next_context must explicitly contain references, tools and working_note; ModelPackage.version is separately 1"));}
        if decision.work.reason.trim().is_empty(){return Err(failure("work judgment needs a reason"));}
        let mut canonical_work_evidence = decision.work.evidence.clone();
        for r in &mut canonical_work_evidence {
            if let Some(full) = canonicalize_object_prefix(r, &snapshot.supplied_references) {
                *r = full.to_owned();
            }
        }
        check_references_with_supplied(
            db,
            persona.model.is_some().then_some(snapshot.actor.as_str()),
            &canonical_work_evidence,
            &snapshot.supplied_references,
        )?;
        if let Continuation::Ready { purpose } = &decision.continuation {
            if purpose.trim().is_empty() {
                return Err(failure("ready needs a purpose"));
            }
        }
        let is_social = work_record.body["kind"].as_str() == Some("social");
        let switching = !matches!(decision.next_model, NextModel::Preserve);
        let next_tools_set: BTreeSet<&str> = decision
            .next_context
            .tools
            .iter()
            .map(String::as_str)
            .collect();
        let part_tools_set: BTreeSet<&str> = part.tools.iter().map(String::as_str).collect();
        let empty_op_ready = snapshot.model.is_some()
            && matches!(decision.continuation, Continuation::Ready { .. })
            && decision.operations.is_empty()
            && matches!(decision.next_model, NextModel::Preserve)
            && matches!(
                decision.maintenance.character(),
                PersonalMaintenance::NoChange { .. }
            )
            && same_context_resources(
                &preserve_context_order(&part.context, &decision.next_context.references),
                &part.context,
            )
            && next_tools_set == part_tools_set
            && !matches!(
                decision.next_context.appraisal,
                AppraisalChoice::Evaluate { .. } | AppraisalChoice::Refresh { .. }
            );
        if empty_op_ready {
            let reply_blank = decision.reply.as_deref().is_none_or(|s| s.trim().is_empty());
            if reply_blank {
                if !part.accepted {
                    return Err(failure(
                        "Continuation 'ready' with zero operations, no reply, and unchanged context/tools would spin without progress. Your invitation is still pending — only YOU can call peer.respond({accept:true, commitment:\"...\", reason:\"...\"}) or accept:false with maintenance:{\"kind\":\"no_change\"}; the user cannot accept on your behalf.",
                    ));
                } else if is_social {
                    return Err(failure(
                        "Continuation 'ready' with zero operations, no reply, and unchanged context/tools would spin without progress. Wait with continuation {\"kind\":\"wait\",\"reason\":\"...\",\"wake_at_unix\":null,\"on_events\":[\"peer_message\",\"user_message\"]}, choose an honest 'stop', or send a peer.message if you have something substantive to add.",
                    ));
                } else {
                    return Err(failure(
                        "Continuation 'ready' with zero operations, no reply, and unchanged context/tools would spin without progress (working_note changes alone do not count as progress). Wait with continuation {\"kind\":\"wait\",\"reason\":\"...\",\"wake_at_unix\":null,\"on_events\":[\"user_message\",\"peer_message\",\"delivery\"]}, include a concrete work operation (e.g. web.search, workspace/asset craft), or choose an honest 'stop'.",
                    ));
                }
            }
        }
        let accepting_this_turn = decision
            .operations
            .iter()
            .any(|op| op.tool == "peer.respond" && op.input["accept"].as_bool() == Some(true));
        let mut auto_wait_after_claimed_complete = false;
        if snapshot.model.is_some() && matches!(decision.continuation, Continuation::Ready { .. }) {
            let has_external_turn_op = decision
                .operations
                .iter()
                .any(|op| tools::is_external(&op.tool));
            let has_pending_outbox = if has_external_turn_op {
                true
            } else {
                let mut stmt = db.prepare_cached(
                    "SELECT EXISTS(
                        SELECT 1 FROM outbox
                        WHERE work = ?1 AND actor = ?2 AND state IN ('pending', 'dispatched')
                    )",
                )?;
                stmt.query_row(params![snapshot.work, snapshot.actor], |r| r.get(0))?
            };
            if !has_pending_outbox {
                let issues_claimed_complete_delivery = decision
                    .operations
                    .iter()
                    .any(|op| is_claimed_complete_delivery_op(&op.tool, &op.input));
                if issues_claimed_complete_delivery {
                    // Rather than rolling back an entire valid asset.save + claimed_complete delivery,
                    // transition cleanly to waiting on operator/peer feedback after committing.
                    auto_wait_after_claimed_complete = true;
                }
                let sufficient_with_empty_remaining = matches!(
                    decision.work.status,
                    Judgment::SharedSufficient | Judgment::IndividualSufficient
                ) && !decision
                    .work
                    .remaining
                    .iter()
                    .any(|r| !r.trim().is_empty());
                let has_character_op = decision
                    .operations
                    .iter()
                    .any(|op| tools::Channel::PersonaMaintenance.required(&op.tool));
                if sufficient_with_empty_remaining
                    && !switching
                    && !accepting_this_turn
                    && !auto_wait_after_claimed_complete
                    && !has_character_op
                    && !matches!(decision.next_context.appraisal, AppraisalChoice::Refresh { .. })
                {
                    return Err(failure(
                        "Cannot choose continuation \"ready\" when work.status is sufficient with empty remaining and zero external operations queued; choose continuation \"wait\" (e.g. on_events: [\"user_message\", \"peer_message\"]) or \"stop\", or set work.status to \"ongoing\"/\"partial\" with concrete remaining items if work is still needed.",
                    ));
                }
            }
        }
        if snapshot.model.is_none()
            && matches!(decision.next_model, NextModel::Preserve)
            && !matches!(decision.continuation, Continuation::Ready { .. })
        {
            return Err(failure(
                "Closed-curtain birth requires continuation {\"kind\":\"ready\",\"purpose\":\"...\"} until your initial character model is activated (cannot wait or stop while identity.active_model is null).",
            ));
        }
        if snapshot.model.is_none()
            && decision.operations.is_empty()
            && matches!(decision.next_model, NextModel::Preserve)
        {
            let existing_initials = unadopted_initial_birth_candidates(db, &snapshot.actor)?;
            if let Some(latest) = existing_initials.last() {
                let latest_handle = latest.reference.handle();
                return Err(failure(format!(
                    "Closed-curtain birth cannot take a no-op turn (operations: [], next_model: preserve) while identity.active_model is null. Beat 2: inspect candidate {latest_handle} and either activate it in an operation-free turn with maintenance: {{\"kind\":\"detailed\",\"character\":{{\"kind\":\"change\",\"reason\":\"...\"}}}}, next_model: {{\"kind\":\"activate\",\"candidate\":\"{latest_handle}\",\"expected_model\":null,\"reason\":\"...\"}}, reply: null, continuation: {{\"kind\":\"ready\",\"purpose\":\"...\"}}, or forge one repaired birth candidate via persona.initialize if Beat 1 diagnostics are flawed."
                )));
            }
            return Err(failure(
                "Closed-curtain birth cannot take a no-op turn (operations: [], next_model: preserve) while identity.active_model is null. Beat 1: call persona.initialize with maintenance: {\"kind\":\"detailed\",\"character\":{\"kind\":\"change\",\"reason\":\"...\"}}, reply: null, continuation: {\"kind\":\"ready\",\"purpose\":\"...\"} to forge your initial character compass candidate.",
            ));
        }
        let mut auto_ready_purpose: Option<String> = None;
        let mut strip_dead_workcell_wait_events = false;
        if let Continuation::Wait{wake_at_unix,on_events,on_peer_settled,on_peer_publication,..}=&decision.continuation {
            let has_async_op = decision
                .operations
                .iter()
                .any(|op| is_async_wait_tool(&op.tool));
            let has_async_or_workcell_or_reply = decision.reply.is_some() || has_async_op;
            let has_peer_message = decision
                .operations
                .iter()
                .any(|op| op.tool == "peer.message");
            let delivering_this_turn = decision
                .operations
                .iter()
                .any(|op| op.tool == "result.deliver");
            let has_internal_read_query = decision
                .operations
                .iter()
                .any(|op| is_auto_ready_internal_query_tool(&op.tool));
            if !leaving_or_declining
                && !is_social
                && accepting_this_turn
                && !has_async_or_workcell_or_reply
            {
                auto_ready_purpose = Some(AUTO_READY_ACCEPT_PURPOSE.to_owned());
            } else if !leaving_or_declining
                && has_internal_read_query
                && !has_async_or_workcell_or_reply
                && !has_peer_message
                && !delivering_this_turn
            {
                let has_live_pending_outbox: bool = db
                    .prepare_cached(
                        "SELECT EXISTS(
                            SELECT 1 FROM outbox
                            WHERE work = ?1 AND actor = ?2 AND state IN ('pending', 'dispatched')
                        )",
                    )?
                    .query_row(params![snapshot.work, snapshot.actor], |r| r.get(0))?;
                let has_live_owned_workcell: bool = db
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM delegated_tasks
                            WHERE work=?1 AND actor=?2 AND status IN ('queued','running','waiting_consultation')
                        )",
                        params![snapshot.work, snapshot.actor],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    != 0;
                if !has_live_pending_outbox && !has_live_owned_workcell {
                    auto_ready_purpose = Some(AUTO_READY_INTERNAL_QUERY_PURPOSE.to_owned());
                }
            }
            if auto_ready_purpose.is_none() {
                let answering_consultation_this_turn = decision
                    .operations
                    .iter()
                    .any(|op| op.tool == "workcell.answer_consultation");
                if !answering_consultation_this_turn {
                    let pending_consultation_id: Option<String> = rusqlite::OptionalExtension::optional(
                        db.query_row(
                            "SELECT c.consultation_id FROM delegated_consultations c
                             JOIN delegated_tasks t ON t.task_id = c.task_id
                             WHERE c.work=?1 AND c.target_actor=?2 AND c.status='pending'
                               AND c.expires_at >= ?3
                               AND t.status IN ('queued','running','waiting_consultation')
                             ORDER BY c.created ASC LIMIT 1",
                            params![snapshot.work, snapshot.actor, now()],
                            |r| r.get::<_, String>(0),
                        ),
                    )?;
                    if let Some(cid) = pending_consultation_id {
                        return Err(failure(format!(
                            "Pending workcell consultation '{cid}' is waiting for YOUR reply right now. Do not wait without answering it — call workcell.answer_consultation({{\"consultation_id\":\"{cid}\",\"reply\":\"<your grounded reply>\"}}) in your own voice this turn with continuation {{\"kind\":\"wait\",\"on_events\":[\"delegated_task_completed\",\"delegated_consultation\",\"peer_message\",\"user_message\"]}}."
                        )));
                    }
                }
                if on_events
                    .iter()
                    .any(|e| is_dead_workcell_wait_event(e))
                    && !decision.operations.iter().any(|op| op.tool == "workcell.dispatch")
                    && !delivering_this_turn
                {
                    let owns_live_workcell: bool = db
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM delegated_tasks
                                WHERE work=?1 AND actor=?2 AND status IN ('queued','running','waiting_consultation')
                            ) OR EXISTS(
                                SELECT 1 FROM delegated_consultations c
                                JOIN delegated_tasks t ON t.task_id = c.task_id
                                WHERE c.work=?1 AND c.target_actor=?2 AND c.status='pending'
                                  AND t.status IN ('queued','running','waiting_consultation')
                            )",
                            params![snapshot.work, snapshot.actor],
                            |r| r.get::<_, i64>(0),
                        )
                        .unwrap_or(0)
                        != 0;
                    if !owns_live_workcell {
                        let has_other_valid_wake_event = on_events.iter().any(|e| {
                            !is_dead_workcell_wait_event(e)
                                && !e.trim().is_empty()
                                && (e.starts_with('$')
                                    || e.starts_with("human_request:")
                                    || store::is_known_wait_event_filter(e))
                        });
                        if has_other_valid_wake_event {
                            strip_dead_workcell_wait_events = true;
                        } else {
                            let completed_task_info: Option<(String, Option<String>)> =
                                rusqlite::OptionalExtension::optional(db.query_row(
                                    "SELECT task_id, result_digest FROM delegated_tasks
                                     WHERE work=?1 AND actor=?2 AND status='completed'
                                     ORDER BY updated DESC LIMIT 1",
                                    params![snapshot.work, snapshot.actor],
                                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                                ))?;
                            let actor_delivery_count: i64 = db
                                .query_row(
                                    "SELECT COUNT(*) FROM events
                                     WHERE work=?1 AND actor=?2 AND kind='delivery'",
                                    params![snapshot.work, snapshot.actor],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0);
                            if let Some((completed_tid, result_digest)) =
                                completed_task_info.filter(|_| actor_delivery_count == 0)
                            {
                                let ref_hint = result_digest
                                    .as_deref()
                                    .map(|d| format!(" (result_reference: `object:{d}`)"))
                                    .unwrap_or_default();
                                return Err(failure(format!(
                                    "Your delegated workcell `{completed_tid}` ALREADY completed{ref_hint}, and `delegated_task_completed` never wakes peers for other personas' tasks! Publish your findings now via `asset.save` and either close your slice with `work.outcome(..., state:\"claimed_complete\", remaining:[])` + `peer.message` to coordinate with the team, or issue `result.deliver` (citing `object:<result_digest>` in evidence) with continuation:\"wait\" (on_events:[\"user_message\",\"peer_message\"]) or \"stop\"."
                                )));
                            }
                            return Err(failure(
                                "You currently own zero active delegated workcells (`delegated_task_completed` / `delegated_consultation` only wakes the task owner, and any rejected prior turn rolled back ALL its operations including `workcell.dispatch`). Call `workcell.dispatch` on an idle surface now, continue with continuation:\"ready\", or wait on `peer_message`/`delivery`/`room_update` instead.",
                            ));
                        }
                    }
                }
                let effective_on_events: Vec<String> = if strip_dead_workcell_wait_events {
                    on_events
                        .iter()
                        .filter(|e| !is_dead_workcell_wait_event(e))
                        .cloned()
                        .collect()
                } else {
                    on_events.clone()
                };
                let is_noop_wait = decision.operations.is_empty();
                let is_peer_message_only_wait =
                    !is_noop_wait && decision.operations.iter().all(|op| op.tool == "peer.message");
                if !is_social
                    && snapshot.model.is_some()
                    && part.accepted
                    && decision.reply.is_none()
                    && wake_at_unix.is_none()
                    && on_peer_settled.is_empty()
                    && on_peer_publication.is_empty()
                    && (is_noop_wait || is_peer_message_only_wait)
                {
                    let actor_has_progress_or_pending: bool = db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM outbox WHERE work=?1 AND actor=?2 AND state IN ('pending','dispatched'))
                                 OR EXISTS(SELECT 1 FROM delegated_tasks WHERE work=?1 AND actor=?2 AND status IN ('queued','running','waiting_consultation'))
                                 OR EXISTS(
                                     SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
                                     WHERE h.kind IN ('outcome', 'asset', 'delivery', 'human_request')
                                       AND json_valid(CAST(o.bytes AS TEXT))
                                       AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
                                       AND (
                                         h.kind != 'outcome'
                                         OR COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.state'), '') NOT IN ('withdrawn', 'abandoned')
                                       )
                                       AND (
                                         json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?2
                                         OR json_extract(CAST(o.bytes AS TEXT), '$.last_content_author') = ?2
                                         OR json_extract(CAST(o.bytes AS TEXT), '$.requester') = ?2
                                       )
                                 )",
                            params![snapshot.work, snapshot.actor],
                            |r| r.get::<_, i64>(0),
                        )
                        .unwrap_or(0)
                        != 0;
                    if !actor_has_progress_or_pending {
                        let (
                            work_outcomes_count,
                            work_deliveries_count,
                            work_active_workcells_count,
                            unclaimed_open_human_requests_count,
                        ): (i64, i64, i64, i64) = db
                            .query_row(
                                "SELECT
                                     (SELECT COUNT(*) FROM heads h JOIN objects o ON o.digest = h.digest
                                       WHERE h.kind = 'outcome'
                                         AND json_valid(CAST(o.bytes AS TEXT))
                                         AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
                                         AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.state'), '') NOT IN ('withdrawn', 'abandoned')),
                                     (SELECT COUNT(*) FROM heads h JOIN objects o ON o.digest = h.digest
                                       WHERE h.kind = 'delivery'
                                         AND json_valid(CAST(o.bytes AS TEXT))
                                         AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1),
                                     (SELECT COUNT(*) FROM delegated_tasks
                                       WHERE work = ?1 AND status IN ('queued', 'running', 'waiting_consultation')),
                                     (SELECT COUNT(*) FROM heads h JOIN objects o ON o.digest = h.digest
                                       WHERE h.kind = 'human_request'
                                         AND json_valid(CAST(o.bytes AS TEXT))
                                         AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
                                         AND json_extract(CAST(o.bytes AS TEXT), '$.state') = 'open'
                                         AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.claimed_by'), '') = '')",
                                params![snapshot.work],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .unwrap_or((0, 0, 0, 0));
                        if is_noop_wait
                            && ((!effective_on_events.is_empty()
                                && effective_on_events.iter().all(|e| e == "user_message"))
                                || work_outcomes_count == 0
                                || work_deliveries_count == 0
                                || unclaimed_open_human_requests_count > 0)
                        {
                            return Err(failure(
                                "Do not silently wait with zero operations, reply: null, and zero progress while work remains unclaimed or undelivered. Claim ONE distinct slice now via work.outcome({\"description\":\"...\",\"state\":\"open\",\"artifacts\":[],\"remaining\":[\"...\"]}) and continue with continuation:{\"kind\":\"ready\",\"purpose\":\"...\"} (or dispatch an idle workcell via workcell.dispatch and wait on [\"delegated_task_completed\",\"delegated_consultation\",\"peer_message\",\"user_message\"]); you may include peer.message in the same turn without waiting for permission.",
                            ));
                        }
                        if is_peer_message_only_wait
                            && work_outcomes_count == 0
                            && work_deliveries_count == 0
                            && work_active_workcells_count == 0
                        {
                            let active_turns = super::context::active_turns_since_invitation(
                                db,
                                &snapshot.work,
                                &snapshot.actor,
                            )?;
                            let has_active_peer =
                                store::in_work(db, "participation", &snapshot.work)?
                                    .into_iter()
                                    .any(|rec| {
                                        rec.body["persona"].as_str()
                                            != Some(snapshot.actor.as_str())
                                            && rec.body["declined"] != true
                                            && rec.body["departure"].is_null()
                                            && rec.body["closed_by_activity"].is_null()
                                    });
                            if !(active_turns == 1 && has_active_peer) {
                                return Err(failure(
                                    "Do not wait passively after sending only peer.message while the activity has zero claimed outcomes, zero deliveries, and zero active workcells. Claim ONE distinct slice now via work.outcome({\"description\":\"...\",\"state\":\"open\",\"artifacts\":[],\"remaining\":[\"...\"]}) and continue with continuation:{\"kind\":\"ready\",\"purpose\":\"...\"} (or dispatch an idle workcell via workcell.dispatch and wait on [\"delegated_task_completed\",\"delegated_consultation\",\"peer_message\",\"user_message\"]); you can include your peer.message in the same turn without waiting for permission.",
                                ));
                            }
                        }
                    }
                }
                if let Some(t) = *wake_at_unix {
                    let snapshot_now = snapshot.data["now_unix"].as_i64().unwrap_or(adopt_now);
                    if t <= snapshot_now.saturating_add(super::peer_wait::MIN_FUTURE_WAKE_SECS) {
                        return Err(failure(format!(
                            "continuation.wake_at_unix must be omitted or null (to wait for peer/user events), or a future Unix timestamp at least 10 seconds after now_unix; do not copy now_unix into wake_at_unix. (got wake_at_unix={t}, now_unix={snapshot_now})"
                        )));
                    }
                    if t > adopt_now.saturating_add(86400 * 365 * 5) {
                        return Err(failure(format!(
                            "wait.wake_at_unix ({t}) is more than 5 years in the future (current Unix time is {adopt_now}); supply a Unix timestamp in seconds, not milliseconds"
                        )));
                    }
                }
                super::peer_wait::validate_with_ops_context(
                    db,
                    snapshot,
                    on_peer_settled,
                    on_peer_publication,
                    *wake_at_unix,
                    &effective_on_events,
                    &decision.operations,
                    adopt_now,
                    is_social,
                    decision.reply.is_some(),
                )?;
                if effective_on_events.iter().any(|kind|kind.trim().is_empty()) {return Err(failure("Use nonblank event kinds for wait.on_events"));}
                for trigger in &effective_on_events {
                    if let Some(alias) = trigger.strip_prefix('$') {
                        if !decision.operations.iter().any(|op| {
                            matches!(op.tool.as_str(), "human.request" | "human.issue_packet")
                                && op.id == alias
                        }) {
                            return Err(failure(format!(
                                "wait.on_events entry {trigger:?} must name the id of a human.request or human.issue_packet operation in this decision"
                            )));
                        }
                    } else if trigger.starts_with("human_request:") {
                        let record = store::exact(db, trigger).map_err(|e| {
                            failure(format!(
                                "wait.on_events entry {trigger:?} is not a valid human_request handle: {e}"
                            ))
                        })?;
                        if record.reference.kind != "human_request"
                            || record.body["work"] != snapshot.work
                            || !matches!(record.body["state"].as_str(), Some("open" | "in_progress"))
                        {
                            return Err(failure(format!(
                                "wait.on_events entry {trigger:?} must refer to an open or in-progress human_request in this activity"
                            )));
                        }
                        if record.body["requester"].as_str() == Some(snapshot.actor.as_str()) {
                            let current = store::required(db, "human_request", &record.reference.id)?;
                            if !matches!(current.body["state"].as_str(), Some("open" | "in_progress"))
                                && !store::has_arrival(
                                    db,
                                    &snapshot.work,
                                    &snapshot.actor,
                                    snapshot.cursor,
                                    std::slice::from_ref(trigger),
                                )?
                            {
                                return Err(failure(format!(
                                    "wait.on_events entry {trigger:?} refers to a closed human_request ({})",
                                    current.reference.handle()
                                )));
                            }
                        }
                    } else if !store::is_known_wait_event_filter(trigger) {
                        return Err(failure(format!(
                            "Unknown wait.on_events filter {trigger:?}; use a known event kind/alias such as \"user_message\", \"peer_message\", \"room_update\", \"delivery\", \"result_review\", \"agreement\", \"request_return\", \"request_status\", or an open human_request handle"
                        )));
                    }
                }
            }
        }
        if switching && tray::has_context_recovery(&snapshot.data) {
            return Err(failure("Context recovery supplies metadata rather than full candidate, assessment, or experience bodies. Select and read the required records before activating or rolling back a character model."));
        }
        if switching && !decision.operations.is_empty() {
            return Err(failure(
                "Activate or roll back a character model in a dedicated operation-free decision (operations: []); the next turn runs under the newly active model with cleanly separated causal receipts.",
            ));
        }
        if switching && (decision.reply.is_some() || decision.reply_to.is_some()) {
            return Err(failure(
                "Model activation and rollback are silent internal transitions: set reply: null and reply_to: null when activating or rolling back a character model.",
            ));
        }
        if snapshot.model.is_none() && (decision.reply.is_some() || decision.reply_to.is_some()) {
            return Err(failure(
                "Closed-curtain birth is a silent internal transition: set reply: null and reply_to: null while identity.active_model is null so birth notes never leak onto the stage.",
            ));
        }
        validate_maintenance_slot(&decision.maintenance, &decision.operations, switching)?;
        super::development::consider(db,snapshot,decision)?;
        let execution_order = match pre_ops_validation {
            Ok(order) => order,
            Err((Some(ordinal), error)) => {
                if let Some(op) = decision.operations.get(ordinal) {
                    if op.tool == "result.reviews" {
                        let accepting_earlier = decision
                            .operations
                            .iter()
                            .take(ordinal)
                            .any(|o| o.tool == "peer.respond" && o.input["accept"] == true);
                        let msg = error.to_string();
                        if let Some(enriched) = enrich_result_reviews_validation_error(
                            &msg,
                            &op.input,
                            persona.model.is_some(),
                            part.accepted || accepting_earlier,
                        ) {
                            return Err(failure(enriched));
                        }
                    }
                }
                return Err(error);
            }
            Err((None, error)) => return Err(error),
        };
        check_duplicate_user_reply(
            db,
            snapshot,
            &part,
            decision,
            &work_record.body,
            is_social,
        )?;
        let leaving_this_turn = decision
            .operations
            .iter()
            .any(|op| op.tool == "work.leave");
        let declining_this_turn = decision
            .operations
            .iter()
            .any(|op| op.tool == "peer.respond" && op.input["accept"].as_bool() == Some(false));
        if (part.departure.is_some() || leaving_this_turn)
            && !matches!(decision.continuation, Continuation::Stop { .. })
        {
            return Err(failure(
                "Formally leaving requires an explicit stop for this participation",
            ));
        }
        if (part.declined || declining_this_turn)
            && !matches!(decision.continuation, Continuation::Stop { .. })
        {
            return Err(failure(
                "declining requires an explicit stop for this participation",
            ));
        }
        if snapshot.model.is_some()
            && !part.accepted
            && !part.declined
            && matches!(decision.continuation, Continuation::Ready { .. })
            && !decision.operations.iter().any(|op| op.tool == "peer.respond")
            && super::context::active_turns_since_invitation(db, &snapshot.work, &snapshot.actor)? >= 2
        {
            return Err(failure(
                "Your invitation is still unanswered (`accepted: false`). Call `peer.respond` (`accept: true` or `false`), or `wait` on `user_message`/`peer_message` if awaiting clarification.",
            ));
        }
        let origin = if snapshot.model.is_some() && decision.reply.is_some() {
            super::activity_requests::origin(db, &snapshot.work)?
        } else {
            None
        };
        let mut recipient = origin.as_ref().map_or("user", |o| o.requester.as_str());
        if let Some(parent) = &decision.reply_to {
            if snapshot.model.is_none()
                || decision
                    .reply
                    .as_deref()
                    .is_none_or(|text| text.trim().is_empty())
            {
                return Err(failure(
                    "A direct reply needs an active character and message text; set reply_to to null whenever reply is null or empty",
                ));
            }
            if super::experience::check_reply(
                db,
                &snapshot.work,
                Some(&snapshot.actor),
                "user",
                parent,
            )
            .is_ok()
            {
                recipient = "user";
            }
            check_observed_reply(db, snapshot, recipient, parent)?;
        }
        if let Some(reply) = &decision.reply {
            if reply.trim().is_empty() {
                return Err(failure(
                    "reply must be null or nonblank text (set reply: null instead of an empty or whitespace-only string)",
                ));
            }
            let has_peer_msg_to_user = decision
                .operations
                .iter()
                .any(|op| op.tool == "peer.message" && op.input["to"].as_str() == Some("user"));
            if has_peer_msg_to_user && recipient == "user" {
                return Err(failure(
                    "Cannot send both peer.message(to: \"user\") and a non-empty top-level reply targeting \"user\" in the same turn; use one channel per turn.",
                ));
            }
            check_voice_echo_and_self_address(
                db,
                &snapshot.work,
                &persona,
                recipient,
                reply,
                "reply",
            )?;
        }
        let working_dir: Option<PathBuf> = snapshot.data["host_working_directory"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                store::head(db, "config", "runtime")
                    .ok()
                    .flatten()
                    .and_then(|c| c.body["working_directory"].as_str().map(PathBuf::from))
            });
        if declining_this_turn
            && decision
                .operations
                .iter()
                .any(|op| tools::is_external(&op.tool))
        {
            return Err(failure(
                "Cannot queue external operations in the same turn as peer.respond(accept: false); decline cleanly without external effects.",
            ));
        }
        let mut aliases=BTreeMap::new();
        let mut context_read_aliases = BTreeMap::new();
        let mut written_workspace_paths: HashSet<String> = HashSet::new();
        let mut seen_reads_this_turn: Vec<TurnReadEntry> = Vec::new();
        for &orig_ordinal in &execution_order {
            let raw = &decision.operations[orig_ordinal];
            let mut op=raw.clone();
            resolve_operation_with_diagnostics(&mut op,&aliases,&decision.operations,Some(orig_ordinal))?;
            if part.departure.is_some(){return Err(failure("work.leave ends your operations in this activity; issue it last and stop"));}
            if persona.model.is_none()&&!matches!(op.tool.as_str(),"persona.initialize"|"persona.read"|"tools.search"|"tools.describe"|"asset.read") {return Err(failure("initialize and activate your character before accepting or doing work"));}
            if persona.model.is_some()
                && !part.accepted
                && !super::protocol::is_unaccepted_allowed_tool(&op.tool)
            {
                return Err(failure("accept your invitation before ordinary work"));
            }
            if part.declined{return Err(failure("declined participation cannot perform operations"));}
            if tools::is_external(&op.tool) {
                validate_external(db,&persona,&op)?;
                if snapshot.model.is_some()
                    && !tray::has_context_recovery(&snapshot.data)
                    && op.tool == "workspace.open"
                {
                    guard_workspace_open(
                        db,
                        snapshot,
                        &op,
                        working_dir.as_deref(),
                        &written_workspace_paths,
                    )?;
                }
                let effect_id = id("effect")?;
                let ws_claim = prepare_workspace_file_claim(
                    db,
                    snapshot,
                    &op,
                    &effect_id,
                    working_dir.as_deref(),
                )?;
                let operation=store::put(db,&op)?;
                // Insert in dependency order so runner.rs (`ORDER BY rowid`) executes
                // effects producer-first while keeping `ordinal` aligned with
                // `decision.operations[orig_ordinal]` for capture/audit provenance.
                db.execute("INSERT INTO outbox VALUES(?1,?2,?3,?4,?5,?6,'pending',NULL)",params![effect_id,snapshot.invocation,orig_ordinal as i64,snapshot.work,snapshot.actor,operation])?;
                if let Some(head) = ws_claim {
                    store::upsert_workspace_file(db, &head)?;
                }
                if op.tool == "workspace.write" {
                    if let Some(path) = op.input["path"].as_str() {
                        let norm = normalize_workspace_open_path(working_dir.as_deref(), path);
                        if !norm.is_empty() {
                            written_workspace_paths.insert(norm);
                        }
                    }
                }
            }else{
                if snapshot.model.is_some()
                    && !tray::has_context_recovery(&snapshot.data)
                    && matches!(op.tool.as_str(), "asset.read" | "persona.read")
                {
                    let read_req: tools::Read = decode(&op.input)?;
                    if let Some((location, total, s, e)) = find_already_supplied_read(
                        &snapshot.data,
                        &seen_reads_this_turn,
                        &read_req.reference,
                        read_req.start,
                        read_req.end,
                    ) {
                        return Err(failure(format!(
                            "Redundant {}({:?}): exact content ({total} B, range {s}..{e}) is ALREADY supplied in full in this snapshot at {location}. Read it directly from there instead of re-calling {}; to keep it pinned across future turns, add {:?} to next_context.references.",
                            op.tool, read_req.reference, op.tool, read_req.reference
                        )));
                    }
                }
                let result=internal(db,snapshot,&mut persona,&mut part,&op,&decision.operations,preloaded_grounded_urls.as_ref())
                    .map_err(|error| {
                        if error.downcast_ref::<ConcurrentDeliveryConflict>().is_some() {
                            error
                        } else {
                            failure(format!("Operation {} ({}): {error}", op.id, op.tool))
                        }
                    })?;
                if matches!(op.tool.as_str(), "asset.read" | "persona.read") {
                    if let Ok(read_req) = decode::<tools::Read>(&op.input) {
                        if !read_req.reference.trim().is_empty() {
                            context_read_aliases
                                .entry(op.id.clone())
                                .or_insert_with(|| read_req.reference.clone());
                        }
                        seen_reads_this_turn.push((
                            op.id.clone(),
                            read_req.reference,
                            read_req.start,
                            read_req.end,
                            result.clone(),
                        ));
                    }
                }
                if returns_alias(&op.tool) {
                    let alias_ref = result["reference"].as_str().or_else(|| {
                        (op.tool == "persona.patch")
                            .then(|| result["candidate"].as_str())
                            .flatten()
                    });
                    if let Some(r) = alias_ref {
                        aliases.insert(op.id.clone(), r.to_owned());
                    }
                }
                let digest=store::put(db,&result)?;
                store::event(db,&snapshot.work,&snapshot.actor,&snapshot.actor,"tool_result",&json!({"operation":op.id,"tool":op.tool,"result":format!("object:{digest}"),"context":"complete","bootstrap":snapshot.model.is_none()}),Some(&snapshot.invocation))?;
            }
        }
        let prior_eval = part.last_evaluation.clone();
        let prior_use = part.appraisal_use.clone();
        part.appraisal_use = super::character::select_appraisal(db, snapshot, &persona, &mut part, decision)?;
        let prior_epoch_for_vault = persona.epoch;
        let prior_numerical_digest = if switching && persona.model.is_some() {
            let contract = FeatureContract::standard();
            persona
                .model
                .as_deref()
                .and_then(|digest| store::object::<ModelPackage>(db, digest).ok())
                .and_then(|pkg| pkg.numerical_digest(&contract).ok())
        } else {
            None
        };
        switch_model(
            db,
            snapshot,
            &mut persona,
            &mut part,
            &decision.next_model,
            prior_eval.as_deref(),
            prior_use.as_ref(),
        )?;
        let vault_export = build_vault_adoption_export(
            db,
            switching,
            prior_epoch_for_vault,
            &persona,
            &decision.next_model,
            prior_numerical_digest,
            &workspace_root,
        )?;
        let initial_activation = snapshot.model.is_none() && persona.model.is_some();
        let prior_context = std::mem::take(&mut part.context);
        if !initial_activation {
            let mut refs = serde_json::to_value(&decision.next_context.references)?;
            let mut context_aliases = aliases.clone();
            for (op_id, resolved_ref) in context_read_aliases {
                context_aliases.entry(op_id).or_insert(resolved_ref);
            }
            resolve_with_diagnostics(&mut refs, &context_aliases, &decision.operations, None)?;
            const NEXT_CONTEXT_REFERENCE_HINT: &str = "next_context.references pins plain \"kind:id@rev\" (or \"object:<sha256>\") strings, or byte ranges {\"reference\":\"...\",\"start\":0,\"end\":4000}; {\"reference\":\"experience:call-...\",\"considered\":\"experience:event-N@1\"} is ONLY for recalling a previously considered snippet on an earlier decision.";
            let mut requested_context: Vec<ContextResource> = decode(&refs)?;
            for (idx, selection) in requested_context.iter_mut().enumerate() {
                match selection {
                    ContextResource::Full(reference)
                    | ContextResource::Excerpt { reference, .. }
                    | ContextResource::Considered { reference, .. } => {
                        if let Some(full) =
                            canonicalize_object_prefix(reference, &snapshot.supplied_references)
                        {
                            *reference = full.to_owned();
                        }
                    }
                }
                if let ContextResource::Considered { reference, considered } = selection {
                    if snapshot.model.is_none() {
                        return Err(failure(format!(
                            "Invalid next_context.references[{idx}]: Recalling a considered experience requires an ordinary decision. {NEXT_CONTEXT_REFERENCE_HINT}"
                        )));
                    }
                    if reference == "this_decision" || reference == &format!("experience:{call}@1") {
                        *reference = super::experience::recall::current(
                            snapshot,
                            decision.maintenance.considered_experience(),
                            considered,
                        )
                        .map_err(|err| {
                            failure(format!(
                                "Invalid next_context.references[{idx}]: {err}. {NEXT_CONTEXT_REFERENCE_HINT}"
                            ))
                        })?;
                        continue;
                    }
                }
                context::read_selection(db, &snapshot.actor, selection).map_err(|err| {
                    let hint = closest_object_hint(
                        db,
                        persona.model.is_some().then_some(snapshot.actor.as_str()),
                        selection.reference(),
                        &snapshot.supplied_references,
                    );
                    failure(format!(
                        "Invalid next_context.references[{idx}]: {err}.{hint} {NEXT_CONTEXT_REFERENCE_HINT}"
                    ))
                })?;
            }
            part.context = preserve_context_order(&prior_context, &requested_context);
            pre_next_tools_result?;
            part.tools=decision.next_context.tools.clone();
        } else {
            part.context.clear();
            part.tools.clear();
        }
        if let Some(reply)=&decision.reply{
            let kind=if snapshot.model.is_some(){"reply"}else{"initialization_note"};
            let mut body=json!({"text":reply,"operational_persona":snapshot.model.is_some()});
            if let Some(parent)=&decision.reply_to {body["reply_to"]=json!(parent);}
            let source=store::event(db,&snapshot.work,&snapshot.actor,recipient,kind,&body,Some(&snapshot.invocation))?;
            if let Some(o)=origin.as_ref().filter(|o| o.requester==recipient) {
                super::activity_requests::return_to_parent(db,snapshot,o,source,"request_reply",&body)?;
            }
        }
        part.cursor=snapshot.cursor;part.turn=part.turn.checked_add(1).ok_or_else(||failure("turn overflow"))?;
        let has_open_owned_outcome = if auto_wait_after_claimed_complete {
            store::in_work(db, "outcome", &snapshot.work)?
                .into_iter()
                .any(|rec| {
                    rec.body["owner"] == snapshot.actor && super::handoff::unfinished(&rec.body)
                })
        } else {
            false
        };
        part.continuation = if auto_wait_after_claimed_complete && !has_open_owned_outcome {
            let reason = match &decision.continuation {
                Continuation::Ready { purpose } if !purpose.trim().is_empty() => purpose.clone(),
                _ => AUTO_WAIT_CLAIMED_COMPLETE_FALLBACK_REASON.to_owned(),
            };
            Continuation::Wait {
                reason,
                wake_at_unix: None,
                on_events: vec!["user_message".to_owned(), "peer_message".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            }
        } else if let Some(purpose) = auto_ready_purpose {
            Continuation::Ready { purpose }
        } else {
            let mut cont = decision.continuation.clone();
            match &mut cont {
                Continuation::Wait {
                    reason, on_events, ..
                } => {
                    if reason.trim().is_empty() {
                        *reason = decision.work.reason.clone();
                    }
                    if strip_dead_workcell_wait_events {
                        on_events.retain(|e| !is_dead_workcell_wait_event(e));
                    }
                }
                Continuation::Stop { reason } => {
                    if reason.trim().is_empty() {
                        *reason = decision.work.reason.clone();
                    }
                }
                Continuation::Ready { .. } => {}
            }
            cont
        };
        let mut judgment = decision.work.clone();
        judgment.evidence = canonical_work_evidence;
        part.last_judgment = Some(judgment);
        part.peer_request_cursors = match &mut part.continuation {
            Continuation::Wait { on_events, .. } => super::human_requests::bind_waits(db, snapshot, on_events, &aliases, &part.peer_request_cursors)?,
            _ => BTreeMap::new(),
        };
        part.peer_publication_bases = match &part.continuation {
            Continuation::Wait { on_peer_publication, .. } if !on_peer_publication.is_empty() => {
                let mut bases =
                    super::peer_wait::publication_basis_revisions(snapshot, on_peer_publication);
                let invited_peers: BTreeSet<&str> = decision
                    .operations
                    .iter()
                    .filter(|op| op.tool == "peer.invite")
                    .filter_map(|op| op.input["persona"].as_str())
                    .collect();
                for watch in on_peer_publication {
                    let peer = watch.peer.as_str();
                    if !peer.is_empty() && peer != snapshot.actor && invited_peers.contains(peer) {
                        if let Some(head) = store::head(
                            db,
                            "participation",
                            &format!("{}/{peer}", snapshot.work),
                        )? {
                            bases.insert(peer.to_owned(), head.reference.revision);
                        }
                    }
                }
                bases
            }
            _ => BTreeMap::new(),
        };
        if snapshot.model.is_some() {
            part.pending_resume = None;
        }
        if initial_activation {
            part.context.clear();
            part.tools.clear();
            match &part.continuation {
                Continuation::Ready { purpose } if !purpose.trim().is_empty() => {}
                _ => {
                    if (matches!(decision.next_model, NextModel::Activate { .. })
                        && !part.accepted
                        && !part.declined)
                        || matches!(part.continuation, Continuation::Ready { .. })
                    {
                        part.continuation = Continuation::Ready {
                            purpose: "Consider my actual invitation under my active character model".into(),
                        };
                        part.peer_request_cursors.clear();
                        part.peer_publication_bases.clear();
                    }
                }
            }
        }
        if persona.model.is_none(){for selection in &part.context{context::bootstrap_reference(db,&snapshot.actor,selection.reference())?;}}
        if switching{store::write(db,"persona",&snapshot.actor,p.reference.revision,&persona,Some(&snapshot.invocation))?;}
        store::write(db,"participation",&part_record.reference.id,part_record.reference.revision,&part,Some(&snapshot.invocation))?;
        if snapshot.model.is_some() {
            let last_event:i64=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
            store::write(db,"decision_effects",call,0,&json!({"owner":actor,"work":work,"model":snapshot.model,
                "first_event_exclusive":first_event_exclusive,"last_event":last_event,"response":format!("object:{response}")}),Some(call))?;
        }
        db.execute("UPDATE invocations SET state='accepted',updated=?2 WHERE id=?1",params![snapshot.invocation,adopt_now])?;
        Ok((retained, vault_export))
    });
    match tx_result {
        Ok((retained, vault_export)) => {
            super::workcell::flush_staged_workcell_effects(store, call);
            if let Some(export) = vault_export {
                if let Err(vault_err) = super::vault::save_adopted_persona(&export) {
                    let raw_err = vault_err.to_string();
                    let fallback_live = crate::secret_hygiene::collect_live_secrets(&[]);
                    let safe_stderr =
                        crate::secret_hygiene::redact_text(&raw_err, &fallback_live).text;
                    eprintln!(
                        "[ai-personas] warning: vault export failed for persona={} epoch={}: {safe_stderr}",
                        export.persona.id, export.persona.epoch
                    );
                    let _ = store.transaction(|db| {
                        let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
                        let safe_db = crate::secret_hygiene::redact_text(&raw_err, &live).text;
                        store::event(
                            db,
                            &work,
                            "runtime",
                            &actor,
                            "vault_export_failed",
                            &json!({
                                "persona": export.persona.id,
                                "epoch": export.persona.epoch,
                                "transition": export.transition,
                                "error": safe_db,
                            }),
                            None,
                        )?;
                        Ok(())
                    });
                }
            }
            Ok(retained)
        }
        Err(err) => {
            super::workcell::discard_staged_workcell_effects(call);
            Err(err)
        }
    }
}

pub(super) fn check_observed_reply(
    db: &Connection,
    snapshot: &Snapshot,
    to: &str,
    parent: &str,
) -> Result<()> {
    let supplied_address = tray::reply_targets(&snapshot.data)
        .iter()
        .any(|target| target["experience"] == parent && target["recipient_for_reply"] == to);
    if !supplied_address
        && !super::development::observed(snapshot, parent)
        && context::reconsideration::operator_observation(snapshot, parent).is_none()
    {
        return Err(failure(
            "For reply_to, use the experience:event-N@1 in reply_targets or a received exchange in this input. For an older exchange, read its experience handle with asset.read first. An unthreaded reply can omit reply_to.",
        ));
    }
    super::experience::check_reply(db, &snapshot.work, Some(&snapshot.actor), to, parent)
}

pub fn validate_external(db: &Connection, persona: &Persona, op: &Operation) -> Result<()> {
    match op.tool.as_str() {
        "command.install" => {
            let input: super::commands::Install = decode(&op.input)?;
            super::commands::validate_install(db, &input)?;
            if let Some(source) = &input.source {
                context::byte_resource_for(db, Some(&persona.id), source)?;
            }
        }
        "command.run" => {
            let run: super::commands::Run = decode(&op.input)?;
            super::commands::validate_run(db, &run)?;
            for reference in run.files.values().chain(&run.stdin) {
                context::byte_resource_for(db, Some(&persona.id), reference)?;
            }
        }
        "command.local" => {
            let run: super::commands::local::Run = decode(&op.input)?;
            let _ = run.validated_inputs_for(db, Some(&persona.id))?;
        }
        "web.fetch" => { decode::<super::web::Fetch>(&op.input)?.validate()?; }
        "web.search" => { decode::<super::web_search::Search>(&op.input)?.validate()?; }
        "web.browse" => { decode::<super::web_browse::Browse>(&op.input)?.validate()?; }
        "geometry.install" => {
            let input: super::geometry::Install = decode(&op.input)?;
            super::geometry::validate_install(db, &input)?;
            if let Some(source) = &input.source {
                context::byte_resource_for(db, Some(&persona.id), source)?;
            }
        }
        "geometry.render" => {
            let input: super::geometry::Render = decode(&op.input)?;
            super::geometry::validate_render(db, &input)?;
            context::byte_resource_for(db, Some(&persona.id), &input.reference)?;
            for companion in &input.companions {
                context::byte_resource_for(db, Some(&persona.id), companion)?;
            }
        }
        "geometry.profile_stl" => {
            let query: super::geometry::profile::Profile = decode(&op.input)?;
            super::workspace::byte_digest(db, &query.reference)?;
            context::byte_resource_for(db, Some(&persona.id), &query.reference)?;
            query.validate()?;
        }
        "geometry.inspect_stl" => {
            let input: super::geometry::Inspect = decode(&op.input)?;
            super::workspace::byte_digest(db, &input.reference)?;
            context::byte_resource_for(db, Some(&persona.id), &input.reference)?;
        }
        "compute.inspect" => {
            let query: tools::InspectProgram = decode(&op.input)?;
            let _ = super::workspace::program(db,&query.program)?;
        }
        "workspace.list" => {let _:tools::ListDirectory=decode(&op.input)?;}
        "workspace.write" => {
            let w: tools::WorkspaceWrite = decode(&op.input)?;
            let _ = super::workspace::normalize_relative_path(&w.path)?;
            if let Some(sha) = normalize_expected_sha256(w.expected_sha256.as_deref()) {
                if !super::is_sha256_hex(sha) {
                    return Err(failure(
                        "expected_sha256 must be a 64-character lowercase hex SHA-256 digest",
                    ));
                }
            }
        }
        "workspace.edit" => {
            let e: tools::WorkspaceEdit = decode(&op.input)?;
            let _ = super::workspace::normalize_relative_path(&e.path)?;
            if e.old_text.is_empty() {
                return Err(failure("workspace.edit requires non-empty old_text"));
            }
            if let Some(sha) = normalize_expected_sha256(e.expected_sha256.as_deref()) {
                if !super::is_sha256_hex(sha) {
                    return Err(failure(
                        "expected_sha256 must be a 64-character lowercase hex SHA-256 digest",
                    ));
                }
            }
        }
        "workspace.find" => {
            let f: tools::WorkspaceFind = decode(&op.input)?;
            if f.query.is_empty() {
                return Err(failure("workspace.find requires a non-empty query"));
            }
            if f.regex {
                regex::RegexBuilder::new(&f.query).size_limit(1 << 20).build()?;
            }
        }
        "workspace.bundle" => decode::<super::workspace::bundle::Bundle>(&op.input)?.validate()?,
        "workspace.open" => {let _:super::workspace::open::Open=decode(&op.input)?;}
        "compute.run" => {
            let compute: tools::Compute = decode(&op.input)?;
            let _ = super::workspace::program(db, &compute.program)?;
        }
        "asset.import" => {
            let x: tools::Import = decode(&op.input)?;
            check_library_path(&x.path, &x.cues)?;
            if let Some(meta) = &x.pegboard {
                validate_pegboard_meta(db, meta)?;
            }
            if x.host_path.trim().is_empty() {
                return Err(failure("Choose the workspace file to import"));
            }
            let norm_host = super::workspace::normalize_relative_path(&x.host_path)?;
            if crate::secret_hygiene::is_sensitive_workspace_filename(&norm_host) {
                return Err(failure(format!(
                    "Refusing to import sensitive workspace file {norm_host:?}"
                )));
            }
            if let Some(description) = &x.resource {
                if description.kind.trim().is_empty() {
                    return Err(failure(
                        "Give the resource a type or omit its classification",
                    ));
                }
                check_references_with_supplied(db, Some(&persona.id), &description.sources, &[])?;
            }
            if let Some(r) = &x.base {
                let base = store::exact(db, r)?;
                if base.reference.kind != "asset" || base.reference.handle() != *r {
                    return Err(failure("invalid import base"));
                }
                let head = store::required(db, "asset", &base.reference.id)?;
                if head.reference != base.reference {
                    return Err(failure("stale import base"));
                }
            }
        }
        "image.read" => {
            let x: tools::ImageRead = decode(&op.input)?;
            if x.path.trim().is_empty() {
                return Err(failure("image path is empty"));
            }
            let norm_path = super::workspace::normalize_relative_path(&x.path)?;
            if crate::secret_hygiene::is_sensitive_workspace_filename(&norm_path) {
                return Err(failure(format!(
                    "Refusing to read sensitive workspace file {norm_path:?}"
                )));
            }
        }
        "image.render_svg" => {
            let x: tools::RenderSvg = decode(&op.input)?;
            if !x.reference.starts_with("asset:") {
                return Err(failure("Choose an exact SVG asset revision"));
            }
            let record = store::exact(db, &x.reference)?;
            if record.reference.kind != "asset" || record.reference.handle() != x.reference {
                return Err(failure("Choose a canonical exact SVG asset revision"));
            }
            context::byte_resource_for(db, Some(&persona.id), &x.reference)?;
        }
        "document.render_pdf" => {
            let x: tools::RenderPdf = decode(&op.input)?;
            if x.page == 0 { return Err(failure("PDF page numbers start at 1")); }
            super::workspace::byte_digest(db, &x.reference)?;
            context::byte_resource_for(db, Some(&persona.id), &x.reference)?;
        }
        "document.print_html" => {
            let x: super::html_print::PrintHtml = decode(&op.input)?;
            context::byte_resource_for(db, Some(&persona.id), &x.reference)?;
            for resource in &x.resources {
                context::byte_resource_for(db, Some(&persona.id), &resource.reference)?;
            }
            x.validate(db)?;
        }
        "persona.assess" => {
            let x: tools::AssessModel = decode(&op.input)?;
            if x.probes.is_empty() {
                return Err(failure("Assessment requires at least one probe (hypothetical situation or replay_decision) to compare."));
            }
            if x.probes.len() > 12 {
                return Err(failure(format!(
                    "persona.assess accepts at most 12 probes per assessment (received {}); split larger suites across focused assessments.",
                    x.probes.len()
                )));
            }
            let subject = super::assessment::Subject::resolve(db, persona, &x)?;
            for p in &x.probes {
                subject.prepare(db, persona, p)?;
            }
        }
        _ => return Err(failure("unknown external tool")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_direct_settings() -> crate::provider::DirectSettings {
        crate::provider::DirectSettings {
            mode: crate::provider::AccessMode::PlatformApiKey,
            model: "gpt-5.4".to_owned(),
            effort: "medium".to_owned(),
            max_output_tokens: None,
            endpoint_url: None,
            custom_headers: BTreeMap::new(),
            acp_agent: None,
            credentials: crate::provider::CredentialReference::ApiKey {
                key_env: crate::provider::SecretReference {
                    env: "OPENAI_API_KEY".to_owned(),
                },
                account_env: crate::provider::SecretReference {
                    env: "OPENAI_ACCOUNT".to_owned(),
                },
            },
            evidence: crate::provider::CapabilityEvidence {
                mode: crate::provider::AccessMode::PlatformApiKey,
                model: "gpt-5.4".to_owned(),
                efforts: BTreeSet::new(),
                account_env: crate::provider::AccountBindingReference::Environment(
                    crate::provider::SecretReference {
                        env: "OPENAI_ACCOUNT".to_owned(),
                    },
                ),
                account_sha256: "0".repeat(64),
                transport_profile: "platform_responses_v9".to_owned(),
                catalog_evidence_sha256: None,
                structured_output_evidence_sha256: None,
            },
        }
    }

    fn test_persona(id: &str, label: &str) -> Persona {
        Persona {
            id: id.to_owned(),
            label: label.to_owned(),
            seed: "Methodical collaborator".to_owned(),
            seed_author: "operator".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("object:model-active".to_owned()),
            epoch: 1,
            lifecycle: "active".to_owned(),
            provider: test_direct_settings(),
        }
    }

    fn test_participation(persona: &str, continuation: Continuation) -> Participation {
        Participation {
            persona: persona.to_owned(),
            work: "w1".to_owned(),
            accepted: true,
            declined: false,
            departure: None,
            closed_by_activity: None,
            continuation,
            peer_request_cursors: BTreeMap::new(),
            peer_publication_bases: BTreeMap::new(),
            pending_resume: None,
            cursor: 0,
            turn: 1,
            context: Vec::new(),
            tools: Vec::new(),
            last_judgment: None,
            last_evaluation: None,
            appraisal_use: None,
        }
    }

    fn setup_adopt_store(
        dir: &Path,
        is_social: bool,
        extra: impl FnOnce(&Connection) -> Result<()>,
    ) -> Store {
        store::Store::create(dir, |tx| {
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({"working_directory": dir.to_string_lossy()}),
                None,
            )?;
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({
                    "id": "w1",
                    "phase": "open",
                    "kind": if is_social { "social" } else { "task" }
                }),
                None,
            )?;
            store::write(tx, "persona", "alice", 0, &test_persona("alice", "Alice"), None)?;
            store::write(tx, "persona", "bob", 0, &test_persona("bob", "Bob"), None)?;
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &test_participation(
                    "alice",
                    Continuation::Ready {
                        purpose: "work".to_owned(),
                    },
                ),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &test_participation(
                    "bob",
                    Continuation::Ready {
                        purpose: "peer work".to_owned(),
                    },
                ),
                None,
            )?;
            extra(tx)?;
            Ok(())
        })
        .expect("create adopt test store")
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_decision_with_references(
        store: &mut Store,
        dir: &Path,
        call: &str,
        data_extra: Value,
        operations: Value,
        references: Value,
        continuation: Value,
        reply: Option<&str>,
    ) {
        store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE invocations SET state='rejected'
                     WHERE actor='alice' AND state IN ('prepared','dispatched','responded')",
                    [],
                )?;
                let persona_rec = store::required(tx, "persona", "alice")?;
                let part_rec = store::required(tx, "participation", "w1/alice")?;
                let work_rec = store::required(tx, "work", "w1")?;
                let control_versions = store::control_versions(tx, "w1", "alice")?;

                let mut data = json!({
                    "now_unix": 1_000,
                    "control_versions": control_versions,
                    "host_working_directory": dir.to_string_lossy(),
                    "work": {
                        "reference": work_rec.reference.handle(),
                        "record": work_rec.body,
                    },
                    "tray_2_commission": {
                        "new_events": [],
                        "peers": [],
                    },
                    "tray_3_chosen_pages": {
                        "selected_resources": [],
                    },
                    "tray_4_receipt": {},
                });
                if let (Some(base_obj), Some(extra_obj)) =
                    (data.as_object_mut(), data_extra.as_object())
                {
                    for (k, v) in extra_obj {
                        base_obj.insert(k.clone(), v.clone());
                    }
                }
                let snapshot = Snapshot {
                    contract_object: "object:contract".to_owned(),
                    invocation: call.to_owned(),
                    persona_revision: persona_rec.reference.revision,
                    participation_revision: part_rec.reference.revision,
                    work: "w1".to_owned(),
                    actor: "alice".to_owned(),
                    epoch: 1,
                    model: Some("object:model-active".to_owned()),
                    cursor: 0,
                    observation_through: 0,
                    work_delivery_head: None,
                    data,
                    data_order: Vec::new(),
                    nested_data_order: BTreeMap::new(),
                    supplied_references: Vec::new(),
                    tool_names: Vec::new(),
                    image_blobs: Vec::new(),
                };
                let decision_json = json!({
                    "version": 5,
                    "invocation": call,
                    "work": {
                        "status": "ongoing",
                        "reason": "Working on activity",
                        "evidence": [],
                        "remaining": ["finish slice"],
                    },
                    "operations": operations,
                    "maintenance": {"kind": "no_change"},
                    "next_model": {"kind": "preserve"},
                    "next_context": {
                        "appraisal": {"kind": "keep"},
                        "references": references,
                        "tools": [],
                        "working_note": "test note",
                    },
                    "continuation": continuation,
                    "reply": reply,
                    "reply_to": null,
                });
                let snap_digest = store::put(tx, &snapshot)?;
                let resp_digest = store::put(tx, &decision_json)?;
                let receipt_digest = store::put(tx, &json!({}))?;
                tx.execute(
                    "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                     VALUES(?1,'w1','alice','responded',?2,?3,?4,1000,1000)",
                    params![call, snap_digest, resp_digest, receipt_digest],
                )?;
                store::write(
                    tx,
                    "provider_completion",
                    call,
                    0,
                    &json!({
                        "actor": "alice",
                        "work": "w1",
                        "invocation": call,
                        "response": format!("object:{resp_digest}"),
                        "snapshot": format!("object:{snap_digest}"),
                        "receipt": format!("object:{receipt_digest}"),
                        "disposition": "responded",
                    }),
                    Some(call),
                )?;
                Ok(())
            })
            .expect("stage decision");
    }

    fn stage_decision(
        store: &mut Store,
        dir: &Path,
        call: &str,
        data_extra: Value,
        operations: Value,
        continuation: Value,
        reply: Option<&str>,
    ) {
        stage_decision_with_references(
            store,
            dir,
            call,
            data_extra,
            operations,
            json!([]),
            continuation,
            reply,
        );
    }

    #[test]
    fn asset_save_returns_studio_library_storage_and_read_via_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));
        stage_decision(
            &mut store,
            dir.path(),
            "call-save-1",
            json!({}),
            json!([{
                "id": "a1",
                "tool": "asset.save",
                "input": {
                    "path": "notes/findings.md",
                    "base": null,
                    "text": "Verified observation",
                    "cues": ["findings"]
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        adopt(&mut store, "call-save-1").expect("asset.save should adopt");

        let result_digest: String = store
            .db
            .query_row(
                "SELECT digest FROM events WHERE work='w1' AND kind='tool_result' AND invocation='call-save-1'",
                [],
                |r| r.get(0),
            )
            .expect("tool_result event");
        let event_body: Value = store::object(&store.db, &result_digest).expect("event body");
        let result_ref = event_body["result"]
            .as_str()
            .and_then(|s| s.strip_prefix("object:"))
            .expect("result object ref");
        let tool_res: Value = store::object(&store.db, result_ref).expect("tool_result payload");
        let handle = tool_res["reference"].as_str().expect("asset handle");
        assert!(handle.starts_with("asset:"));
        assert_eq!(tool_res["host_file_written"], json!(false));
        assert_eq!(tool_res["storage"], json!("studio_asset_library"));
        assert_eq!(tool_res["read_via"], json!(format!("asset.read(\"{handle}\")")));
        assert_eq!(tool_res["bytes"], json!("Verified observation".len()));
        assert!(tool_res["blob"].is_string());
    }

    #[test]
    fn workspace_open_rejects_active_virtual_studio_asset_and_allows_same_turn_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            let blob = store::put_bytes(tx, "text/plain; charset=utf-8", b"virtual index")?;
            store::write(
                tx,
                "asset",
                "asset-449a2f3c7bbf",
                0,
                &json!({
                    "work": "w1",
                    "path": "cache/github_field_lean_index.md",
                    "owner": "repro_auditor",
                    "last_content_author": "repro_auditor",
                    "blob": blob,
                    "cues": ["index"],
                    "qualifications": [],
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            Ok(())
        });

        stage_decision(
            &mut store,
            dir.path(),
            "call-open-asset-1",
            json!({}),
            json!([{
                "id": "o1",
                "tool": "workspace.open",
                "input": {"paths": ["./cache/github_field_lean_index.md"]}
            }]),
            json!({"kind": "ready", "purpose": "inspect"}),
            None,
        );
        let err = adopt(&mut store, "call-open-asset-1")
            .expect_err("workspace.open on virtual Studio asset must be rejected")
            .to_string();
        assert!(err.contains("asset:asset-449a2f3c7bbf@1"), "got: {err}");
        assert!(err.contains("repro_auditor"), "got: {err}");
        assert!(err.contains("asset.read"), "got: {err}");

        // Same-turn workspace.write("x") + workspace.open(["x"]) must never be blocked.
        stage_decision(
            &mut store,
            dir.path(),
            "call-write-then-open",
            json!({}),
            json!([
                {
                    "id": "w1",
                    "tool": "workspace.write",
                    "input": {
                        "path": "notes/fresh.md",
                        "text": "hello disk",
                        "overwrite": false,
                        "expected_sha256": null
                    }
                },
                {
                    "id": "o1",
                    "tool": "workspace.open",
                    "input": {"paths": ["notes/fresh.md"]}
                }
            ]),
            json!({"kind": "ready", "purpose": "read newly written file"}),
            None,
        );
        adopt(&mut store, "call-write-then-open")
            .expect("same-turn workspace.write + workspace.open must be allowed");
    }

    #[test]
    fn workspace_open_rejects_repeated_not_found_from_new_events_with_disk_hints() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("reports")).expect("mkdir reports");
        std::fs::write(dir.path().join("reports/existing.md"), "real disk file")
            .expect("write existing file");

        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));
        let failed_events = json!({
            "tray_2_commission": {
                "new_events": [{
                    "kind": "tool_result",
                    "body": {"tool": "workspace.open", "operation": "o0"},
                    "supplied_result": {
                        "error": "Cannot open \"reports/missing.md\": No such file or directory (os error 2); previous selection retained",
                        "success": false,
                        "missing_paths": ["reports/missing.md"]
                    }
                }],
                "peers": []
            }
        });
        stage_decision(
            &mut store,
            dir.path(),
            "call-repeat-not-found",
            failed_events,
            json!([{
                "id": "o1",
                "tool": "workspace.open",
                "input": {"paths": [{"path": "./reports/missing.md", "start": 0, "end": 50}]}
            }]),
            json!({"kind": "ready", "purpose": "retry missing path"}),
            None,
        );
        let err = adopt(&mut store, "call-repeat-not-found")
            .expect_err("repeated missing workspace.open must be rejected")
            .to_string();
        assert!(err.contains("Repeated workspace.open"), "got: {err}");
        assert!(err.contains("workspace.list"), "got: {err}");
        assert!(
            err.contains("reports/existing.md") || err.contains("existing.md"),
            "expected disk hint in error, got: {err}"
        );

        // Close-all `paths: []` is always allowed even after a prior NotFound failure.
        stage_decision(
            &mut store,
            dir.path(),
            "call-close-all",
            json!({}),
            json!([{
                "id": "o2",
                "tool": "workspace.open",
                "input": {"paths": []}
            }]),
            json!({"kind": "ready", "purpose": "close open files"}),
            None,
        );
        adopt(&mut store, "call-close-all").expect("workspace.open(paths: []) must succeed");
    }

    #[test]
    fn redundant_asset_read_rejected_when_supplied_but_allows_expanded_range_and_omitted_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut blob_digest = String::new();
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            let blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"0123456789abcdefghij",
            )?;
            blob_digest = blob.clone();
            store::write(
                tx,
                "asset",
                "asset-aabbccddeeff",
                0,
                &json!({
                    "work": "w1",
                    "path": "cache/notes.md",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "blob": blob,
                    "cues": ["notes"],
                    "qualifications": [],
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            Ok(())
        });

        let asset_ref = "asset:asset-aabbccddeeff@1";
        let full_asset_view =
            context::read_for(&store.db, Some("alice"), asset_ref, None, None).expect("full read");
        let partial_asset_view =
            context::read_for(&store.db, Some("alice"), asset_ref, Some(0), Some(5))
                .expect("partial read");
        let raw_object_ref = format!("object:{blob_digest}");
        let raw_object_view =
            context::read_for(&store.db, Some("alice"), &raw_object_ref, None, None)
                .expect("raw object read");

        // 1. Full body already in selected_resources -> rejected.
        stage_decision(
            &mut store,
            dir.path(),
            "call-dup-selected",
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [full_asset_view.clone()]
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref}
            }]),
            json!({"kind": "ready", "purpose": "re-read"}),
            None,
        );
        let err = adopt(&mut store, "call-dup-selected")
            .expect_err("redundant asset.read from selected_resources must be rejected")
            .to_string();
        assert!(err.contains("Redundant asset.read"), "got: {err}");
        assert!(
            err.contains("tray_3_chosen_pages.selected_resources[0]"),
            "got: {err}"
        );

        // 2. Full body already in new_events -> rejected.
        stage_decision(
            &mut store,
            dir.path(),
            "call-dup-events",
            json!({
                "tray_2_commission": {
                    "new_events": [{
                        "kind": "tool_result",
                        "body": {"tool": "asset.read", "operation": "r0"},
                        "supplied_result": full_asset_view
                    }],
                    "peers": []
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref, "start": 2, "end": 10}
            }]),
            json!({"kind": "ready", "purpose": "re-read subrange"}),
            None,
        );
        let err = adopt(&mut store, "call-dup-events")
            .expect_err("redundant asset.read subrange from new_events must be rejected")
            .to_string();
        assert!(err.contains("Redundant asset.read"), "got: {err}");
        assert!(
            err.contains("tray_2_commission.new_events[0].supplied_result"),
            "got: {err}"
        );

        // 3. Partial slice supplied (0..5 of 20 B) -> expanding to full range is ALLOWED.
        stage_decision(
            &mut store,
            dir.path(),
            "call-expand-range",
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [partial_asset_view]
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref, "start": 0, "end": 20}
            }]),
            json!({"kind": "ready", "purpose": "expand partial slice"}),
            None,
        );
        adopt(&mut store, "call-expand-range").expect("expanding partial slice must be allowed");

        // 4. body_not_supplied: true stub -> reading full body is ALLOWED.
        stage_decision(
            &mut store,
            dir.path(),
            "call-omitted-body",
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [{
                        "reference": asset_ref,
                        "bytes": 20,
                        "body_not_supplied": true
                    }]
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref}
            }]),
            json!({"kind": "ready", "purpose": "read omitted body"}),
            None,
        );
        adopt(&mut store, "call-omitted-body")
            .expect("asset.read on body_not_supplied stub must be allowed");

        // 5. Raw object:<sha256> supplied must NEVER block reading asset:<id>@<rev>.
        stage_decision(
            &mut store,
            dir.path(),
            "call-asset-vs-object",
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [raw_object_view]
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref}
            }]),
            json!({"kind": "ready", "purpose": "read asset metadata and warnings"}),
            None,
        );
        adopt(&mut store, "call-asset-vs-object")
            .expect("object:<sha256> must not collapse onto asset:<id>@<rev>");
    }

    #[test]
    fn zero_progress_noop_wait_rejected_even_with_peer_message_and_allowed_after_outcome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));

        stage_decision(
            &mut store,
            dir.path(),
            "call-noop-wait",
            json!({}),
            json!([]),
            json!({
                "kind": "wait",
                "reason": "waiting on user or peer",
                "wake_at_unix": null,
                "on_events": ["user_message", "peer_message"]
            }),
            None,
        );
        let err = adopt(&mut store, "call-noop-wait")
            .expect_err("zero-progress noop wait must be rejected")
            .to_string();
        assert!(err.contains("work.outcome"), "got: {err}");
        assert!(err.contains("continuation:{\"kind\":\"ready\""), "got: {err}");

        // Once Alice owns a non-abandoned outcome (and Bob is ready), waiting on peer/user events is allowed.
        store
            .transaction(|tx| {
                store::write(
                    tx,
                    "outcome",
                    "outcome-111111111111",
                    0,
                    &json!({
                        "work": "w1",
                        "owner": "alice",
                        "description": "Audit slice",
                        "state": "open",
                        "artifacts": [],
                        "evidence": [],
                        "remaining": ["complete check"]
                    }),
                    None,
                )?;
                Ok(())
            })
            .expect("insert alice outcome");
        stage_decision(
            &mut store,
            dir.path(),
            "call-wait-with-outcome",
            json!({}),
            json!([]),
            json!({
                "kind": "wait",
                "reason": "staying reachable for peer",
                "wake_at_unix": null,
                "on_events": ["user_message", "peer_message"]
            }),
            None,
        );
        adopt(&mut store, "call-wait-with-outcome")
            .expect("wait after owning an active outcome should succeed");
    }

    #[test]
    fn zero_progress_peer_message_only_wait_rejected_when_work_has_zero_outcomes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));

        stage_decision(
            &mut store,
            dir.path(),
            "call-peer-msg-wait",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "bob",
                    "text": "Should I start on slice A?",
                    "references": []
                }
            }]),
            json!({
                "kind": "wait",
                "reason": "waiting for bob's reply",
                "wake_at_unix": null,
                "on_events": ["user_message", "peer_message"]
            }),
            None,
        );
        let err = adopt(&mut store, "call-peer-msg-wait")
            .expect_err("passive peer.message-only wait with zero work outcomes must be rejected")
            .to_string();
        assert!(err.contains("work.outcome"), "got: {err}");
        assert!(err.contains("peer.message"), "got: {err}");

        // Once the activity has an outcome (e.g. claimed by bob), sending peer.message + wait is not blocked by Guard B.
        store
            .transaction(|tx| {
                store::write(
                    tx,
                    "outcome",
                    "outcome-222222222222",
                    0,
                    &json!({
                        "work": "w1",
                        "owner": "bob",
                        "description": "Primary build slice",
                        "state": "open",
                        "artifacts": [],
                        "evidence": [],
                        "remaining": ["build"]
                    }),
                    None,
                )?;
                Ok(())
            })
            .expect("insert bob outcome");
        stage_decision(
            &mut store,
            dir.path(),
            "call-peer-msg-wait-after-outcome",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "bob",
                    "text": "Coordinating on your build slice.",
                    "references": []
                }
            }]),
            json!({
                "kind": "wait",
                "reason": "awaiting bob coordination",
                "wake_at_unix": null,
                "on_events": ["user_message", "peer_message"]
            }),
            None,
        );
        adopt(&mut store, "call-peer-msg-wait-after-outcome")
            .expect("peer.message + wait when work already has an active outcome should succeed");
    }

    #[test]
    fn peer_message_recipient_diagnostics_distinguish_human_requester_and_allow_participating_persona()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            store::write(
                tx,
                "work",
                "w1",
                1,
                &json!({
                    "id": "w1",
                    "phase": "open",
                    "kind": "task",
                    "requester": "dev"
                }),
                None,
            )?;
            // Carol exists in the workspace but is not participating in w1.
            store::write(tx, "persona", "carol", 0, &test_persona("carol", "Carol"), None)?;
            Ok(())
        });

        // 1. Targeting human requester "dev" (not participating) -> human requester + active peers hint.
        stage_decision(
            &mut store,
            dir.path(),
            "call-pm-human-requester",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "dev",
                    "text": "Status update for requester",
                    "references": []
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        let err = adopt(&mut store, "call-pm-human-requester")
            .expect_err("peer.message targeting human requester must fail")
            .to_string();
        assert!(err.contains("\"dev\" is the human requester"), "got: {err}");
        assert!(err.contains("use top-level \"reply\""), "got: {err}");
        assert!(err.contains("Active peers: [\"bob\"]"), "got: {err}");

        // 2. Targeting non-participating workspace persona "carol" -> non-participant + active peers hint.
        stage_decision(
            &mut store,
            dir.path(),
            "call-pm-non-participant",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "carol",
                    "text": "Checking in with carol",
                    "references": []
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        let err = adopt(&mut store, "call-pm-non-participant")
            .expect_err("peer.message targeting non-participating persona must fail")
            .to_string();
        assert!(
            err.contains("\"carol\" is not an active participant in this activity"),
            "got: {err}"
        );
        assert!(err.contains("Active peers: [\"bob\"]"), "got: {err}");

        // 3. Targeting an unknown handle lists active peers for 1-turn recovery.
        stage_decision(
            &mut store,
            dir.path(),
            "call-pm-unknown",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "ghost",
                    "text": "Checking in with ghost",
                    "references": []
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        let err = adopt(&mut store, "call-pm-unknown")
            .expect_err("peer.message targeting unknown id must fail")
            .to_string();
        assert!(err.contains("Active peers: [\"bob\"]"), "got: {err}");

        // 4. Targeting a reply_targets user author (even distinct from work.requester) triggers human requester hint.
        stage_decision(
            &mut store,
            dir.path(),
            "call-pm-reply-target-user",
            json!({
                "tray_2_commission": {
                    "new_events": [],
                    "peers": [],
                    "reply_targets": [{
                        "experience": "experience:event-1@1",
                        "author": "operator_sam",
                        "recipient_for_reply": "user",
                        "kind": "user_message"
                    }]
                }
            }),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "operator_sam",
                    "text": "Update for sam",
                    "references": []
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        let err = adopt(&mut store, "call-pm-reply-target-user")
            .expect_err("peer.message targeting reply_targets user author must fail")
            .to_string();
        assert!(
            err.contains("\"operator_sam\" is the human requester"),
            "got: {err}"
        );
        assert!(err.contains("use top-level \"reply\""), "got: {err}");
        assert!(err.contains("Active peers: [\"bob\"]"), "got: {err}");

        // 5. CRITICAL: If a real participating persona happens to share the name "dev", participation wins!
        store
            .transaction(|tx| {
                store::write(tx, "persona", "dev", 0, &test_persona("dev", "Dev Persona"), None)?;
                store::write(
                    tx,
                    "participation",
                    "w1/dev",
                    0,
                    &test_participation(
                        "dev",
                        Continuation::Ready {
                            purpose: "peer work".to_owned(),
                        },
                    ),
                    None,
                )?;
                Ok(())
            })
            .expect("add participating persona named dev");

        stage_decision(
            &mut store,
            dir.path(),
            "call-pm-dev-persona-allowed",
            json!({}),
            json!([{
                "id": "m1",
                "tool": "peer.message",
                "input": {
                    "to": "dev",
                    "text": "Coordinating with peer dev",
                    "references": []
                }
            }]),
            json!({"kind": "ready", "purpose": "continue"}),
            None,
        );
        adopt(&mut store, "call-pm-dev-persona-allowed")
            .expect("peer.message must succeed when a participating persona shares the operator name");
    }

    #[test]
    fn next_context_references_accepts_wrapped_object_and_wraps_bad_considered_with_index_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut blob_digest = String::new();
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            let blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"retained context payload",
            )?;
            blob_digest = blob.clone();
            store::write(
                tx,
                "asset",
                "asset-112233445566",
                0,
                &json!({
                    "work": "w1",
                    "path": "notes/context.md",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "blob": blob,
                    "cues": ["context"],
                    "qualifications": [],
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            Ok(())
        });

        let obj_ref = format!("object:{blob_digest}");

        // 1. Lossless {"reference": "object:..."} adopts cleanly and persists canonically as Full.
        stage_decision_with_references(
            &mut store,
            dir.path(),
            "call-ctx-wrapped-ok",
            json!({}),
            json!([]),
            json!([{"reference": obj_ref.clone()}]),
            json!({"kind": "ready", "purpose": "keep context"}),
            None,
        );
        adopt(&mut store, "call-ctx-wrapped-ok")
            .expect("wrapped {reference} entry in next_context.references must adopt");
        let part_rec = store::required(&store.db, "participation", "w1/alice").expect("part");
        let part: Participation = decode(&part_rec.body).expect("decode part");
        assert_eq!(part.context.len(), 1);
        assert!(matches!(&part.context[0], ContextResource::Full(r) if r == &obj_ref));

        // 2. Misusing "considered" on a non-decision reference at index 1 wraps with index + hint + original error.
        stage_decision_with_references(
            &mut store,
            dir.path(),
            "call-ctx-bad-considered",
            json!({}),
            json!([]),
            json!([
                obj_ref.clone(),
                {"reference": obj_ref, "considered": "I reviewed this note"}
            ]),
            json!({"kind": "ready", "purpose": "keep context"}),
            None,
        );
        let err = adopt(&mut store, "call-ctx-bad-considered")
            .expect_err("invalid considered reference must fail")
            .to_string();
        assert!(err.contains("next_context.references[1]"), "got: {err}");
        assert!(
            err.contains("Use an exact experience reference"),
            "original recall error substring must be preserved, got: {err}"
        );
        assert!(err.contains("kind:id@rev"), "got: {err}");
        assert!(err.contains("\"considered\""), "got: {err}");
        assert!(err.contains("experience:call-"), "got: {err}");
    }

    fn stage_decision_with_supplied(
        store: &mut Store,
        dir: &Path,
        call: &str,
        supplied_references: Vec<String>,
        work_evidence: Value,
        operations: Value,
        references: Value,
    ) {
        store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE invocations SET state='rejected'
                     WHERE actor='alice' AND state IN ('prepared','dispatched','responded')",
                    [],
                )?;
                let persona_rec = store::required(tx, "persona", "alice")?;
                let part_rec = store::required(tx, "participation", "w1/alice")?;
                let work_rec = store::required(tx, "work", "w1")?;
                let control_versions = store::control_versions(tx, "w1", "alice")?;
                let data = json!({
                    "now_unix": 1_000,
                    "control_versions": control_versions,
                    "host_working_directory": dir.to_string_lossy(),
                    "work": {
                        "reference": work_rec.reference.handle(),
                        "record": work_rec.body,
                    },
                    "tray_2_commission": {
                        "new_events": [],
                        "peers": [],
                    },
                    "tray_3_chosen_pages": {
                        "selected_resources": [],
                    },
                    "tray_4_receipt": {},
                });
                let snapshot = Snapshot {
                    contract_object: "object:contract".to_owned(),
                    invocation: call.to_owned(),
                    persona_revision: persona_rec.reference.revision,
                    participation_revision: part_rec.reference.revision,
                    work: "w1".to_owned(),
                    actor: "alice".to_owned(),
                    epoch: 1,
                    model: Some("object:model-active".to_owned()),
                    cursor: 0,
                    observation_through: 0,
                    work_delivery_head: None,
                    data,
                    data_order: Vec::new(),
                    nested_data_order: BTreeMap::new(),
                    supplied_references,
                    tool_names: Vec::new(),
                    image_blobs: Vec::new(),
                };
                let decision_json = json!({
                    "version": 5,
                    "invocation": call,
                    "work": {
                        "status": "ongoing",
                        "reason": "Working on activity",
                        "evidence": work_evidence,
                        "remaining": ["finish slice"],
                    },
                    "operations": operations,
                    "maintenance": {"kind": "no_change"},
                    "next_model": {"kind": "preserve"},
                    "next_context": {
                        "appraisal": {"kind": "keep"},
                        "references": references,
                        "tools": [],
                        "working_note": "test note",
                    },
                    "continuation": {"kind": "ready", "purpose": "continue"},
                    "reply": null,
                    "reply_to": null,
                });
                let snap_digest = store::put(tx, &snapshot)?;
                let resp_digest = store::put(tx, &decision_json)?;
                let receipt_digest = store::put(tx, &json!({}))?;
                tx.execute(
                    "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                     VALUES(?1,'w1','alice','responded',?2,?3,?4,1000,1000)",
                    params![call, snap_digest, resp_digest, receipt_digest],
                )?;
                store::write(
                    tx,
                    "provider_completion",
                    call,
                    0,
                    &json!({
                        "actor": "alice",
                        "work": "w1",
                        "invocation": call,
                        "response": format!("object:{resp_digest}"),
                        "snapshot": format!("object:{snap_digest}"),
                        "receipt": format!("object:{receipt_digest}"),
                        "disposition": "responded",
                    }),
                    Some(call),
                )?;
                Ok(())
            })
            .expect("stage decision with supplied references");
    }

    #[test]
    fn closest_object_hint_guides_truncated_and_dropped_digests_without_leaking_private_objects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut supplied_digest = String::new();
        let mut retained_digest = String::new();
        let mut bob_private_dev_digest = String::new();
        let mut bob_private_model_digest = String::new();
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            supplied_digest =
                store::put_bytes(tx, "text/plain; charset=utf-8", b"supplied payload alpha")?;
            retained_digest =
                store::put_bytes(tx, "text/plain; charset=utf-8", b"retained payload beta")?;
            // Bob's private development record and raw ModelPackage blob (strictly off-limits to Alice).
            let bob_dev = store::write(
                tx,
                "development",
                "dev-bob-private",
                0,
                &json!({
                    "owner": "bob",
                    "work": "w1",
                    "question": "Bob's private reflection",
                }),
                None,
            )?;
            bob_private_dev_digest = bob_dev.digest;
            bob_private_model_digest = store::put(
                tx,
                &json!({
                    "persona": "bob",
                    "contract": "standard-v1",
                    "parameters": [],
                    "hidden_units": 0,
                }),
            )?;
            Ok(())
        });

        let supplied_ref = format!("object:{supplied_digest}");
        let retained_ref = format!("object:{retained_digest}");
        // 63-char dropped-middle-character digest of supplied object (not a pure prefix, so canonicalize_object_prefix won't rewrite it).
        let supplied_dropped = format!(
            "object:{}{}",
            &supplied_digest[..30],
            &supplied_digest[31..]
        );
        assert_eq!(supplied_dropped.len(), "object:".len() + 63);
        // 62-char truncated prefix of a retained object NOT in supplied_references.
        let retained_trunc62 = format!("object:{}", &retained_digest[..62]);
        assert_eq!(retained_trunc62.len(), "object:".len() + 62);
        // 63-char dropped-char digest of a retained object NOT in supplied_references.
        let retained_dropped63 = format!(
            "object:{}{}",
            &retained_digest[..28],
            &retained_digest[29..]
        );
        // 62-char truncated prefixes of Bob's private vault objects.
        let bob_dev_trunc62 = format!("object:{}", &bob_private_dev_digest[..62]);
        let bob_model_trunc62 = format!("object:{}", &bob_private_model_digest[..62]);

        // 1. work.evidence: supplied dropped-char & retained truncated/dropped-char emit closest handle.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-hint-wev-supplied",
            vec![supplied_ref.clone()],
            json!([supplied_dropped.clone()]),
            json!([]),
            json!([]),
        );
        let err = adopt(&mut store, "call-hint-wev-supplied")
            .expect_err("dropped-char supplied digest in work.evidence must fail")
            .to_string();
        assert!(
            err.contains(&format!("Closest supplied object handle: {supplied_ref:?}.")),
            "got: {err}"
        );

        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-hint-wev-retained",
            vec![],
            json!([retained_trunc62.clone()]),
            json!([]),
            json!([]),
        );
        let err = adopt(&mut store, "call-hint-wev-retained")
            .expect_err("truncated retained digest in work.evidence must fail")
            .to_string();
        assert!(
            err.contains(&format!("Closest retained object handle: {retained_ref:?}.")),
            "got: {err}"
        );

        // 2. work.outcome: retained dropped-char digest emits closest retained handle.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-hint-outcome-retained",
            vec![],
            json!([]),
            json!([{
                "id": "o1",
                "tool": "work.outcome",
                "input": {
                    "description": "Progress slice",
                    "state": "partial",
                    "evidence": [retained_dropped63.clone()],
                    "remaining": ["finish"]
                }
            }]),
            json!([]),
        );
        let err = adopt(&mut store, "call-hint-outcome-retained")
            .expect_err("dropped-char retained digest in work.outcome must fail")
            .to_string();
        assert!(
            err.contains(&format!("Closest retained object handle: {retained_ref:?}.")),
            "got: {err}"
        );

        // 3. asset.read: retained 62-char prefix emits closest retained handle.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-hint-read-retained",
            vec![],
            json!([]),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": retained_trunc62.clone()}
            }]),
            json!([]),
        );
        let err = adopt(&mut store, "call-hint-read-retained")
            .expect_err("truncated retained digest in asset.read must fail")
            .to_string();
        assert!(
            err.contains(&format!("Closest retained object handle: {retained_ref:?}.")),
            "got: {err}"
        );

        // 4. next_context.references: retained 62-char prefix emits closest retained handle.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-hint-ctx-retained",
            vec![],
            json!([]),
            json!([]),
            json!([retained_trunc62.clone()]),
        );
        let err = adopt(&mut store, "call-hint-ctx-retained")
            .expect_err("truncated retained digest in next_context.references must fail")
            .to_string();
        assert!(err.contains("next_context.references[0]"), "got: {err}");
        assert!(
            err.contains(&format!("Closest retained object handle: {retained_ref:?}.")),
            "got: {err}"
        );

        // 5. Cross-actor private vault objects (development record & ModelPackage) MUST NEVER be hinted to Alice.
        for (call, bad_ref, secret_digest) in [
            ("call-hint-deny-bob-dev", &bob_dev_trunc62, &bob_private_dev_digest),
            ("call-hint-deny-bob-model", &bob_model_trunc62, &bob_private_model_digest),
        ] {
            stage_decision_with_supplied(
                &mut store,
                dir.path(),
                call,
                vec![],
                json!([bad_ref]),
                json!([]),
                json!([]),
            );
            let err = adopt(&mut store, call)
                .expect_err("truncated private digest must fail")
                .to_string();
            assert!(
                !err.contains(secret_digest) && !err.contains("Closest retained object handle"),
                "must NOT leak Bob's private object to Alice for {call}, got: {err}"
            );

            // Direct helper check: denied to Alice, allowed to Bob (the owner).
            assert_eq!(
                closest_object_hint(&store.db, Some("alice"), bad_ref, &[]),
                "",
                "Alice must not receive hint for Bob's private object"
            );
            let bob_hint = closest_object_hint(&store.db, Some("bob"), bad_ref, &[]);
            assert!(
                bob_hint.contains(secret_digest),
                "Bob should receive hint for his own private object, got: {bob_hint:?}"
            );
        }
    }

    #[test]
    fn valid_64_hex_digest_errors_never_emit_self_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut digest = String::new();
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            digest = store::put_bytes(tx, "text/plain; charset=utf-8", b"short utf-8 payload")?;
            Ok(())
        });
        let obj_ref = format!("object:{digest}");

        // Direct checks: valid existing 64-hex digest produces empty hint for both supplied and DB lookups.
        assert_eq!(
            closest_supplied_object_hint(&obj_ref, std::slice::from_ref(&obj_ref)),
            ""
        );
        assert_eq!(
            closest_object_hint(&store.db, Some("alice"), &obj_ref, std::slice::from_ref(&obj_ref)),
            ""
        );
        assert_eq!(closest_object_hint(&store.db, Some("alice"), &obj_ref, &[]), "");

        // 1. asset.read inverted byte-range error on a valid supplied 64-hex object must NEVER emit a self-hint.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-no-self-hint-read",
            vec![obj_ref.clone()],
            json!([]),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": obj_ref.clone(), "start": 1000, "end": 500}
            }]),
            json!([]),
        );
        let read_err = adopt(&mut store, "call-no-self-hint-read")
            .expect_err("inverted range on valid object must fail")
            .to_string();
        assert!(
            !read_err.contains("Closest supplied object handle")
                && !read_err.contains("Closest retained object handle"),
            "valid 64-hex digest range error must not emit a self-hint, got: {read_err}"
        );

        // 2. next_context.references inverted byte-range error on a valid supplied 64-hex object must NEVER emit a self-hint.
        stage_decision_with_supplied(
            &mut store,
            dir.path(),
            "call-no-self-hint-ctx",
            vec![obj_ref.clone()],
            json!([]),
            json!([]),
            json!([{"reference": obj_ref, "start": 1000, "end": 500}]),
        );
        let ctx_err = adopt(&mut store, "call-no-self-hint-ctx")
            .expect_err("inverted range in next_context.references must fail")
            .to_string();
        assert!(ctx_err.contains("next_context.references[0]"), "got: {ctx_err}");
        assert!(
            !ctx_err.contains("Closest supplied object handle")
                && !ctx_err.contains("Closest retained object handle"),
            "valid 64-hex digest range error in next_context.references must not emit a self-hint, got: {ctx_err}"
        );
    }

    #[test]
    fn read_body_satisfies_request_allows_utf8_retry_after_no_text_and_clamps_past_eof() {
        let no_text_view = json!({
            "reference": "object:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "range": [0, 100],
            "bytes": 100,
            "binary": true
        });
        assert!(
            read_body_satisfies_request(&no_text_view, Some(0), Some(98)).is_none(),
            "ByteView::NoText must NOT reject UTF-8 boundary subrange retries"
        );
        assert!(
            read_body_satisfies_request(&no_text_view, None, None).is_none(),
            "ByteView::NoText must NOT satisfy full-range requests"
        );

        let text_view = json!({
            "reference": "object:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "range": [0, 10],
            "bytes": 10,
            "text": "0123456789"
        });
        assert!(
            read_body_satisfies_request(&text_view, Some(20), Some(15)).is_none(),
            "inverted past-EOF range must fall through to read_resource inverted-range error"
        );
        assert_eq!(
            read_body_satisfies_request(&text_view, Some(15), Some(20)),
            Some((10, 0, 10)),
            "valid past-EOF range on already-supplied full text should clamp to EOF"
        );

        // End-to-end adopt: a mid-codepoint slice returning binary:true (ByteView::NoText)
        // in selected_resources must NOT block retrying a UTF-8 aligned subrange.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            // "abcd" (4 bytes) + "é" (2 bytes, 0xC3 0xA9) + "z" (1 byte) = 7 bytes.
            let blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                "abcdéz".as_bytes(),
            )?;
            store::write(
                tx,
                "asset",
                "asset-utf812345678",
                0,
                &json!({
                    "work": "w1",
                    "path": "notes/utf8.txt",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "blob": blob,
                    "cues": ["utf8"],
                    "qualifications": [],
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            Ok(())
        });
        let asset_ref = "asset:asset-utf812345678@1";
        // Range 0..5 splits the 2-byte UTF-8 sequence for 'é', returning binary: true.
        let split_view =
            context::read_for(&store.db, Some("alice"), asset_ref, Some(0), Some(5))
                .expect("split read");
        assert_eq!(split_view["binary"], json!(true));

        stage_decision(
            &mut store,
            dir.path(),
            "call-utf8-subrange-retry",
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [split_view]
                }
            }),
            json!([{
                "id": "r1",
                "tool": "asset.read",
                "input": {"reference": asset_ref, "start": 0, "end": 4}
            }]),
            json!({"kind": "ready", "purpose": "retry aligned utf-8 subrange"}),
            None,
        );
        adopt(&mut store, "call-utf8-subrange-retry")
            .expect("UTF-8 aligned subrange retry after binary:true must be allowed");
    }

    #[test]
    fn passive_wait_with_empty_on_events_allowed_once_work_has_outcome_and_delivery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            // Bob owns both an active outcome and a delivery; Alice owns nothing yet.
            store::write(
                tx,
                "outcome",
                "outcome-bob-111111",
                0,
                &json!({
                    "work": "w1",
                    "owner": "bob",
                    "description": "Primary deliverable slice",
                    "state": "claimed_complete",
                    "artifacts": [],
                    "evidence": [],
                    "remaining": []
                }),
                None,
            )?;
            store::write(
                tx,
                "delivery",
                "delivery-bob-111111",
                0,
                &json!({
                    "work": "w1",
                    "owner": "bob",
                    "title": "Initial delivery",
                    "artifacts": []
                }),
                None,
            )?;
            Ok(())
        });

        // Unfiltered wait (`on_events: []`) must NOT be vacuously rejected as user_message-only
        // when work_outcomes_count > 0 && work_deliveries_count > 0.
        stage_decision(
            &mut store,
            dir.path(),
            "call-passive-empty-events-ok",
            json!({}),
            json!([]),
            json!({
                "kind": "wait",
                "reason": "awaiting any arrival after team delivery",
                "wake_at_unix": null,
                "on_events": []
            }),
            None,
        );
        adopt(&mut store, "call-passive-empty-events-ok")
            .expect("unfiltered on_events:[] passive wait must be allowed once outcome and delivery exist");

        // Explicit `on_events: ["user_message"]` with zero operations & reply:null is still rejected.
        stage_decision(
            &mut store,
            dir.path(),
            "call-passive-user-only-rejected",
            json!({}),
            json!([]),
            json!({
                "kind": "wait",
                "reason": "only waiting on user",
                "wake_at_unix": null,
                "on_events": ["user_message"]
            }),
            None,
        );
        adopt(&mut store, "call-passive-user-only-rejected")
            .expect_err("explicit user_message-only passive wait must remain rejected");
    }

    #[test]
    fn closest_object_hint_skips_snap_field_and_short_circuits_existing_64_hex_before_supplied() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing_digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let supplied_similar = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde0";
        let snap_field_digest = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let store = setup_adopt_store(dir.path(), false, |tx| {
            tx.execute(
                "INSERT INTO objects(digest, media, bytes) VALUES(?1, 'text/plain; charset=utf-8', ?2)",
                params![existing_digest, b"existing payload".as_slice()],
            )?;
            tx.execute(
                "INSERT INTO objects(digest, media, bytes) VALUES(?1, 'application/vnd.ap.snap-field+json', ?2)",
                params![snap_field_digest, br#"{"secret":"internal"}"#.as_slice()],
            )?;
            Ok(())
        });

        let existing_ref = format!("object:{existing_digest}");
        let supplied_similar_ref = format!("object:{supplied_similar}");
        assert_eq!(
            closest_object_hint(
                &store.db,
                Some("alice"),
                &existing_ref,
                std::slice::from_ref(&supplied_similar_ref),
            ),
            "",
            "existing 64-hex DB digest must short-circuit before closest_supplied_object_hint"
        );

        let snap_trunc = format!("object:{}", &snap_field_digest[..60]);
        assert_eq!(
            closest_object_hint(&store.db, Some("alice"), &snap_trunc, &[]),
            "",
            "snap-field+json internal objects must never be hinted"
        );
    }

    #[test]
    fn validate_external_enforces_read_scope_on_print_html_and_render_svg() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut bob_dev_digest = String::new();
        let store = setup_adopt_store(dir.path(), false, |tx| {
            let bob_dev = store::write(
                tx,
                "development",
                "dev-bob-secret",
                0,
                &json!({
                    "owner": "bob",
                    "work": "w1",
                    "question": "Bob private vault reflection",
                    "state": "open"
                }),
                None,
            )?;
            bob_dev_digest = bob_dev.digest.clone();
            let html_blob = store::put_bytes(tx, "text/html; charset=utf-8", b"<html><body>ok</body></html>")?;
            store::write(
                tx,
                "asset",
                "asset-htmlpub0001",
                0,
                &json!({
                    "work": "w1",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "path": "reports/index.html",
                    "blob": html_blob,
                    "cues": ["html"],
                    "qualifications": []
                }),
                None,
            )?;
            let svg_blob = store::put_bytes(
                tx,
                "image/svg+xml",
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"></svg>"#,
            )?;
            store::write(
                tx,
                "asset",
                "asset-svgpub0001",
                0,
                &json!({
                    "work": "w1",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "path": "figures/ok.svg",
                    "blob": svg_blob,
                    "cues": ["svg"],
                    "qualifications": []
                }),
                None,
            )?;
            store::write(
                tx,
                "asset",
                "asset-svgpriv001",
                0,
                &json!({
                    "work": "w1",
                    "owner": "bob",
                    "last_content_author": "bob",
                    "path": "figures/leak.svg",
                    "blob": bob_dev_digest,
                    "cues": ["svg"],
                    "qualifications": []
                }),
                None,
            )?;
            Ok(())
        });

        let alice = test_persona("alice", "Alice");
        let bob_obj = format!("object:{bob_dev_digest}");

        // Direct cross-persona private object in document.print_html must be rejected.
        let print_direct_err = validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "p1".to_owned(),
                tool: "document.print_html".to_owned(),
                input: json!({
                    "reference": bob_obj,
                    "resources": []
                }),
            },
        )
        .expect_err("document.print_html must reject cross-persona private object")
        .to_string();
        assert!(
            print_direct_err.contains("read scope"),
            "expected read scope rejection, got: {print_direct_err}"
        );

        // Cross-persona private object smuggled via document.print_html.resources must be rejected.
        let print_res_err = validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "p2".to_owned(),
                tool: "document.print_html".to_owned(),
                input: json!({
                    "reference": "asset:asset-htmlpub0001@1",
                    "resources": [
                        {"path": "style.css", "reference": format!("object:{bob_dev_digest}")}
                    ]
                }),
            },
        )
        .expect_err("document.print_html must reject cross-persona private resource")
        .to_string();
        assert!(
            print_res_err.contains("read scope"),
            "expected read scope rejection, got: {print_res_err}"
        );

        // In-scope HTML asset succeeds.
        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "p3".to_owned(),
                tool: "document.print_html".to_owned(),
                input: json!({
                    "reference": "asset:asset-htmlpub0001@1",
                    "resources": []
                }),
            },
        )
        .expect("in-scope document.print_html must succeed");

        // Cross-persona private blob behind an asset in image.render_svg must be rejected.
        let svg_priv_err = validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "s1".to_owned(),
                tool: "image.render_svg".to_owned(),
                input: json!({
                    "reference": "asset:asset-svgpriv001@1"
                }),
            },
        )
        .expect_err("image.render_svg must enforce read_scope on referenced blob")
        .to_string();
        assert!(
            svg_priv_err.contains("read scope"),
            "expected read scope rejection, got: {svg_priv_err}"
        );

        // Non-canonical handle on image.render_svg must be rejected.
        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "s2".to_owned(),
                tool: "image.render_svg".to_owned(),
                input: json!({
                    "reference": "asset:asset-svgpub0001@01"
                }),
            },
        )
        .expect_err("image.render_svg must reject non-canonical asset handle");

        // In-scope canonical SVG asset succeeds.
        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "s3".to_owned(),
                tool: "image.render_svg".to_owned(),
                input: json!({
                    "reference": "asset:asset-svgpub0001@1"
                }),
            },
        )
        .expect("in-scope canonical image.render_svg must succeed");
    }

    #[test]
    fn check_references_with_supplied_enforces_read_scope_without_oracle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut bob_dev_digest = String::new();
        let mut bob_private_event_seq = 0i64;
        let store = setup_adopt_store(dir.path(), false, |tx| {
            store::write(
                tx,
                "development",
                "dev-alice",
                0,
                &json!({"owner": "alice", "work": "w1", "question": "own"}),
                None,
            )?;
            let bob_dev = store::write(
                tx,
                "development",
                "dev-bob",
                0,
                &json!({"owner": "bob", "work": "w1", "question": "private"}),
                None,
            )?;
            bob_dev_digest = bob_dev.digest;
            bob_private_event_seq = store::event(
                tx,
                "w1",
                "bob",
                "bob",
                "tool_result",
                &json!({"operation": "op1", "tool": "persona.read", "result": "object:deadbeef"}),
                Some("call-bob-priv"),
            )?;
            Ok(())
        });

        // Alice can cite her own development and persona record.
        check_references_with_supplied(
            &store.db,
            Some("alice"),
            &[
                "development:dev-alice@1".to_owned(),
                "persona:alice@1".to_owned(),
            ],
            &[],
        )
        .expect("own development and persona handles must be allowed");

        // Bob's private development vs nonexistent development must fail with indistinguishable read-scope errors.
        let bob_dev_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            &["development:dev-bob@1".to_owned()],
            &[],
        )
        .expect_err("cross-persona development must be rejected")
        .to_string();
        let missing_dev_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            &["development:dev-missing@1".to_owned()],
            &[],
        )
        .expect_err("missing development must be rejected")
        .to_string();
        assert!(bob_dev_err.contains("read scope"), "got: {bob_dev_err}");
        assert!(missing_dev_err.contains("read scope"), "got: {missing_dev_err}");
        assert_eq!(
            bob_dev_err.replace("development:dev-bob@1", "<REF>"),
            missing_dev_err.replace("development:dev-missing@1", "<REF>"),
            "existing cross-persona and missing development errors must be indistinguishable"
        );

        // Bob's private object vs nonexistent 64-hex object must both fail with read-scope errors.
        let bob_obj = format!("object:{bob_dev_digest}");
        let missing_obj = format!("object:{}", "a".repeat(64));
        let bob_obj_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            std::slice::from_ref(&bob_obj),
            &[],
        )
        .expect_err("cross-persona object must be rejected")
        .to_string();
        let missing_obj_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            std::slice::from_ref(&missing_obj),
            &[],
        )
        .expect_err("missing object must be rejected")
        .to_string();
        assert_eq!(
            bob_obj_err.replace(&bob_obj, "<REF>"),
            missing_obj_err.replace(&missing_obj, "<REF>"),
            "existing cross-persona and missing object errors must be indistinguishable"
        );

        // Bob's private experience event must be rejected for Alice.
        let bob_exp = format!("experience:event-{bob_private_event_seq}@1");
        let bob_exp_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            std::slice::from_ref(&bob_exp),
            &[],
        )
        .expect_err("cross-persona private experience must be rejected")
        .to_string();
        assert!(bob_exp_err.contains("read scope"), "got: {bob_exp_err}");

        // Bob's persona record (and revision hint probe) must not leak revision counts to Alice.
        let bob_persona_err = check_references_with_supplied(
            &store.db,
            Some("alice"),
            &["persona:bob@2".to_owned()],
            &[],
        )
        .expect_err("cross-persona persona handle must be rejected")
        .to_string();
        assert!(
            !bob_persona_err.contains("latest character record")
                && !bob_persona_err.contains("only character record revision"),
            "persona_rev_hint must not leak another persona's revisions: {bob_persona_err}"
        );
    }

    #[test]
    fn validate_external_rejects_traversal_and_sensitive_paths_on_import_and_image_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = setup_adopt_store(dir.path(), false, |tx| {
            let blob = store::put_bytes(tx, "text/plain; charset=utf-8", b"seed")?;
            store::write(
                tx,
                "asset",
                "asset-base000001",
                0,
                &json!({
                    "work": "w1",
                    "owner": "alice",
                    "last_content_author": "alice",
                    "path": "notes/base.txt",
                    "blob": blob,
                    "cues": ["base"],
                    "qualifications": []
                }),
                None,
            )?;
            Ok(())
        });
        let alice = test_persona("alice", "Alice");

        for bad_host_path in ["../secret.txt", "/etc/passwd", ".env", ".ssh/id_rsa", ".git/config"] {
            assert!(
                validate_external(
                    &store.db,
                    &alice,
                    &Operation {
                        id: "imp-bad".to_owned(),
                        tool: "asset.import".to_owned(),
                        input: json!({
                            "host_path": bad_host_path,
                            "path": "notes/imported.txt",
                            "cues": ["test"]
                        }),
                    },
                )
                .is_err(),
                "asset.import must reject bad host_path {bad_host_path:?}"
            );
        }

        // Empty resource.kind and non-canonical base must be rejected at adoption time.
        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "imp-res".to_owned(),
                tool: "asset.import".to_owned(),
                input: json!({
                    "host_path": "reports/ok.txt",
                    "path": "notes/ok.txt",
                    "cues": ["ok"],
                    "resource": {"kind": "   ", "sources": []}
                }),
            },
        )
        .expect_err("asset.import must reject blank resource.kind");

        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "imp-base".to_owned(),
                tool: "asset.import".to_owned(),
                input: json!({
                    "host_path": "reports/ok.txt",
                    "path": "notes/base.txt",
                    "base": "asset:asset-base000001@01",
                    "cues": ["ok"]
                }),
            },
        )
        .expect_err("asset.import must reject non-canonical base handle");

        for bad_img_path in ["../escape.png", "/tmp/leak.png", ".env", ".aws/credentials"] {
            assert!(
                validate_external(
                    &store.db,
                    &alice,
                    &Operation {
                        id: "img-bad".to_owned(),
                        tool: "image.read".to_owned(),
                        input: json!({"path": bad_img_path}),
                    },
                )
                .is_err(),
                "image.read must reject bad path {bad_img_path:?}"
            );
        }

        validate_external(
            &store.db,
            &alice,
            &Operation {
                id: "img-ok".to_owned(),
                tool: "image.read".to_owned(),
                input: json!({"path": "figures/chart.png"}),
            },
        )
        .expect("relative non-sensitive image.read path must succeed");
    }

    #[test]
    fn from_edition_resolves_same_turn_delivery_alias_and_reorders() {
        assert!(
            RESOLVABLE_OBJECT_KEYS.contains(&"from_edition"),
            "from_edition must be in RESOLVABLE_OBJECT_KEYS"
        );
        let ops = vec![
            Operation {
                id: "req1".to_owned(),
                tool: "work.request".to_owned(),
                input: json!({
                    "kind": "task",
                    "need": "Follow up on edition",
                    "invitees": ["bob"],
                    "from_edition": "$d1"
                }),
            },
            Operation {
                id: "d1".to_owned(),
                tool: "result.deliver".to_owned(),
                input: json!({
                    "title": "Edition 1",
                    "scope": "complete",
                    "supported_use": "Ready",
                    "artifacts": []
                }),
            },
        ];
        let order = order_operations_for_aliases(&ops).expect("reordered from_edition must order");
        assert_eq!(order, vec![1, 0], "result.deliver must run before work.request");

        let mut req = ops[0].clone();
        let mut aliases = BTreeMap::new();
        aliases.insert("d1".to_owned(), "delivery:deliv-abc123@1".to_owned());
        resolve_operation(&mut req, &aliases).expect("from_edition alias must resolve");
        assert_eq!(req.input["from_edition"], json!("delivery:deliv-abc123@1"));

        let raw_ops: Vec<Value> = ops
            .iter()
            .map(|o| serde_json::to_value(o).expect("serialize op"))
            .collect();
        let proof_order = crate::neural::accepted_choice::execution_order(&raw_ops)
            .expect("accepted_choice::execution_order must match");
        assert_eq!(proof_order, vec![1, 0]);
    }

    #[test]
    fn chained_same_turn_alias_resolves_in_next_context_references() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));

        // Forward order: asset.save(a1) -> asset.read(r1, reference:"$a1") -> next_context.references:["$r1"]
        stage_decision_with_references(
            &mut store,
            dir.path(),
            "call-chained-forward",
            json!({}),
            json!([
                {
                    "id": "a1",
                    "tool": "asset.save",
                    "input": {
                        "path": "notes/chain-forward.md",
                        "base": null,
                        "text": "Forward chained content",
                        "cues": ["chain"]
                    }
                },
                {
                    "id": "r1",
                    "tool": "asset.read",
                    "input": {
                        "reference": "$a1"
                    }
                }
            ]),
            json!(["$r1"]),
            json!({"kind": "ready", "purpose": "keep newly saved asset pinned"}),
            None,
        );
        adopt(&mut store, "call-chained-forward")
            .expect("chained same-turn asset.save -> asset.read -> next_context.references must adopt");
        let part_rec = store::required(&store.db, "participation", "w1/alice").expect("part");
        let part: Participation = decode(&part_rec.body).expect("decode part");
        assert_eq!(part.context.len(), 1);
        match &part.context[0] {
            ContextResource::Full(r) => {
                assert!(
                    r.starts_with("asset:") && r.ends_with("@1"),
                    "expected resolved asset handle, got {r:?}"
                );
            }
            other => panic!("expected ContextResource::Full, got {other:?}"),
        }

        // Reversed operation order: asset.read(r2, reference:"$a2") listed before asset.save(a2).
        stage_decision_with_references(
            &mut store,
            dir.path(),
            "call-chained-reversed",
            json!({}),
            json!([
                {
                    "id": "r2",
                    "tool": "asset.read",
                    "input": {
                        "reference": "$a2"
                    }
                },
                {
                    "id": "a2",
                    "tool": "asset.save",
                    "input": {
                        "path": "notes/chain-reversed.md",
                        "base": null,
                        "text": "Reversed chained content",
                        "cues": ["chain"]
                    }
                }
            ]),
            json!(["$r2"]),
            json!({"kind": "ready", "purpose": "keep reordered asset pinned"}),
            None,
        );
        adopt(&mut store, "call-chained-reversed")
            .expect("reordered chained asset.read($a2) + asset.save(a2) -> next_context.references must adopt");
        let part_rec = store::required(&store.db, "participation", "w1/alice").expect("part");
        let part: Participation = decode(&part_rec.body).expect("decode part");
        assert_eq!(part.context.len(), 1);
        match &part.context[0] {
            ContextResource::Full(r) => {
                assert!(
                    r.starts_with("asset:") && r.ends_with("@1"),
                    "expected resolved asset handle, got {r:?}"
                );
            }
            other => panic!("expected ContextResource::Full, got {other:?}"),
        }
    }

    #[test]
    fn workspace_write_enforces_occ_on_untracked_disk_file_without_misattributing_author() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("notes")).expect("mkdir notes");
        let initial_bytes = b"pre-existing untracked host file";
        std::fs::write(dir.path().join("notes/external.md"), initial_bytes)
            .expect("write untracked file");
        let actual_sha = crate::store::sha256_bytes(initial_bytes);
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));

        // overwrite:true with expected_sha256:null must NOT silently clobber an untracked disk file.
        stage_decision(
            &mut store,
            dir.path(),
            "call-write-untracked-no-occ",
            json!({}),
            json!([{
                "id": "w1",
                "tool": "workspace.write",
                "input": {
                    "path": "notes/external.md",
                    "text": "clobbered",
                    "overwrite": true,
                    "expected_sha256": null
                }
            }]),
            json!({"kind": "ready", "purpose": "overwrite"}),
            None,
        );
        let err = adopt(&mut store, "call-write-untracked-no-occ")
            .expect_err("workspace.write must reject untracked disk file without expected_sha256")
            .to_string();
        assert!(
            err.contains("optimistic-concurrency conflict"),
            "expected OCC error, got: {err}"
        );

        // Passing the matching expected_sha256 succeeds and does NOT stamp author before completion.
        stage_decision(
            &mut store,
            dir.path(),
            "call-write-untracked-with-occ",
            json!({}),
            json!([{
                "id": "w2",
                "tool": "workspace.write",
                "input": {
                    "path": "notes/external.md",
                    "text": "intentional update",
                    "overwrite": true,
                    "expected_sha256": actual_sha
                }
            }]),
            json!({"kind": "ready", "purpose": "overwrite with occ"}),
            None,
        );
        adopt(&mut store, "call-write-untracked-with-occ")
            .expect("workspace.write with matching expected_sha256 must adopt");

        let head = store::get_workspace_file(&store.db, "notes/external.md")
            .expect("get workspace file")
            .expect("pending claim row");
        assert_eq!(head.author, "", "untracked pending claim must not misattribute author");
        assert_eq!(head.pending_author.as_deref(), Some("alice"));
        let outbox_id = head.outbox_id.expect("pending outbox id");

        // Simulating outbox failure clears pending claim without stamping author = "alice".
        store::clear_workspace_file_outbox(&store.db, "notes/external.md", &outbox_id, None, 1001)
            .expect("clear failed outbox");
        let after_fail = store::get_workspace_file(&store.db, "notes/external.md")
            .expect("get workspace file")
            .expect("retained row");
        assert_eq!(
            after_fail.author, "",
            "failed write must leave untouched file unattributed"
        );
        assert!(after_fail.outbox_id.is_none());
    }

    #[test]
    fn collect_grounded_work_urls_covers_workspace_open_asset_import_and_command_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = setup_adopt_store(dir.path(), false, |tx| {
            let snap_d = store::put(tx, &json!({"invocation": "call-ground-1"}))?;
            let resp_d = store::put(tx, &json!({}))?;
            let rec_d = store::put(tx, &json!({}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                 VALUES('call-ground-1','w1','alice','accepted',?1,?2,?3,1000,1000)",
                params![snap_d, resp_d, rec_d],
            )?;

            // 1. workspace.open outbox completion
            let open_file_blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"See docs at https://open-grounding.org/docs/guide for details.",
            )?;
            let open_op = store::put(
                tx,
                &json!({"id": "op-open", "tool": "workspace.open", "input": {"paths": ["README.md"]}}),
            )?;
            let open_res = store::put(
                tx,
                &json!({
                    "view": "project_view:w1/alice@1",
                    "files": [{"path": "README.md", "reference": format!("object:{open_file_blob}"), "sha256": open_file_blob}],
                    "host_files_written": false
                }),
            )?;
            tx.execute(
                "INSERT INTO outbox VALUES('eff-open','call-ground-1',0,'w1','alice',?1,'completed',?2)",
                params![open_op, open_res],
            )?;

            // 2. asset.import outbox completion
            let import_blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"Spec lives at https://import-grounding.org/spec/v2.",
            )?;
            let import_op = store::put(
                tx,
                &json!({"id": "op-imp", "tool": "asset.import", "input": {"host_path": "SPEC.md", "path": "docs/spec.md"}}),
            )?;
            let import_res = store::put(
                tx,
                &json!({"reference": "asset:asset-imp00001@1", "blob": import_blob, "bytes": 51, "source": "SPEC.md"}),
            )?;
            tx.execute(
                "INSERT INTO outbox VALUES('eff-imp','call-ground-1',1,'w1','alice',?1,'completed',?2)",
                params![import_op, import_res],
            )?;

            // 3. command.run (WASI) outbox completion (intent URLs must NOT self-ground)
            let stdout_blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"Computed link: https://wasi-stdout.grounding-test.org/output",
            )?;
            let file_out_blob = store::put_bytes(
                tx,
                "text/plain; charset=utf-8",
                b"Artifact URL: https://wasi-file.grounding-test.org/artifact",
            )?;
            let run_op = store::put(
                tx,
                &json!({"id": "op-run", "tool": "command.run", "input": {"installation": "inst-1"}}),
            )?;
            let run_res = store::put(
                tx,
                &json!({
                    "receipt": "command_run:cmd-1@1",
                    "result": {
                        "exit_code": 0,
                        "process_succeeded": true,
                        "intent": {
                            "arguments": ["https://intent-only.grounding-test.org/should-not-ground"]
                        },
                        "stdout": {"object": format!("object:{stdout_blob}")},
                        "outputs": {
                            "out.txt": {"object": format!("object:{file_out_blob}")}
                        }
                    }
                }),
            )?;
            tx.execute(
                "INSERT INTO outbox VALUES('eff-run','call-ground-1',2,'w1','alice',?1,'completed',?2)",
                params![run_op, run_res],
            )?;
            Ok(())
        });

        let (full_set, _base_set) =
            collect_grounded_work_urls(&store.db, "w1", "alice", &BTreeSet::new())
                .expect("collect grounded URLs");
        let has_url = |raw: &str| {
            let (norm, _) = normalize_external_url(raw).expect("valid test url");
            full_set.contains(&norm)
        };
        assert!(
            has_url("https://open-grounding.org/docs/guide"),
            "workspace.open file URL must be grounded"
        );
        assert!(
            has_url("https://import-grounding.org/spec/v2"),
            "asset.import file URL must be grounded"
        );
        assert!(
            has_url("https://wasi-stdout.grounding-test.org/output"),
            "command.run stdout URL must be grounded"
        );
        assert!(
            has_url("https://wasi-file.grounding-test.org/artifact"),
            "command.run output file URL must be grounded"
        );
        assert!(
            !has_url("https://intent-only.grounding-test.org/should-not-ground"),
            "command.run intent argument URL must not self-ground"
        );
    }

    #[test]
    fn asset_save_and_human_withdraw_block_secrets_in_resource_kind_and_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |_| Ok(()));

        // 1. asset.save with secret URL userinfo in resource.kind must be blocked.
        stage_decision(
            &mut store,
            dir.path(),
            "call-save-secret-kind",
            json!({}),
            json!([{
                "id": "a1",
                "tool": "asset.save",
                "input": {
                    "path": "notes/clean.md",
                    "base": null,
                    "text": "Clean body text",
                    "cues": ["clean"],
                    "resource": {
                        "kind": "guide https://tok_live_987654321@git.acme-corp.org/repo",
                        "sources": []
                    }
                }
            }]),
            json!({"kind": "ready", "purpose": "save"}),
            None,
        );
        let save_err = adopt(&mut store, "call-save-secret-kind")
            .expect_err("asset.save must block secret in resource.kind")
            .to_string();
        assert!(
            save_err.contains("asset.resource.kind"),
            "expected asset.resource.kind finding, got: {save_err}"
        );

        // 2. Create a valid human request, then attempt human.withdraw with a secret in reason.
        stage_decision(
            &mut store,
            dir.path(),
            "call-open-hr",
            json!({}),
            json!([{
                "id": "hr1",
                "tool": "human.request",
                "input": {
                    "title": "Check hardware",
                    "action": "Confirm LED blinks",
                    "return_requested": "Status note",
                    "artifacts": [],
                    "deliveries": []
                }
            }]),
            json!({"kind": "ready", "purpose": "opened request"}),
            None,
        );
        adopt(&mut store, "call-open-hr").expect("human.request must adopt");
        let hr_id: String = store
            .db
            .query_row(
                "SELECT id FROM heads WHERE kind='human_request' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("human_request head");
        let hr_handle = format!("human_request:{hr_id}@1");

        stage_decision(
            &mut store,
            dir.path(),
            "call-withdraw-secret",
            json!({}),
            json!([{
                "id": "w1",
                "tool": "human.withdraw",
                "input": {
                    "request": hr_handle,
                    "reason": "Cancelled via https://tok_live_987654321@git.acme-corp.org/cancel"
                }
            }]),
            json!({"kind": "ready", "purpose": "withdraw"}),
            None,
        );
        let withdraw_err = adopt(&mut store, "call-withdraw-secret")
            .expect_err("human.withdraw must block secret in reason")
            .to_string();
        assert!(
            withdraw_err.contains("human.withdraw.reason"),
            "expected human.withdraw.reason finding, got: {withdraw_err}"
        );
    }

    fn setup_e0_birth_store(dir: &Path, confidential_workspace: bool) -> Store {
        store::Store::create(dir, |tx| {
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({
                    "working_directory": dir.to_string_lossy(),
                    "confidential_workspace": confidential_workspace,
                }),
                None,
            )?;
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({
                    "id": "w1",
                    "phase": "open",
                    "kind": "task"
                }),
                None,
            )?;
            let mut alice = test_persona("alice", "Alice");
            alice.model = None;
            alice.epoch = 0;
            alice.lifecycle = "pending".to_owned();
            store::write(tx, "persona", "alice", 0, &alice, None)?;
            let mut part = test_participation(
                "alice",
                Continuation::Ready {
                    purpose: "birth".to_owned(),
                },
            );
            part.accepted = false;
            part.turn = 0;
            store::write(tx, "participation", "w1/alice", 0, &part, None)?;
            Ok(())
        })
        .expect("create E0 birth store")
    }

    fn valid_initialize_input(actor: &str, bias_shift: f64) -> Value {
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().expect("standard contract digest");
        json!({
            "package": {
                "version": 1,
                "persona": actor,
                "contract": contract_digest,
                "predecessor": null,
                "hidden_units": 0,
                "parameters": [],
                "intent": format!("Calibrated E1 compass ({bias_shift})"),
                "evidence": [format!("persona:{actor}@1")],
            },
            "biases": {
                "exploration": 0.25 + bias_shift,
                "verification": -0.15 + bias_shift,
                "clarification": 0.40 + bias_shift,
            },
            "named_parameters": [
                {"output": "exploration", "input": "uncertainty", "value": 0.30},
                {"output": "verification", "input": "ambiguity", "value": -0.25},
            ]
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_verified_e0_decision(
        store: &mut Store,
        dir: &Path,
        call: &str,
        selected_resources: Value,
        operations: Value,
        maintenance: Value,
        next_model: Value,
        continuation: Value,
    ) {
        store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE invocations SET state='rejected'
                     WHERE actor='alice' AND state IN ('prepared','dispatched','responded')",
                    [],
                )?;
                let persona_rec = store::required(tx, "persona", "alice")?;
                let persona: Persona = decode(&persona_rec.body)?;
                let part_rec = store::required(tx, "participation", "w1/alice")?;
                let work_rec = store::required(tx, "work", "w1")?;
                let control_versions = store::control_versions(tx, "w1", "alice")?;
                let max_seq: i64 =
                    tx.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
                let contract_digest =
                    store::put_bytes(tx, "text/plain; charset=utf-8", b"test-birth-contract")?;
                let snapshot = Snapshot {
                    contract_object: contract_digest,
                    invocation: call.to_owned(),
                    persona_revision: persona_rec.reference.revision,
                    participation_revision: part_rec.reference.revision,
                    work: "w1".to_owned(),
                    actor: "alice".to_owned(),
                    epoch: persona.epoch,
                    model: persona.model,
                    cursor: max_seq,
                    observation_through: max_seq,
                    work_delivery_head: None,
                    data: json!({
                        "now_unix": 1_000,
                        "control_versions": control_versions,
                        "host_working_directory": dir.to_string_lossy(),
                        "work": {
                            "reference": work_rec.reference.handle(),
                            "record": work_rec.body,
                        },
                        "tray_2_commission": {
                            "new_events": [],
                            "peers": [],
                        },
                        "tray_3_chosen_pages": {
                            "selected_resources": selected_resources,
                        },
                        "tray_4_receipt": {},
                    }),
                    data_order: Vec::new(),
                    nested_data_order: BTreeMap::new(),
                    supplied_references: Vec::new(),
                    tool_names: Vec::new(),
                    image_blobs: Vec::new(),
                };
                let prompt = context::prompt(tx, &snapshot)?;
                let prompt_sha = crate::store::sha256_bytes(prompt.as_bytes());
                let decision_json = json!({
                    "version": 5,
                    "invocation": call,
                    "work": {
                        "status": "ongoing",
                        "reason": "Closed-curtain birth step",
                        "evidence": [],
                        "remaining": ["complete birth"],
                    },
                    "operations": operations,
                    "maintenance": maintenance,
                    "next_model": next_model,
                    "next_context": {
                        "appraisal": {"kind": "baseline", "reason": "birth"},
                        "references": [],
                        "tools": [],
                        "working_note": "birth step",
                    },
                    "continuation": continuation,
                    "reply": null,
                    "reply_to": null,
                });
                let receipt_json = json!({
                    "response_completed": true,
                    "audit": {
                        "invocation_id": call,
                        "prompt_sha256": prompt_sha,
                        "image_inputs": [],
                    }
                });
                let snap_digest = store::put(tx, &snapshot)?;
                let resp_digest = store::put(tx, &decision_json)?;
                let receipt_digest = store::put(tx, &receipt_json)?;
                tx.execute(
                    "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                     VALUES(?1,'w1','alice','responded',?2,?3,?4,1000,1000)",
                    params![call, snap_digest, resp_digest, receipt_digest],
                )?;
                store::write(
                    tx,
                    "provider_completion",
                    call,
                    0,
                    &json!({
                        "actor": "alice",
                        "work": "w1",
                        "invocation": call,
                        "response": format!("object:{resp_digest}"),
                        "snapshot": format!("object:{snap_digest}"),
                        "receipt": format!("object:{receipt_digest}"),
                        "disposition": "responded",
                    }),
                    Some(call),
                )?;
                Ok(())
            })
            .expect("stage verified E0 decision");
    }

    #[test]
    fn e0_noop_spin_rejected_with_beat1_and_beat2_guidance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_e0_birth_store(dir.path(), true);

        // Beat 1 no-op spin must be rejected with Beat 1 persona.initialize guidance.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-e0-noop-beat1",
            json!([]),
            json!([]),
            json!({"kind": "no_change"}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "thinking"}),
        );
        let beat1_err = adopt(&mut store, "call-e0-noop-beat1")
            .expect_err("E0 Beat 1 no-op spin must be rejected")
            .to_string();
        assert!(beat1_err.contains("Beat 1"), "got: {beat1_err}");
        assert!(beat1_err.contains("persona.initialize"), "got: {beat1_err}");

        // After Beat 1 creates a birth candidate, a no-op spin must guide to Beat 2 activation.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-e0-beat1-init",
            json!([]),
            json!([{
                "id": "init1",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.0),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "initial birth"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "audit Beat 1 candidate"}),
        );
        adopt(&mut store, "call-e0-beat1-init").expect("Beat 1 persona.initialize must succeed");

        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-e0-noop-beat2",
            json!([]),
            json!([]),
            json!({"kind": "no_change"}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "stalling"}),
        );
        let beat2_err = adopt(&mut store, "call-e0-noop-beat2")
            .expect_err("E0 Beat 2 no-op spin must be rejected")
            .to_string();
        assert!(beat2_err.contains("Beat 2"), "got: {beat2_err}");
        assert!(beat2_err.contains("candidate:"), "got: {beat2_err}");
    }

    #[test]
    fn beat2_bounded_persona_initialize_repair_capped_at_two() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_e0_birth_store(dir.path(), true);

        // Beat 1 initial candidate succeeds.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-birth-1",
            json!([]),
            json!([{
                "id": "i1",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.0),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "beat 1"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "audit beat 1"}),
        );
        adopt(&mut store, "call-birth-1").expect("Beat 1 candidate should succeed");

        // Bounded Beat 2 repair (2nd candidate) succeeds.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-birth-2",
            json!([]),
            json!([{
                "id": "i2",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.05),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "beat 2 repair"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "activate repaired candidate"}),
        );
        adopt(&mut store, "call-birth-2").expect("Beat 2 repair candidate should succeed");

        // 3rd persona.initialize exceeds the cap of 2 and must be rejected.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-birth-3",
            json!([]),
            json!([{
                "id": "i3",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.10),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "third try"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "excessive init"}),
        );
        let err = adopt(&mut store, "call-birth-3")
            .expect_err("3rd unadopted birth candidate must be rejected")
            .to_string();
        assert!(
            err.contains("Maximum of 2 unadopted initial birth candidates"),
            "got: {err}"
        );
    }

    #[test]
    fn reinvite_clears_stale_context_tools_judgment_and_resets_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_adopt_store(dir.path(), false, |tx| {
            let mut departed = test_participation(
                "alice",
                Continuation::Stop {
                    reason: "left".to_owned(),
                },
            );
            departed.departure = Some("experience:event-99@1".to_owned());
            departed.turn = 9;
            departed.context = vec![ContextResource::Full("asset:asset-stale000001@1".to_owned())];
            departed.tools = vec!["workspace.open".to_owned(), "asset.read".to_owned()];
            departed.last_judgment = Some(WorkJudgment {
                status: Judgment::IndividualSufficient,
                reason: "old judgment".to_owned(),
                evidence: Vec::new(),
                remaining: Vec::new(),
            });
            let head = store::required(tx, "participation", "w1/alice")?;
            store::write(
                tx,
                "participation",
                "w1/alice",
                head.reference.revision,
                &departed,
                None,
            )?;
            Ok(())
        });

        store
            .transaction(|tx| invite(tx, "w1", "alice", "operator", "Fresh re-invite", None))
            .expect("re-invite must succeed");

        let refreshed_rec = store::required(&store.db, "participation", "w1/alice").expect("part");
        let refreshed: Participation = decode(&refreshed_rec.body).expect("decode participation");
        assert!(refreshed.context.is_empty(), "re-invite must clear stale context");
        assert!(refreshed.tools.is_empty(), "re-invite must clear stale tools");
        assert!(
            refreshed.last_judgment.is_none(),
            "re-invite must clear stale last_judgment"
        );
        assert_eq!(refreshed.turn, 0, "re-invite must reset turn to 0");
        assert!(!refreshed.accepted && !refreshed.declined && refreshed.departure.is_none());
    }

    #[test]
    fn switch_model_blocks_stale_candidate_reactivation_and_closed_no_change_and_updates_disposition()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_e0_birth_store(dir.path(), true);

        // 1. Forge and activate a real E0 -> E1 birth candidate via adopt().
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-sw-init",
            json!([]),
            json!([{
                "id": "init1",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.0),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "beat 1"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "audit"}),
        );
        adopt(&mut store, "call-sw-init").expect("Beat 1 init");

        let cand_rec = unadopted_initial_birth_candidates(&store.db, "alice")
            .expect("birth candidates")
            .pop()
            .expect("one birth candidate");
        let cand_handle = cand_rec.reference.handle();

        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-sw-activate",
            json!([{
                "reference": cand_handle,
                "record": cand_rec.body,
            }]),
            json!([]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "activate E1"}}),
            json!({
                "kind": "activate",
                "candidate": cand_handle,
                "expected_model": null,
                "reason": "Activate calibrated E1 compass",
            }),
            json!({"kind": "ready", "purpose": "start active work"}),
        );
        adopt(&mut store, "call-sw-activate").expect("Beat 2 activation must succeed");

        // 2. Attempting to re-activate the already-adopted candidate must be blocked by switch_model.
        let reactivate_err = store
            .transaction(|tx| {
                let mut persona: Persona = decode(&store::required(tx, "persona", "alice")?.body)?;
                persona.model = None; // simulate predecessor match after rollback/reset
                let mut part: Participation =
                    decode(&store::required(tx, "participation", "w1/alice")?.body)?;
                let snap: Snapshot = serde_json::from_value(json!({
                    "contract_object": "object:c",
                    "invocation": "call-sw-reactivate",
                    "persona_revision": 2,
                    "participation_revision": 2,
                    "work": "w1",
                    "actor": "alice",
                    "epoch": 1,
                    "model": null,
                    "cursor": 10,
                    "observation_through": 10,
                    "data": {},
                    "data_order": [],
                    "nested_data_order": {},
                    "supplied_references": [],
                    "tool_names": [],
                    "image_blobs": []
                }))?;
                switch_model(
                    tx,
                    &snap,
                    &mut persona,
                    &mut part,
                    &NextModel::Activate {
                        candidate: cand_handle.clone(),
                        current_development: None,
                        follow_up: None,
                        expected_model: None,
                        reason: "Attempting stale re-activation".to_owned(),
                    },
                    None,
                    None,
                )
            })
            .expect_err("re-activating an already-adopted candidate must be rejected")
            .to_string();
        assert!(
            reactivate_err.contains("already adopted in epoch 1"),
            "got: {reactivate_err}"
        );

        // 3. ClosedNoChange and rejected candidate_review block activation; valid open development
        //    transitions to adopted_and_under_observation and updates revisit_after_event.
        store
            .transaction(|tx| {
                store::write(
                    tx,
                    "development",
                    "q-closed",
                    0,
                    &json!({
                        "owner": "alice",
                        "origin_work": "w1",
                        "adoptions": [],
                        "interpretation": {
                            "question": "Closed question",
                            "disposition": "closed_no_change"
                        }
                    }),
                    None,
                )?;
                store::write(
                    tx,
                    "development",
                    "q-open",
                    0,
                    &json!({
                        "owner": "alice",
                        "origin_work": "w1",
                        "adoptions": [],
                        "candidate_reviews": [
                            {
                                "review": {"candidate": "candidate:cand-rej@1", "reason": "worse", "scope": "all"},
                                "disposition": "rejected"
                            }
                        ],
                        "revisit_after_event": 2,
                        "interpretation": {
                            "question": "Open assessed question",
                            "disposition": "assessed"
                        }
                    }),
                    None,
                )?;
                let snap: Snapshot = serde_json::from_value(json!({
                    "contract_object": "object:c",
                    "invocation": "call-dev-gate",
                    "persona_revision": 2,
                    "participation_revision": 2,
                    "work": "w1",
                    "actor": "alice",
                    "epoch": 1,
                    "model": "m1",
                    "cursor": 25,
                    "observation_through": 25,
                    "data": {},
                    "data_order": [],
                    "nested_data_order": {},
                    "supplied_references": [],
                    "tool_names": [],
                    "image_blobs": []
                }))?;

                let closed_err = validate_activation_development_gate(
                    tx,
                    "alice",
                    "candidate:cand-1@1",
                    "development:q-closed@1",
                    None,
                    &snap,
                )
                .expect_err("ClosedNoChange development question must block activation")
                .to_string();
                assert!(closed_err.contains("closed_no_change"), "got: {closed_err}");

                let rej_cand_err = validate_activation_development_gate(
                    tx,
                    "alice",
                    "candidate:cand-rej@1",
                    "development:q-open@1",
                    None,
                    &snap,
                )
                .expect_err("candidate marked rejected in candidate_reviews must block activation")
                .to_string();
                assert!(rej_cand_err.contains("rejected"), "got: {rej_cand_err}");

                let open_rec = validate_activation_development_gate(
                    tx,
                    "alice",
                    "candidate:cand-good@1",
                    "development:q-open@1",
                    None,
                    &snap,
                )?;
                let updated_handle = apply_development_activation(
                    tx,
                    open_rec,
                    "candidate:cand-good@1",
                    "development:q-open@1",
                    &snap,
                    &json!("m2"),
                    &json!({"reference": "candidate:cand-good@1"}),
                    Some(&json!({"reference": "assessment:a1@1"})),
                    2,
                    "Promote assessed revision",
                    Some("Observe next peer review outcome"),
                )?;
                assert_eq!(updated_handle, "development:q-open@2");
                let updated = store::required(tx, "development", "q-open")?;
                assert_eq!(
                    updated.body["interpretation"]["disposition"],
                    json!("adopted_and_under_observation")
                );
                assert_eq!(updated.body["revisit_after_event"], json!(25));
                Ok(())
            })
            .expect("development gate assertions");
    }

    #[test]
    fn confidential_workspace_suppresses_vault_export() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = setup_e0_birth_store(dir.path(), false);

        // Activate E0 -> E1 so alice has a valid ModelPackage in objects.
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-vault-init",
            json!([]),
            json!([{
                "id": "init1",
                "tool": "persona.initialize",
                "input": valid_initialize_input("alice", 0.0),
            }]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "beat 1"}}),
            json!({"kind": "preserve"}),
            json!({"kind": "ready", "purpose": "audit"}),
        );
        adopt(&mut store, "call-vault-init").expect("init");
        let cand_rec = unadopted_initial_birth_candidates(&store.db, "alice")
            .expect("birth candidates")
            .pop()
            .expect("candidate");
        let cand_handle = cand_rec.reference.handle();
        stage_verified_e0_decision(
            &mut store,
            dir.path(),
            "call-vault-activate",
            json!([{
                "reference": cand_handle,
                "record": cand_rec.body,
            }]),
            json!([]),
            json!({"kind": "detailed", "character": {"kind": "change", "reason": "activate E1"}}),
            json!({
                "kind": "activate",
                "candidate": cand_handle,
                "expected_model": null,
                "reason": "Activate E1",
            }),
            json!({"kind": "ready", "purpose": "begin"}),
        );
        adopt(&mut store, "call-vault-activate").expect("activate");

        let persona: Persona =
            decode(&store::required(&store.db, "persona", "alice").expect("persona").body)
                .expect("decode persona");
        let next_model = NextModel::Activate {
            candidate: cand_handle,
            current_development: None,
            follow_up: None,
            expected_model: None,
            reason: "Activate E1".to_owned(),
        };

        // When confidential_workspace == false, vault export is produced.
        let normal_export = build_vault_adoption_export(
            &store.db,
            true,
            0,
            &persona,
            &next_model,
            None,
            dir.path(),
        )
        .expect("build normal export");
        assert!(
            normal_export.is_some(),
            "non-confidential workspace should build a VaultAdoptionExport"
        );

        // When confidential_workspace == true, automatic host-global vault export is suppressed.
        store
            .transaction(|tx| {
                let cfg = store::required(tx, "config", "runtime")?;
                store::write(
                    tx,
                    "config",
                    "runtime",
                    cfg.reference.revision,
                    &json!({
                        "working_directory": dir.path().to_string_lossy(),
                        "confidential_workspace": true,
                    }),
                    None,
                )?;
                Ok(())
            })
            .expect("enable confidential_workspace");

        let suppressed = build_vault_adoption_export(
            &store.db,
            true,
            0,
            &persona,
            &next_model,
            None,
            dir.path(),
        )
        .expect("build confidential export");
        assert!(
            suppressed.is_none(),
            "confidential_workspace == true must suppress automatic vault export"
        );
    }

    #[test]
    fn persona_patch_alias_and_development_update_auto_ready_flags() {
        assert!(
            RESOLVABLE_OBJECT_KEYS.contains(&"candidate"),
            "candidate must be in RESOLVABLE_OBJECT_KEYS"
        );
        assert!(
            returns_alias("persona.patch"),
            "persona.patch must return a same-turn $alias"
        );
        assert!(
            !is_auto_ready_internal_query_tool("development.update"),
            "development.update must not forcibly rewrite Continuation::Wait into Ready"
        );
        let ops = vec![
            Operation {
                id: "assess1".to_owned(),
                tool: "persona.assess".to_owned(),
                input: json!({"candidate": "$p1", "probes": []}),
            },
            Operation {
                id: "p1".to_owned(),
                tool: "persona.patch".to_owned(),
                input: json!({}),
            },
        ];
        let order =
            order_operations_for_aliases(&ops).expect("persona.patch -> persona.assess ordering");
        assert_eq!(order, vec![1, 0]);
        let mut assess_op = ops[0].clone();
        let mut aliases = BTreeMap::new();
        aliases.insert("p1".to_owned(), "candidate:cand-abc123@1".to_owned());
        resolve_operation(&mut assess_op, &aliases).expect("resolve candidate alias");
        assert_eq!(assess_op.input["candidate"], json!("candidate:cand-abc123@1"));
    }
}
