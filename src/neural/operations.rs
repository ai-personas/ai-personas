//! Atomic adoption and internal effects. External effects are durable outbox
//! entries; their results are never assumed while accepting a decision.
pub(super) mod capture;
pub(super) mod outcome;
use super::{
    context::{self, Snapshot},
    failure, id, now,
    protocol::*,
    store::{self, Reference, Store},
    tools, Result,
};
use crate::persona_model::{Appraisal, FeatureContract, ModelPackage};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T> {
    Ok(serde_json::from_value(value.clone())?)
}
pub fn check_references(db: &Connection, refs: &[String]) -> Result<()> {
    for r in refs {
        context::reference_exists(db, r)
            .map_err(|error| failure(format!("Invalid exact reference {r}: {error}")))?;
    }
    Ok(())
}
pub(super) fn check_shared_evidence(db:&Connection, actor:Option<&str>, references:&[String])->Result<()>{
    for reference in references {
        if let Some(digest) = reference.strip_prefix("object:") {
            store::bytes(db, digest)?;
        } else if reference.starts_with("experience:") {
            super::experience::metadata(db, actor, reference)?;
        } else if reference.starts_with("package_review:") {
            super::package_review::check_reference(db, reference)?;
        } else if store::exact(db, reference)?.reference.handle() != *reference {
            return Err(failure(
                "Use the canonical exact reference handle returned by the workspace",
            ));
        }
    }
    Ok(())
}
pub(super) fn check_appraisal(db: &Connection, a: &Appraisal) -> Result<()> {
    a.validate(&FeatureContract::standard()).map_err(failure)?;
    for f in a.features.values() {
        check_references(db, &f.evidence)?;
    }
    Ok(())
}

pub(super) fn check_appraisal_input(db: &Connection, snapshot: &Snapshot, appraisal: &Appraisal) -> Result<()> {
    check_appraisal(db, appraisal)?;
    if snapshot.development_version >= 4 {
        let mut known = appraisal.features.values().filter(|feature| feature.value.is_some()).peekable();
        if known.peek().is_none() {
            return Err(failure("Choose baseline when all situational features are unknown"));
        }
        for feature in known {
            if feature.evidence.is_empty() || feature.evidence.iter().any(|r| !snapshot.supplied_references.contains(r)) {
                return Err(failure("Link each known appraisal value to an exact reference supplied to this decision, such as work.reference or a received experience"));
            }
            if snapshot.development_version >= 7 {
                for event in feature.evidence.iter().filter(|r| r.starts_with("experience:")) {
                    super::development::observed_experience(db, snapshot, event)?;
                }
            }
            if snapshot.development_version >= 10 && feature.evidence.iter().any(|r|
                (r.starts_with("question_use:") || r.starts_with("development:")) && !super::development::observed(snapshot,r)) {
                return Err(failure("Select the exact development or question_use record for a full read before referencing it in an appraisal."));
            }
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
        "Invalid asset reference {reference:?}: reference requires kind:id@revision (cannot pass a workspace file path directly where an asset:<id>@<rev> handle is required). To publish and deliver a file in one turn, chain workspace.write(id:\"w1\", path:..., text:..., overwrite:true) -> asset.register(id:\"a1\", reference:\"$w1\", path:..., cues:[...]) (with asset_maintenance:{{\"kind\":\"change\",\"operations\":[\"a1\"],\"reason\":\"...\"}}) -> result.deliver(artifacts:[\"$a1\"], ...). To deliver an existing file already on disk (e.g. from command.local), first call asset.import(id:\"imp1\", host_path:{reference:?}, path:...) (listed in asset_maintenance.operations), then pass its returned asset:<id>@1 handle in result.deliver on the next turn."
    )
}

fn check_delivery_evidence(db: &Connection, refs: &[String]) -> Result<()> {
    for r in refs {
        if looks_like_workspace_path(r) {
            return Err(failure(format!(
                "Invalid exact reference {r}: reference requires kind:id@revision (result.deliver.evidence requires retained handles such as experience:event-<seq>@1, asset:<id>@<rev>, or object:<sha256>, or [] when none — never a raw workspace file path). To publish and deliver a file in one turn, chain workspace.write(id:\"w1\", path:..., text:..., overwrite:true) -> asset.register(id:\"a1\", reference:\"$w1\", path:..., cues:[...]) (with asset_maintenance:{{\"kind\":\"change\",\"operations\":[\"a1\"],\"reason\":\"...\"}}) -> result.deliver(artifacts:[\"$a1\"], ...); for an existing file on disk, first call asset.import(id:\"imp1\", host_path:{r:?}, path:...) (in asset_maintenance.operations) and pass the returned asset:<id>@1 handle on the next turn."
            )));
        }
    }
    check_references(db, refs)
}

/// A delivery is a coherent file tree. Keep different deliveries separate, but
/// preserve relative references among files within one delivered package.
pub fn package_paths(
    db: &Connection,
    references: &[String],
) -> Result<BTreeMap<std::path::PathBuf, String>> {
    use std::path::PathBuf;
    let mut paths = BTreeMap::<PathBuf, String>::new();
    for reference in references {
        let asset = store::exact(db, reference).map_err(|error| {
            if looks_like_workspace_path(reference) {
                failure(workspace_path_asset_hint(reference))
            } else if reference.trim().starts_with("object:") {
                failure(format!(
                    "Invalid asset reference {reference:?}: reference requires an exact revision — object:<sha256> (or $<write_op_id> from workspace.write) is a raw byte object, not a registered asset:<id>@<rev> handle. Insert asset.register(id:\"a1\", reference:\"$<write_op_id>\" or {reference:?}, path:..., cues:[...]) (listed in asset_maintenance:{{\"kind\":\"change\",\"operations\":[\"a1\"],\"reason\":\"...\"}}) BEFORE result.deliver(artifacts:[\"$a1\"], ...)."
                ))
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
const RESOLVABLE_OBJECT_KEYS: &[&str] = &[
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
    "evidence",
    "development",
    "agreement",
    "previous",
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
                if RESOLVABLE_OBJECT_KEYS.contains(&key.as_str()) {
                    resolve_value(v, aliases, missing)?;
                } else if v.is_object() {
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
                if RESOLVABLE_OBJECT_KEYS.contains(&key.as_str()) {
                    collect_value_alias_refs(v, out);
                } else if v.is_object() {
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
    if returns_alias(&op.tool) {
        return true;
    }
    if op.tool == "workspace.write" {
        return decode::<tools::WorkspaceWrite>(&op.input)
            .is_ok_and(|w| w.overwrite && w.expected_sha256.is_none());
    }
    false
}

/// Stable topological ordering over same-turn `$id` dependencies between
/// alias-producing operations. Uses Kahn's algorithm with a min-heap on original
/// ordinal so responses with no forward dependencies execute in exact `0..n`
/// order, while reversed chains (e.g. `[result.deliver($a1), asset.register($w1),
/// workspace.write(w1)]`) automatically execute producer-first (`[2, 1, 0]`).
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
            "unavailable local reference {raw_ref}: no operation with ID {id:?} exists in this decision; use the ID of an earlier alias-returning internal operation or an earlier unconditional workspace.write (overwrite=true, no expected_sha256)"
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
                ". No earlier operation in this decision bound a same-turn $id alias (place an unconditional workspace.write with overwrite=true and no expected_sha256, or an internal write like asset.save / asset.register, earlier in operations[]). Note: same-turn $id aliases do NOT persist across turns — to register bytes written or opened on a previous turn, pass the exact object:<sha256> from decision_continuity.recent_workspace_objects or that prior tool_result, or use asset.import(host_path:..., path:...)",
            );
        }
        return msg;
    };
    if let Some(cur) = current_ordinal {
        if target_ordinal == cur {
            return format!(
                "unavailable local reference {raw_ref}: operation {id:?} ({}) cannot reference itself; only earlier operations in this decision can supply a $id alias",
                target_op.tool
            );
        }
        if target_ordinal > cur {
            return format!(
                "unavailable local reference {raw_ref}: operation {id:?} ({}) appears later in this decision (index {target_ordinal} after {cur}); place the producing operation earlier so its $id is available first",
                target_op.tool
            );
        }
    }
    match target_op.tool.as_str() {
        "workspace.edit" => format!(
            "unavailable local reference {raw_ref}: earlier operation {id:?} is workspace.edit, whose resulting bytes depend on the live file on disk and are only known after host execution; wait for its receipt on the next decision before referencing its object, or use an unconditional workspace.write (overwrite=true, no expected_sha256) or asset.save"
        ),
        "workspace.write" => {
            let condition = match decode::<tools::WorkspaceWrite>(&target_op.input) {
                Ok(w) if !w.overwrite && w.expected_sha256.is_some() => {
                    "overwrite=false and expected_sha256 is set"
                }
                Ok(w) if !w.overwrite => "overwrite=false",
                Ok(w) if w.expected_sha256.is_some() => "expected_sha256 is set",
                _ => "overwrite=false or expected_sha256 is set",
            };
            format!(
                "unavailable local reference {raw_ref}: earlier workspace.write {id:?} is conditional ({condition}), so it may be rejected on disk and does not bind a same-turn $id alias; use overwrite=true without expected_sha256 for a same-turn object:<sha256> alias, wait for its receipt on the next decision, or use asset.save"
            )
        }
        tool if tools::is_external(tool) => format!(
            "unavailable local reference {raw_ref}: earlier operation {id:?} ({tool}) is an external effect whose output is produced after adoption and arrives on the next decision; wait for its receipt before referencing its output (for same-turn references, use an internal write like asset.save / asset.register or an unconditional workspace.write)"
        ),
        tool if !returns_alias(tool) => format!(
            "unavailable local reference {raw_ref}: earlier internal operation {id:?} ({tool}) does not return a reusable $id reference; only internal writes that issue a handle (such as asset.save, asset.register, asset.organize, work.outcome, result.deliver, human.request, development.update) or an unconditional workspace.write bind a same-turn $id alias"
        ),
        tool => format!(
            "unavailable local reference {raw_ref}: earlier operation {id:?} ({tool}) did not produce a reusable reference in this decision"
        ),
    }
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
pub(super) fn returns_alias(tool: &str) -> bool {
    matches!(tool, "asset.save" | "asset.register" | "asset.organize" | "work.outcome" | "development.update" | "relationship.record" | "relationship.retire" | "result.review" | "result.deliver" | "human.request" | "human.issue_packet" | "human.withdraw" | "work.propose_agreement" | "work.agreement_position")
}

/// An unconditional `workspace.write` (`overwrite == true` and no `expected_sha256`)
/// pre-stores its exact authored UTF-8 bytes as `object:<sha256>` during adoption
/// so later operations in the same turn can reference it by `$id`.
pub(super) fn same_turn_write_alias(
    db: &Connection,
    raw: &Value,
) -> Result<Option<(String, String)>> {
    if raw["tool"] != "workspace.write" {
        return Ok(None);
    }
    let Some(id) = raw["id"].as_str().filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let Ok(w) = serde_json::from_value::<tools::WorkspaceWrite>(raw["input"].clone()) else {
        return Ok(None);
    };
    if !w.overwrite
        || w.expected_sha256.is_some()
        || validate_workspace_relative_path(&w.path, "workspace.write").is_err()
    {
        return Ok(None);
    }
    let digest = crate::store::sha256_bytes(w.text.as_bytes());
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
        [&digest],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(Some((id.to_owned(), format!("object:{digest}"))))
}

pub(super) fn apply_organization(body: &mut Value, previous: &str, actor: &str, work: &str, change: &tools::AssetMetadata) {
    body["path"] = json!(change.path);
    body["cues"] = json!(change.cues);
    body["retired"] = json!(change.retired);
    body["organization_reason"] = json!(change.reason);
    body["organized_by"] = json!(actor);
    body["organized_in_work"] = json!(work);
    body["previous_revision"] = json!(previous);
}
/// Auto-reconcile `asset_maintenance` bookkeeping against the actual operations
/// in this decision so valid asset/workspace/research turns are never rejected
/// for habit-filled dangling IDs (e.g. `["a1"]` when only `w1` exists), `$`
/// prefixes, duplicate IDs, or omitted required IDs. Genuine tool parameter,
/// path, and reference invariants remain strictly enforced by operation validation.
fn reconcile_asset_maintenance(
    value: &mut Maintenance,
    operations: &[Operation],
    fallback_reason: &str,
) {
    let channel = tools::Channel::AssetMaintenance;
    let mut required_ids = Vec::new();
    let mut required_seen = BTreeSet::new();
    let mut applicable_ids = Vec::new();
    let mut applicable_seen = BTreeSet::new();
    for op in operations {
        if op.id.trim().is_empty() {
            continue;
        }
        if channel.required(&op.tool) && required_seen.insert(op.id.as_str()) {
            required_ids.push(op.id.clone());
        }
        if channel.applicable(&op.tool) && applicable_seen.insert(op.id.as_str()) {
            applicable_ids.push(op.id.clone());
        }
    }
    let existing_reason = match value {
        Maintenance::Change { reason, .. }
        | Maintenance::NoChange { reason }
        | Maintenance::Defer { reason, .. } => reason.trim(),
    };
    let effective_reason = if !existing_reason.is_empty() {
        existing_reason.to_owned()
    } else if !fallback_reason.trim().is_empty() {
        fallback_reason.trim().to_owned()
    } else {
        "Reconciled asset maintenance with decision operations".to_owned()
    };
    let replacement = match value {
        Maintenance::NoChange { reason } | Maintenance::Defer { reason, .. } => {
            if !required_ids.is_empty() {
                Some(Maintenance::Change {
                    operations: required_ids,
                    reason: effective_reason,
                })
            } else {
                if reason.trim().is_empty() {
                    *reason = effective_reason;
                }
                None
            }
        }
        Maintenance::Change {
            operations: ids,
            reason,
        } => {
            if reason.trim().is_empty() {
                *reason = effective_reason.clone();
            }
            let mut normalized = Vec::new();
            let mut seen = BTreeSet::new();
            for raw_id in ids.iter() {
                let clean = raw_id.trim().trim_start_matches('$');
                if applicable_seen.contains(clean) && seen.insert(clean.to_owned()) {
                    normalized.push(clean.to_owned());
                }
            }
            for req_id in &required_ids {
                if seen.insert(req_id.clone()) {
                    normalized.push(req_id.clone());
                }
            }
            if !normalized.is_empty() {
                *ids = normalized;
                None
            } else if !applicable_ids.is_empty() {
                *ids = applicable_ids;
                None
            } else {
                Some(Maintenance::NoChange {
                    reason: effective_reason,
                })
            }
        }
    };
    if let Some(new_value) = replacement {
        *value = new_value;
    }
}

fn maintenance(
    value: &Maintenance,
    operations: &[Operation],
    channel: tools::Channel,
    model_switch: bool,
) -> Result<()> {
    let required = operations.iter().filter(|op| channel.required(&op.tool))
        .map(|op| (op.id.as_str(), op.tool.as_str())).collect::<BTreeMap<_, _>>();
    let reason = match value {
        Maintenance::Change { reason, .. } | Maintenance::NoChange { reason }
        | Maintenance::Defer { reason, .. } => reason,
    };
    if reason.trim().is_empty() {
        return Err(failure("Give a reason for this maintenance decision"));
    }
    match value {
        Maintenance::NoChange { .. } | Maintenance::Defer { .. } => {
            if !required.is_empty() {
                return Err(failure(format!("Use kind change and include these local operation IDs in operations: {}", serde_json::to_string(&required)?)));
            }
            if model_switch {
                return Err(failure("Activation or rollback requires kind change with an empty operations list"));
            }
        }
        Maintenance::Change { operations: ids, .. } => {
            let named = ids.iter().map(String::as_str).collect::<BTreeSet<_>>();
            if named.len() != ids.len() {
                return Err(failure("Name each local operation ID only once"));
            }
            let missing = required.iter().filter(|(id, _)| !named.contains(**id)).collect::<BTreeMap<_, _>>();
            if !missing.is_empty() {
                return Err(failure(format!("Add the missing local operation IDs to operations: {}", serde_json::to_string(&missing)?)));
            }
            let applicable = operations.iter().filter(|op| channel.applicable(&op.tool))
                .map(|op| (op.id.as_str(), op.tool.as_str())).collect::<BTreeMap<_, _>>();
            let unknown = named.iter().filter(|id| !operations.iter().any(|op| op.id == **id)).collect::<Vec<_>>();
            if !unknown.is_empty() {
                let all_ops = operations
                    .iter()
                    .map(|op| (op.id.as_str(), op.tool.as_str()))
                    .collect::<BTreeMap<_, _>>();
                let mut msg = format!(
                    "These IDs have no operation in this response: {}. Operation IDs present in this response: {}; applicable IDs for this channel: {} (use raw operation IDs without a \"$\" prefix).",
                    serde_json::to_string(&unknown)?,
                    serde_json::to_string(&all_ops)?,
                    serde_json::to_string(&applicable)?,
                );
                if applicable.is_empty() && !model_switch {
                    msg.push_str(
                        " With no applicable operations in this response, choose kind \"no_change\" or \"defer\" instead of \"change\".",
                    );
                } else if model_switch {
                    msg.push_str(
                        " Activation or rollback requires kind \"change\" with an empty operations list [].",
                    );
                }
                return Err(failure(msg));
            }
            if !model_switch && !applicable.keys().any(|id| named.contains(id)) {
                return Err(failure(format!("A change needs an applicable local operation ID. Available in this response: {}. With no applicable operations, choose no_change or defer.", serde_json::to_string(&applicable)?)));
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
) -> Result<Reference> {
    check_library_path(path, cues)?;
    if let Some(description)=resource {
        if description.kind.trim().is_empty() {return Err(failure("Give the resource a type or omit its classification"));}
        check_references(db,&description.sources).map_err(|error| {
            failure(format!(
                "{error} (asset resource.sources only accepts exact retained handles like experience:event-<seq>@1, asset:<id>@<rev>, or object:<sha256> — pass sources: [] or omit resource completely instead of workspace file paths or tool names)"
            ))
        })?;
    }
    let work:String=db.query_row("SELECT work FROM invocations WHERE id=?1",[invocation],|r|r.get(0))?;
    let (asset_id, revision, creator, prior_resource) = if let Some(base) = base {
        let record = store::exact(db, base)?;
        if record.reference.kind != "asset" {
            return Err(failure("asset base must be an exact asset"));
        }
        let first=store::exact(db,&format!("asset:{}@1",record.reference.id))?;
        let creator=first.body["owner"].as_str().ok_or_else(||failure("Original asset author unavailable"))?.to_owned();
        (record.reference.id, record.reference.revision,creator,record.body["resource"].clone())
    } else {
        (id("asset")?, 0,actor.to_owned(),Value::Null)
    };
    let description=match resource {Some(resource)=>serde_json::to_value(resource)?,None=>prior_resource};
    let reference = store::write(
        db,
        "asset",
        &asset_id,
        revision,
        &json!({"path":path,"owner":actor,"created_by":creator,"last_content_author":actor,"work":work,"origin_decision":invocation,"origin_operation":operation,
            "previous_revision":base,"resource":description,"blob":blob,"cues":cues,"qualifications":qualifications,"retired":false}),
        Some(invocation),
    )?;
    db.execute("INSERT INTO asset_index VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET path=excluded.path,owner=excluded.owner,cues=excluded.cues",
        params![asset_id,path,actor,serde_json::to_string(cues)?])?;
    Ok(reference)
}

pub(super) fn candidate(
    db: &Connection,
    actor: &str,
    invocation: &str,
    mut package: ModelPackage,
    probes: Value,
    development: Option<&str>,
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
    let record = store::write(
        db,
        "candidate",
        &id("candidate")?,
        0,
        &json!({"owner":actor,"model":digest,"numerical":numerical,"prior_numerical":prior_numerical,"numerical_change":numerical_change,"development":development,"predecessor":package.predecessor,"intent":package.intent,"evidence":package.evidence,"probes":probes}),
        Some(invocation),
    )?;
    Ok(
        json!({"candidate":record.handle(),"model":digest,"numerical":numerical,"numerical_change":numerical_change,"model_object":format!("object:{digest}"),"probes":probes,"active":false}),
    )
}

fn normalized_text_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out.trim_matches(|c: char| !c.is_alphanumeric()).to_owned()
}

fn normalized_tokens(key: &str) -> Vec<&str> {
    key.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect()
}

fn texts_substantially_duplicate(a: &str, b: &str) -> bool {
    let ka = normalized_text_key(a);
    let kb = normalized_text_key(b);
    if ka.is_empty() || kb.is_empty() {
        return false;
    }
    if ka == kb {
        return true;
    }
    if ka.chars().count() < 80 || kb.chars().count() < 80 {
        return false;
    }
    let ta = normalized_tokens(&ka);
    let tb = normalized_tokens(&kb);
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let mut counts_a: BTreeMap<&str, usize> = BTreeMap::new();
    for tok in ta {
        *counts_a.entry(tok).or_default() += 1;
    }
    let mut counts_b: BTreeMap<&str, usize> = BTreeMap::new();
    for tok in tb {
        *counts_b.entry(tok).or_default() += 1;
    }
    let mut shared = 0usize;
    let mut union = 0usize;
    for (&tok, &ca) in &counts_a {
        let cb = counts_b.get(&tok).copied().unwrap_or(0);
        shared += ca.min(cb);
        union += ca.max(cb);
    }
    for (&tok, &cb) in &counts_b {
        if !counts_a.contains_key(&tok) {
            union += cb;
        }
    }
    union > 0 && shared.saturating_mul(100) >= union.saturating_mul(85)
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

fn check_duplicate_peer_message(
    db: &Connection,
    work: &str,
    actor: &str,
    target: &str,
    msg: &tools::Message,
) -> Result<()> {
    let prior: Option<(
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = db
        .query_row(
            "SELECT e.seq, e.created, e.invocation,
                    json_extract(CAST(o.bytes AS TEXT), '$.text'),
                    json_extract(CAST(o.bytes AS TEXT), '$.reply_to'),
                    json_extract(CAST(o.bytes AS TEXT), '$.references')
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.actor = ?2
               AND e.target = ?3
               AND e.kind = 'message'
               AND json_valid(CAST(o.bytes AS TEXT))
             ORDER BY e.seq DESC
             LIMIT 1",
            params![work, actor, target],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    let Some((
        prior_seq,
        prior_created,
        prior_invocation,
        Some(prior_text),
        prior_reply_to,
        prior_refs_raw,
    )) = prior
    else {
        return Ok(());
    };
    if msg.reply_to.is_some() && msg.reply_to != prior_reply_to {
        return Ok(());
    }
    if !msg.references.is_empty() {
        let prior_refs: Vec<String> = prior_refs_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        if msg.references != prior_refs {
            return Ok(());
        }
    }
    if !texts_substantially_duplicate(&msg.text, &prior_text) {
        return Ok(());
    }
    let has_substantive_event: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events e
            JOIN objects o ON o.digest = e.digest
            WHERE e.work = ?1
              AND e.seq > ?2
              AND (
                e.kind IN (
                  'user_message',
                  'requirements_amended',
                  'user_acceptance',
                  'explicit_resume',
                  'human_request_progress',
                  'activity_reopened',
                  'delivery',
                  'package_review',
                  'delivery_check',
                  'outcome_changed',
                  'asset_feedback',
                  'commitment_changed',
                  'responsibility_accepted',
                  'agreement_proposed',
                  'agreement_response',
                  'handoff_offered',
                  'handoff_resolved',
                  'contribution_proposal',
                  'request_reply',
                  'request_delivery',
                  'requester_message',
                  'requester_review'
                )
                OR (e.actor != ?3 AND e.kind IN ('message', 'reply'))
                OR (
                  e.kind = 'tool_result'
                  AND json_valid(CAST(o.bytes AS TEXT))
                  AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.tool'), '') != 'peer.message'
                )
              )
        )",
        params![work, prior_seq, actor],
        |r| r.get(0),
    )?;
    if has_substantive_event {
        return Ok(());
    }
    let has_substantive_version: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM versions v
            JOIN objects o ON o.digest = v.digest
            LEFT JOIN invocations inv ON inv.id = v.invocation
            WHERE v.kind IN ('asset', 'outcome')
              AND json_valid(CAST(o.bytes AS TEXT))
              AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
              AND (
                v.created > ?2
                OR (
                  ?3 IS NOT NULL
                  AND v.invocation IS NOT NULL
                  AND v.invocation != ?3
                  AND inv.rowid > (SELECT rowid FROM invocations WHERE id = ?3)
                )
              )
        )",
        params![work, prior_created, prior_invocation],
        |r| r.get(0),
    )?;
    if has_substantive_version {
        return Ok(());
    }
    Err(failure(
        "Avoid repeating the same peer.message with no new tool results, artifacts, peer messages, or user input since your last message to this target.",
    ))
}

const DUPLICATE_USER_REPLY_ERROR: &str = "You already sent an essentially identical reply to the user with no user response since. Do not repeat the same unanswered reply: set reply to null, and either advance conditional craft with continuation 'ready' (under explicit [unverified premise] markers), reach out to peers directly via peer.message, or if genuinely blocked on outside input use continuation 'wait' with wake_at_unix: null and on_events: [\"user_message\", \"peer_message\"].";

fn is_duplicate_user_reply(
    db: &Connection,
    work: &str,
    actor: &str,
    reply: &str,
) -> Result<bool> {
    let last_operator_seq: i64 = db.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM events
         WHERE work = ?1
           AND target IN (?2, '*')
           AND kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume')",
        params![work, actor],
        |r| r.get(0),
    )?;
    let last_outgoing: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(CAST(o.bytes AS TEXT), '$.text')
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.actor = ?2
               AND e.target = 'user'
               AND e.kind IN ('reply', 'message')
               AND e.seq > ?3
               AND json_valid(CAST(o.bytes AS TEXT))
             ORDER BY e.seq DESC
             LIMIT 1",
            params![work, actor, last_operator_seq],
            |r| r.get(0),
        )
        .optional()?;
    Ok(matches!(
        last_outgoing,
        Some(Some(prior_text)) if texts_substantially_duplicate(reply, &prior_text)
    ))
}

fn internal(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &mut Persona,
    part: &mut Participation,
    operation: &Operation,
    same_turn_writes: &BTreeSet<String>,
    decision_reply: Option<&str>,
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
            Ok(
                json!({"total":hits.len(),"offset":q.offset,"items":hits.into_iter().skip(q.offset).take(q.page_size).collect::<Vec<_>>()}),
            )
        }
        "tools.describe" => {
            let x: tools::Describe = decode(input)?;
            // Describing a schema explicitly selects it for the next call.
            for name in &x.names {
                if !part.tools.contains(name) {
                    part.tools.push(name.clone());
                }
            }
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
            let mut statement = db.prepare("SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created,i.snapshot,i.response,i.receipt FROM events e LEFT JOIN invocations i ON i.id=e.invocation AND i.actor=?2 WHERE e.work=?1 AND (e.actor=?2 OR e.target=?2 OR (e.target='*' AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?2 AND j.kind='invitation' AND j.seq<=e.seq))) ORDER BY e.seq DESC")?;
            let rows = statement
                .query_map(params![work, actor], |r| {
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
        "asset.search" => super::discovery::catalog(db,&decode(input)?),
        "asset.find" => super::discovery::find(db,Some(actor),&decode(input)?),
        "asset.zip_members" => decode::<super::issued_zip::Members>(input)?.inspect(db,Some(actor)),
        "asset.read_zip_text" => decode::<super::issued_zip::MemberText>(input)?.inspect(db,Some(actor)),
        "asset.compare_zips" => super::issued_zip::compare_registered(db,actor,&decode(input)?),
        "asset.read" | "persona.read" => {
            let x: tools::Read = decode(input)?;
            if persona.model.is_none() {
                context::bootstrap_reference(db, actor, &x.reference)?;
            }
            context::read_for(db, Some(actor), &x.reference, x.start, x.end)
        }
        "asset.save" => {
            let x: tools::Save = decode(input)?;
            let blob = store::put_bytes(db, "text/plain; charset=utf-8", x.text.as_bytes())?;
            let r = save_asset(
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
            )?;
            Ok(
                json!({"reference":r.handle(),"blob":blob,"bytes":x.text.len(),"host_file_written":false}),
            )
        }
        "asset.register" => {
            let x: tools::Register = decode(input)?;
            if !x.reference.starts_with("object:") {
                return Err(failure(
                    "Register the exact object reference returned with the retained bytes (use object:<sha256> from a receipt or \"$<write_op_id>\" from an earlier same-turn unconditional workspace.write; to import an existing workspace file on disk directly, use asset.import instead)",
                ));
            }
            let previous = if snapshot.supplied_references.contains(&x.reference)
                || same_turn_writes.contains(&x.reference)
            {
                None
            } else {
                Some(capture::previous(db, snapshot, &x.reference)?.ok_or_else(|| failure("Read or select the receipt containing this object before registering its bytes. For an earlier command output, command.history with its exact object reference finds the retained capture; select the matching command_run receipt in next_context.references. You need not rerun the command or recapture the current file."))?)
            };
            let source = context::byte_resource_for(db, Some(actor), &x.reference)?;
            let asset = save_asset(db,actor,call,&operation.id,&x.path,x.base.as_deref(),&source.digest,&x.cues,&x.qualifications,x.resource.as_ref())?;
            let mut result = json!({"reference":asset.handle(),"blob":source.digest,"bytes":source.bytes.len(),"registered_from":x.reference});
            if let Some(witness) = previous { result["previous_capture"] = witness; }
            Ok(result)
        }
        "asset.feedback" => super::asset_feedback::publish(db, work, actor, Some(call), &decode(input)?),
        "asset.feedback_history" => super::asset_feedback::history(db, &decode(input)?),
        "geometry.history" => super::geometry::history::lookup(db,&decode(input)?),
        "command.history" => super::commands::history(db,&decode(input)?),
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
            if record.reference.kind != "asset"
                || record.reference.handle() != x.reference
                || x.reason.trim().is_empty()
            {
                return Err(failure("invalid asset metadata change"));
            }
            let mut body = record.body;
            apply_organization(&mut body, &record.reference.handle(), actor, work, &x);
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
            let package = x.resolve_package(&contract).map_err(failure)?;
            if persona.model.is_some()
                || package.persona != *actor
                || package.predecessor.is_some()
            {
                return Err(failure("initial model must belong to your uninitialized identity and have no predecessor"));
            }
            check_references(db, &package.evidence)?;
            let baseline = package
                .evaluate(&contract, &Appraisal::default())
                .map_err(failure)?;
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
                Appraisal { features, reconsideration: None }
            };
            fn round3(v: f64) -> f64 {
                let r = (v * 1000.0).round() / 1000.0;
                if r == 0.0 { 0.0 } else { r }
            }
            fn hidden_pre_activations(
                package: &ModelPackage,
                contract: &FeatureContract,
                appraisal: &Appraisal,
            ) -> Vec<f64> {
                let mut input_vec = Vec::with_capacity(contract.inputs.len() * 2);
                for axis in &contract.inputs {
                    match appraisal.features.get(&axis.id).and_then(|f| f.value) {
                        Some(value) => {
                            input_vec.extend([if value == 0.0 { 0.0 } else { value }, 1.0]);
                        }
                        None => input_vec.extend([0.0, 0.0]),
                    }
                }
                let mut sums = vec![0.0_f64; package.hidden_units];
                for p in &package.parameters {
                    match p.tensor {
                        crate::persona_model::Tensor::Hidden => {
                            if let (Some(slot), Some(&x)) =
                                (sums.get_mut(p.row), input_vec.get(p.column))
                            {
                                *slot += p.value * x;
                            }
                        }
                        crate::persona_model::Tensor::HiddenBias => {
                            if let Some(slot) = sums.get_mut(p.row) {
                                *slot += p.value;
                            }
                        }
                        _ => {}
                    }
                }
                sums.into_iter().map(round3).collect()
            }
            let diagnostic_cases: &[(&str, &[(&str, f64)])] = &[
                ("high_ambiguity_high_consequence", &[("ambiguity", 0.8), ("consequence", 0.8), ("uncertainty", 0.6), ("reversibility", -0.5), ("arousal", 0.4)]),
                ("peer_collaboration_opportunity", &[("peer_relevance", 0.8), ("social_opportunity", 0.7), ("integration_gap", 0.6), ("valence", 0.4)]),
                ("criticism_and_conflict", &[("evidence_conflict", 0.8), ("criticism", 0.7), ("consequence", 0.5), ("valence", -0.5), ("dominance", 0.3)]),
                ("stalled_repetition", &[("repetition", 0.8), ("progress", -0.6), ("feasible_work", 0.6), ("arousal", -0.3)]),
                ("calm_clear_routine", &[("ambiguity", -0.7), ("uncertainty", -0.7), ("urgency", -0.6), ("reversibility", 0.7), ("progress", 0.6), ("valence", 0.3), ("arousal", -0.4), ("dominance", 0.4)]),
                ("moderate_novel_obligation", &[("novelty", 0.45), ("obligation_gap", 0.45), ("urgency", 0.4), ("ambiguity", 0.35), ("uncertainty", 0.35), ("consequence", 0.4), ("reversibility", -0.25), ("feasible_work", 0.45), ("integration_gap", 0.4), ("peer_relevance", 0.35), ("social_opportunity", 0.25), ("progress", 0.15), ("repetition", -0.5), ("evidence_conflict", -0.4), ("criticism", -0.5), ("valence", 0.2), ("arousal", 0.3), ("dominance", 0.2)]),
                ("moderate_friction_and_strain", &[("uncertainty", 0.35), ("ambiguity", 0.4), ("novelty", -0.3), ("evidence_conflict", 0.4), ("consequence", 0.4), ("reversibility", -0.3), ("urgency", 0.35), ("peer_relevance", 0.35), ("obligation_gap", 0.4), ("feasible_work", 0.35), ("progress", -0.35), ("repetition", 0.4), ("integration_gap", 0.35), ("social_opportunity", -0.25), ("criticism", 0.35), ("valence", -0.35), ("arousal", 0.35), ("dominance", -0.35)]),
                ("uncharted_frontier", &[("novelty", 0.80), ("uncertainty", 0.75), ("ambiguity", 0.55), ("feasible_work", 0.75), ("obligation_gap", 0.55), ("repetition", -0.50), ("valence", 0.45), ("arousal", 0.45), ("dominance", 0.55)]),
                ("unsolved_after_partial_setback", &[("uncertainty", 0.55), ("novelty", 0.40), ("feasible_work", 0.60), ("obligation_gap", 0.65), ("progress", -0.35), ("repetition", 0.35), ("evidence_conflict", 0.45), ("dominance", 0.30)]),
                ("post_partial_room_conformity", &[("uncertainty", 0.55), ("novelty", 0.35), ("progress", 0.25), ("peer_relevance", 0.65), ("integration_gap", 0.40), ("obligation_gap", 0.30), ("feasible_work", 0.40), ("repetition", -0.25), ("evidence_conflict", 0.40)]),
            ];
            let mut diagnostic_probes = serde_json::Map::new();
            let mut max_saturated_axes = 0usize;
            let mut max_probe_shift = 0.0_f64;
            let mut fired_hidden = BTreeSet::new();
            for (idx, &act) in baseline.hidden.iter().enumerate() {
                if act > 0.0 {
                    fired_hidden.insert(idx);
                }
            }
            for (name, pairs) in diagnostic_cases {
                let probe = make_probe(pairs);
                let ev = package.evaluate(&contract, &probe).map_err(failure)?;
                for (idx, &act) in ev.hidden.iter().enumerate() {
                    if act > 0.0 {
                        fired_hidden.insert(idx);
                    }
                }
                let sat = ev.outputs.values().filter(|o| o.value.abs() >= 0.90).count();
                max_saturated_axes = max_saturated_axes.max(sat);
                for (axis, out) in &ev.outputs {
                    if let Some(base_out) = baseline.outputs.get(axis) {
                        max_probe_shift = max_probe_shift.max((out.value - base_out.value).abs());
                    }
                }
                let rounded: BTreeMap<String, f64> = ev
                    .outputs
                    .iter()
                    .map(|(k, o)| (k.clone(), round3(o.value)))
                    .collect();
                let hidden_activations: Vec<f64> =
                    ev.hidden.iter().map(|&v| round3(v)).collect();
                let pre_activations = hidden_pre_activations(&package, &contract, &probe);
                let probe_inputs: BTreeMap<String, f64> = pairs
                    .iter()
                    .map(|&(axis, val)| (axis.to_owned(), val))
                    .collect();
                diagnostic_probes.insert(
                    (*name).to_owned(),
                    json!({
                        "inputs": probe_inputs,
                        "outputs": rounded,
                        "hidden_activations": hidden_activations,
                        "hidden_pre_activations": pre_activations,
                    }),
                );
            }
            let connections = package.appraisal_connections(&contract).map_err(failure)?;
            let vad_connected: Vec<&str> = ["valence", "arousal", "dominance"]
                .into_iter()
                .filter(|axis| connections.get(*axis).is_some_and(|s| !s.is_empty()))
                .collect();
            let pos_biases = package.parameters.iter().filter(|p| p.tensor == crate::persona_model::Tensor::Bias && p.value > 0.0).count();
            let neg_biases = package.parameters.iter().filter(|p| p.tensor == crate::persona_model::Tensor::Bias && p.value < 0.0).count();
            let pos_direct = package.parameters.iter().filter(|p| p.tensor == crate::persona_model::Tensor::Direct && p.value > 0.0).count();
            let neg_direct = package.parameters.iter().filter(|p| p.tensor == crate::persona_model::Tensor::Direct && p.value < 0.0).count();
            let hidden_with_inputs: BTreeSet<usize> = package
                .parameters
                .iter()
                .filter(|p| p.tensor == crate::persona_model::Tensor::Hidden && p.value != 0.0)
                .map(|p| p.row)
                .collect();
            let active_hidden_units = package
                .parameters
                .iter()
                .filter(|p| p.tensor == crate::persona_model::Tensor::Output && p.value != 0.0 && hidden_with_inputs.contains(&p.column))
                .map(|p| p.column)
                .collect::<BTreeSet<_>>()
                .len();
            let dead_hidden_units: Vec<usize> = (0..package.hidden_units)
                .filter(|idx| !fired_hidden.contains(idx))
                .collect();
            let responsive_output_rows: BTreeSet<usize> = package
                .parameters
                .iter()
                .filter_map(|p| match p.tensor {
                    crate::persona_model::Tensor::Direct if p.value != 0.0 => Some(p.row),
                    crate::persona_model::Tensor::Output
                        if p.value != 0.0
                            && hidden_with_inputs.contains(&p.column)
                            && fired_hidden.contains(&p.column) =>
                    {
                        Some(p.row)
                    }
                    _ => None,
                })
                .collect();
            let unresponsive_output_axes: Vec<&str> = contract
                .outputs
                .iter()
                .enumerate()
                .filter(|(idx, _)| !responsive_output_rows.contains(idx))
                .map(|(_, axis)| axis.id.as_str())
                .collect();
            let base_sat = baseline.outputs.values().filter(|o| o.value.abs() >= 0.90).count();
            let baseline_spread = if baseline.outputs.is_empty() {
                0.0
            } else {
                let mut min_v = f64::INFINITY;
                let mut max_v = f64::NEG_INFINITY;
                for out in baseline.outputs.values() {
                    min_v = min_v.min(out.value);
                    max_v = max_v.max(out.value);
                }
                ((max_v - min_v) * 1000.0).round() / 1000.0
            };
            let max_probe_shift_rounded = (max_probe_shift * 1000.0).round() / 1000.0;
            let diagnostics = json!({
                "hidden_units": package.hidden_units,
                "active_hidden_units": active_hidden_units,
                "hidden_units_fired_in_probes": fired_hidden.len(),
                "dead_hidden_units": dead_hidden_units,
                "unresponsive_output_axes": unresponsive_output_axes,
                "parameter_count": package.parameters.len(),
                "positive_biases": pos_biases,
                "negative_biases": neg_biases,
                "positive_direct_weights": pos_direct,
                "negative_direct_weights": neg_direct,
                "vad_connected_inputs": vad_connected,
                "baseline_spread": baseline_spread,
                "baseline_axes_at_or_above_0_9": base_sat,
                "max_probe_axes_at_or_above_0_9": max_saturated_axes,
                "max_probe_shift_from_baseline": max_probe_shift_rounded,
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
        "persona.evaluate" => {
            let x: EvaluateModel = decode(input)?;
            evaluate_appraisal(db, snapshot, persona, part, &x.appraisal)
        }
        "persona.patch" => {
            let x: PatchModel = decode(input)?;
            if x.patch.evidence.is_empty() {
                return Err(failure(
                    "parameter revision requires at least one exact reference in evidence",
                ));
            }
            check_references(db, &x.patch.evidence)?;
            if let Some(question)=&x.development {
                let dev_record = super::development::owned(db,actor,question)?;
                if !super::development::observed(snapshot,question)
                    && !super::development::observed_development_input(db, snapshot, question, &dev_record.body)?
                    && !store::written_by(db, &dev_record, call)? {
                    return Err(failure("Read your current development question before proposing the patch"));
                }
            } else if snapshot.development_version>0 {
                return Err(failure("Link a parameter revision to your exact development question"));
            }
            let old = context::model(db, persona)?;
            let new = old.patch(&contract, &x.patch).map_err(failure)?;
            let mut probes = Vec::new();
            for appraisal in x.probes {
                check_appraisal(db, &appraisal)?;
                let before = old.evaluate(&contract, &appraisal).map_err(failure)?;
                let after = new.evaluate(&contract, &appraisal).map_err(failure)?;
                let changed: Vec<_> = before.outputs.iter().filter(|(name, output)| output.value != after.outputs[*name].value)
                    .map(|(name, _)| name).collect();
                probes.push(json!({"before":before,"after":after,"changed_outputs_on_this_appraisal":changed}));
            }
            candidate(db, actor, call, new, json!(probes), x.development.as_deref())
        }
        "peer.respond" => {
            let x: tools::Respond = decode(input)?;
            if part.accepted || part.declined || x.reason.trim().is_empty() {
                return Err(failure("invitation already answered or missing reason"));
            }
            if x.accept && x.commitment.trim().is_empty() {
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
            check_references(db, &x.references)?;
            if x.to == "*" {
                if let Some(reply_text) = decision_reply.filter(|t| !t.trim().is_empty()) {
                    if texts_substantially_duplicate(&x.text, reply_text) {
                        return Err(failure(
                            "Do not duplicate your user-facing reply via peer.message to '*'. peer.message to '*' is peer-only (does not reach the user) and wakes waiting peers.",
                        ));
                    }
                }
                if x.references.iter().any(|r| r.starts_with("relationship:")) {
                    return Err(failure("Relationship notes are private to a named counterpart and cannot be attached to a room broadcast (to=\"*\")"));
                }
                if x.reply_to.is_some() {
                    return Err(failure("Room broadcasts (to=\"*\") cannot set reply_to; omit reply_to or address a specific peer"));
                }
                let others = store::list(db, "participation")?.into_iter().any(|r| {
                    r.body["work"] == *work
                        && r.body["persona"] != *actor
                        && r.body["declined"] != true
                        && r.body["departure"].is_null()
                        && r.body["closed_by_activity"].is_null()
                });
                if !others {
                    return Err(failure("Room broadcast (to=\"*\") requires at least one other invited or accepted participant in this activity"));
                }
                check_duplicate_peer_message(db, work, actor, "*", &x)?;
                let event = store::event(db, work, actor, "*", "message", &x, Some(call))?;
                let mut receipt = json!({"event":event,"broadcast":true,"delivered_to_room":true,"read_or_accepted":false});
                if let Some(cue) = super::peer_timing::before_send(db, work, actor, "*",
                    snapshot.observation_through, snapshot.cursor, event)?.and_then(|w| w.cue()) {
                    receipt["from_peers_after_your_input"] = cue;
                }
                return Ok(receipt);
            }
            let origin = super::activity_requests::origin(db, work)?;
            let requester = origin.as_ref().filter(|o| o.requester == x.to);
            if x.to == *actor && requester.is_none() {
                return Err(failure("peer.message cannot be addressed to yourself; address another participant, \"user\", or \"*\""));
            }
            for reference in x.references.iter().filter(|r|r.starts_with("relationship:")) {
                super::relationships::attachment(db,actor,&x.to,reference)?;
            }
            if x.to != "user" && requester.is_none() {
                store::required(db, "participation", &format!("{work}/{}", x.to))?;
            }
            if let Some(parent) = &x.reply_to {
                check_observed_reply(db,snapshot,&x.to,parent)?;
            }
            check_duplicate_peer_message(db, work, actor, &x.to, &x)?;
            let event = store::event(db, work, actor, &x.to, "message", &x, Some(call))?;
            let notice = requester.map(|o| super::activity_requests::return_to_parent(
                db, snapshot, o, event, "request_reply", &serde_json::to_value(&x)?,
            )).transpose()?;
            let mut receipt = json!({"event":event,"returned_to_requester":notice,"delivered_to_inbox":true,"read_or_accepted":false});
            if let Some(cue) = super::peer_timing::before_send(db, work, actor, &x.to,
                snapshot.observation_through, snapshot.cursor, event)?.and_then(|w| w.cue()) {
                receipt["from_recipient_after_your_input"] = cue;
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
            let mut q = db.prepare("SELECT id, MAX(rowid) FROM versions WHERE kind='outcome' GROUP BY id")?;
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
            let mut q = db.prepare("SELECT id, MAX(rowid) FROM versions WHERE kind='delivery' GROUP BY id")?;
            for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (did, rowid) = row?;
                order.insert(did, rowid);
            }
            let reviews = store::delivery_reviews(db)?;
            let peer_reviews = store::delivery_package_reviews(db)?;
            let mandates = store::delivery_mandates(db, Some(work))?;
            let mut records: Vec<_> = store::list(db, "delivery")?.into_iter().filter(|r| r.body["work"] == *work).collect();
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
                    hits.push(json!({
                        "reference": handle,
                        "owner": r.body["owner"],
                        "title": r.body["title"],
                        "scope": r.body["scope"],
                        "review": reviews.get(&handle),
                        "peer_reviews": peer_reviews.get(&handle).cloned().unwrap_or_else(|| json!({"total": 0, "supported": 0, "concern": 0, "inconclusive": 0})),
                        "remaining": r.body["remaining"],
                        "mandate": mandates.get(&handle),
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
                "scope": "Deliveries in this activity, newest first. Read an exact delivery handle with asset.read for full artifacts and evidence."
            }))
        }
        "human.requests" => super::human_requests::register::list(db, &snapshot.work, decode(input)?),
        "human.request" => super::human_requests::create(db,snapshot,decode(input)?),
        "human.issue_packet" => super::human_requests::issue_packet(db,snapshot,decode(input)?),
        "human.withdraw" => super::human_requests::withdraw(db,snapshot,decode(input)?),
        "result.review" => super::package_review::publish(db,work,actor,super::package_review::Publisher::Persona(call),&decode(input)?),
        "result.reviews" => super::package_review::lookup_for(db,Some(work),Some(snapshot),&decode(input)?),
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
            check_delivery_evidence(db, &x.evidence)?;
            x.validate_dispatches()?;
            super::human_requests::files(db, &x.artifacts)?;
            check_shared_evidence(db,Some(actor),&x.review_inputs)?;
            if !x.reviews.is_empty() {
                let mandate=snapshot.data["work"]["reference"].as_str().ok_or_else(||failure("Missing delivery mandate"))?;
                super::package_review::check_reliance(db,&x.artifacts,mandate,&x.review_inputs,&x.reviews,call)?;
            }
            let body = delivery_body(&x, snapshot)?;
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
            Ok(json!({"reference":r.handle(),"returned_to_requester":notice,"user_accepted":false}))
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
        _ => Err(failure("not an internal tool")),
    }
}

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
        let departure=member.departure.take();
        let closure=member.closed_by_activity.take();
        member.accepted=false;
        member.declined=false;
        member.last_evaluation=None;
        member.appraisal_use=None;
        member.pending_resume=None;
        member.peer_request_cursors.clear();
        member.continuation=Continuation::Ready{purpose:"Consider the new invitation".into()};
        (member,existing.reference.revision,Some(existing.reference.handle()),departure,closure)
    } else {
        let cursor=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
        let member=Participation {persona:actor.into(),work:work.into(),accepted:false,declined:false,departure:None,closed_by_activity:None,
            continuation:Continuation::Ready{purpose:"Consider the invitation and initialize my character if needed".into()},
            peer_request_cursors:BTreeMap::new(),pending_resume:None,cursor,turn:0,context:vec![],tools:vec![],last_judgment:None,last_evaluation:None,appraisal_use:None};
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

fn switch_model(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &mut Persona,
    part: &mut Participation,
    next: &NextModel,
) -> Result<()> {
    let replacement = match next {
        NextModel::Preserve => return Ok(()),
        NextModel::Activate {
            candidate,
            current_development,
            follow_up,
            expected_model,
            reason,
        } => {
            if expected_model != &persona.model || reason.trim().is_empty() {
                return Err(failure("Activation needs the exact current model and a reason"));
            }
            let candidate_input=super::character::observed_input(db,snapshot,candidate,"candidate")?
                .ok_or_else(||failure(format!("Read or select {candidate} in a preceding decision so its full record reaches you before activation")))?;
            let record = super::revision_uses::issued_candidate(db, &persona.id, candidate)?;
            if record.reference.kind != "candidate"
                || record.body["owner"] != persona.id
                || record.body["predecessor"] != json!(persona.model)
            {
                return Err(failure("candidate owner or predecessor mismatch"));
            }
            let mut assessment = None;
            let mut verify_err: Option<String> = None;
            if persona.model.is_some() {
                if snapshot.development_version > 0
                    && follow_up.as_deref().is_none_or(|s| s.trim().is_empty())
                {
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
            if let Some(question)=record.body["development"].as_str() {
                let origin=store::exact(db,question)?;
                let mut current=store::required(db,"development",&origin.reference.id)?;
                if origin.reference.kind!="development" || current.body["owner"]!=persona.id {
                    return Err(failure("The proposal and development question must belong to this persona"));
                }
                if current_development.as_ref().is_some_and(|r|r!=&current.reference.handle()) ||
                    (origin.reference!=current.reference && (current_development.as_deref()!=Some(current.reference.handle().as_str())
                    || (!super::development::observed(snapshot,&current.reference.handle())
                        && super::character::observed_input(db,snapshot,&current.reference.handle(),"development")?.is_none()))) {
                    return Err(failure("Read the updated development question and supply its latest handle in current_development when activating"));
                }
                current.body["adoptions"].as_array_mut().ok_or_else(||failure("Invalid development history"))?.push(
                    json!({"candidate":candidate,"origin":question,"reviewed_question":current.reference.handle(),"decision":snapshot.invocation,
                        "work":snapshot.work,"model":record.body["model"],"candidate_input":candidate_input,
                        "assessment":assessment.as_ref().map(|s|&s["reference"]),"assessment_input":assessment,
                        "epoch":persona.epoch.checked_add(1).ok_or_else(||failure("epoch overflow"))?,
                        "reason":reason,"follow_up":follow_up}));
                store::write(db,"development",&current.reference.id,current.reference.revision,&current.body,Some(&snapshot.invocation))?;
            }
            record.body["model"]
                .as_str()
                .ok_or_else(|| failure("candidate has no model"))?
                .to_owned()
        }
        NextModel::Rollback {
            model,
            expected_model,
            reason,
            evidence,
        } => {
            if persona.model.as_deref() != Some(expected_model) || reason.trim().is_empty() {
                return Err(failure("rollback requires exact current model and reason"));
            }
            check_references(db, evidence)?;
            if snapshot.development_version>=2 && !evidence.iter().any(|r|r.starts_with("experience:") && super::development::observed(snapshot,r)) {
                return Err(failure("Rollback requires at least one supplied experience: reference in evidence"));
            }
            let mut ancestor = context::model(db, persona)?.predecessor;
            let mut found = false;
            while let Some(digest) = ancestor {
                if &digest == model {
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
            let new_epoch = persona
                .epoch
                .checked_add(1)
                .ok_or_else(|| failure("epoch overflow"))?;
            for mut question in store::list(db, "development")? {
                if question.body["owner"] != persona.id {
                    continue;
                }
                let mut changed = false;
                if question.body["adoptions"].as_array().is_some_and(|rows| {
                    rows.iter()
                        .any(|a| a["model"] == *expected_model && a["epoch"] == persona.epoch)
                }) {
                    if !question.body["rollbacks"].is_array() {
                        question.body["rollbacks"] = json!([]);
                    }
                    question.body["rollbacks"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"decision":snapshot.invocation,
                            "from":expected_model,"to":model,"work":snapshot.work,"reason":reason,"evidence":evidence}));
                    changed = true;
                }
                if let Some(prev) = question.body["adoptions"]
                    .as_array()
                    .and_then(|rows| rows.iter().rev().find(|a| a["model"] == *model))
                    .cloned()
                {
                    if let Some(adoptions) = question.body["adoptions"].as_array_mut() {
                        adoptions.push(json!({
                            "candidate": prev["candidate"],
                            "origin": prev["origin"],
                            "reviewed_question": question.reference.handle(),
                            "decision": snapshot.invocation,
                            "work": snapshot.work,
                            "model": model,
                            "epoch": new_epoch,
                            "restored_from_epoch": prev["epoch"],
                            "kind": "rollback_restore",
                            "reason": reason,
                        }));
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
            model.clone()
        }
    };
    let package: ModelPackage = store::object(db, &replacement)?;
    package
        .validate(&FeatureContract::standard())
        .map_err(failure)?;
    if package.persona != persona.id {
        return Err(failure("replacement model belongs to another persona"));
    }
    let contract = FeatureContract::standard();
    let numerical = package.numerical_digest(&contract).map_err(failure)?;
    let previous_package = persona.model.clone();
    let prior_numerical = previous_package.as_deref().map(|prior| {
        store::object::<ModelPackage>(db, prior)?.numerical_digest(&contract).map_err(failure)
    }).transpose()?;
    persona.model = Some(replacement);
    persona.epoch = persona
        .epoch
        .checked_add(1)
        .ok_or_else(|| failure("epoch overflow"))?;
    persona.lifecycle = "active".into();
    // The model belongs to the identity, not one task. Every cached appraisal
    // contains outputs from its former weights, including on stopped tasks.
    // Invalidate those pointers in this same activation transaction while
    // retaining their immutable evidence and each task's continuation.
    let mut invalidated = Vec::new();
    part.appraisal_use = None;
    if let Some(reference) = part.last_evaluation.take() {
        invalidated.push(json!({"work":part.work,"evaluation":reference}));
    }
    for record in store::list(db, "participation")? {
        if record.body["persona"] != persona.id || record.body["work"] == snapshot.work {
            continue;
        }
        let mut other: Participation = decode(&record.body)?;
        let had_use = other.appraisal_use.take().is_some();
        let invalidated_eval = other.last_evaluation.take();
        if had_use || invalidated_eval.is_some() {
            store::write(
                db,
                "participation",
                &record.reference.id,
                record.reference.revision,
                &other,
                Some(&snapshot.invocation),
            )?;
            if let Some(reference) = invalidated_eval {
                invalidated.push(json!({"work":other.work,"evaluation":reference}));
            }
        }
    }
    store::event(
        db,
        &snapshot.work,
        &snapshot.actor,
        &snapshot.actor,
        "model_changed",
        &json!({"choice":next,"previous_package":previous_package,"prior_numerical":prior_numerical,"numerical":numerical,"numerical_change":prior_numerical.as_ref().map(|n|n!=&numerical),"epoch":persona.epoch,"model":persona.model,"invalidated_contextual_evaluations":invalidated}),
        Some(&snapshot.invocation),
    )?;
    Ok(())
}

fn parse_stance_axis<'a>(raw: &str, contract: &'a FeatureContract) -> Option<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .trim_start_matches(|c: char| matches!(c, '↑' | '↓' | '+' | '-' | '•' | '*' | ' '))
        .trim();
    let lower = stripped.to_ascii_lowercase();
    let first_token = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    if matches!(lower.as_str(), "none" | "n/a" | "na" | "null" | "nil")
        || matches!(first_token, "none" | "na" | "null" | "nil" | "no")
        || lower.starts_with("n/a")
    {
        return None;
    }
    if let Some(axis) = contract.outputs.iter().find(|a| a.id == first_token) {
        return Some(axis.id.as_str());
    }
    let mut matched: Option<&'a str> = None;
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if let Some(axis) = contract.outputs.iter().find(|a| a.id == token) {
            match matched {
                None => matched = Some(axis.id.as_str()),
                Some(prev) if prev == axis.id.as_str() => {}
                Some(_) => return None,
            }
        }
    }
    matched
}

fn is_boilerplate_effect(text: &str) -> bool {
    !text.chars().any(char::is_alphanumeric)
}

const MAX_LEADING_DRIVES: usize = 4;
const MAX_RESTRAINED_AXES: usize = 6;
const MEANINGFUL_SHIFT: f64 = 0.03;
const STRONG_DRIVE_THRESHOLD: f64 = 0.65;

pub(crate) struct CharacterStancePolicy<'a> {
    values: BTreeMap<&'a str, f64>,
    highest: f64,
    mean: f64,
    nth_high: f64,
    third_low: f64,
    dominant_poles: BTreeSet<&'a str>,
    restrained_poles: BTreeSet<&'a str>,
    situational: BTreeMap<&'a str, f64>,
    recent: BTreeMap<&'a str, f64>,
    strong_drives: Vec<(&'a str, f64)>,
}

impl<'a> CharacterStancePolicy<'a> {
    pub(crate) fn from_snapshot(snapshot: &'a Snapshot) -> Option<Self> {
        fn pole_axes<'s>(state: &'s Value, key: &str) -> BTreeSet<&'s str> {
            state
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("axis").and_then(Value::as_str))
                .collect()
        }

        fn shift_deltas<'s>(state: &'s Value, key: &str) -> BTreeMap<&'s str, f64> {
            state
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let axis = item.get("axis").and_then(Value::as_str)?;
                    let delta = item.get("delta").and_then(Value::as_f64)?;
                    Some((axis, delta))
                })
                .collect()
        }

        let state = snapshot
            .data
            .get("character_state")
            .filter(|v| v.is_object())?;
        let inclinations = state.get("inclinations").and_then(Value::as_object)?;
        let values: BTreeMap<&'a str, f64> = inclinations
            .iter()
            .filter_map(|(k, v)| v.as_f64().map(|n| (k.as_str(), n)))
            .collect();
        if values.is_empty() {
            return None;
        }
        let mut sorted_desc: Vec<f64> = values.values().copied().collect();
        sorted_desc.sort_by(|a, b| b.total_cmp(a));
        let highest = sorted_desc[0];
        let lowest = sorted_desc[sorted_desc.len() - 1];
        let mean = sorted_desc.iter().sum::<f64>() / sorted_desc.len() as f64;
        // Relative-rank escapes: a persona whose whole profile sits low may still
        // lead with its strongest axes (as many as it may list), and one whose
        // whole profile sits high may still be restrained by its weakest ones.
        let nth_high = sorted_desc
            .get(MAX_LEADING_DRIVES - 1)
            .copied()
            .unwrap_or(lowest);
        let third_low = sorted_desc
            .len()
            .checked_sub(3)
            .and_then(|idx| sorted_desc.get(idx).copied())
            .unwrap_or(highest);
        let dominant_poles = pole_axes(state, "dominant_poles");
        let restrained_poles = pole_axes(state, "restrained_poles");
        let situational = shift_deltas(state, "situational_shifts");
        let recent = shift_deltas(state, "recent_shifts");
        let strong_drives = if snapshot.development_version >= 20 {
            let mut strong: Vec<(&'a str, f64)> = values
                .iter()
                .filter(|(_, &val)| val >= STRONG_DRIVE_THRESHOLD)
                .map(|(&axis, &val)| (axis, val))
                .collect();
            strong.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            strong
        } else {
            Vec::new()
        };
        Some(Self {
            values,
            highest,
            mean,
            nth_high,
            third_low,
            dominant_poles,
            restrained_poles,
            situational,
            recent,
            strong_drives,
        })
    }

    fn shifted_up(&self, axis: &str) -> bool {
        // Matches the |delta| >= 0.03 band at which projection surfaces recent_shifts;
        // tanh compression keeps meaningful situational movement small.
        self.situational
            .get(axis)
            .is_some_and(|&d| d >= MEANINGFUL_SHIFT)
            || self.recent.get(axis).is_some_and(|&d| d >= MEANINGFUL_SHIFT)
    }

    fn shifted_down(&self, axis: &str) -> bool {
        self.situational
            .get(axis)
            .is_some_and(|&d| d <= -MEANINGFUL_SHIFT)
            || self
                .recent
                .get(axis)
                .is_some_and(|&d| d <= -MEANINGFUL_SHIFT)
    }

    pub(crate) fn validate_leading_axis(&self, axis: &str) -> Result<()> {
        let Some(&val) = self.values.get(axis) else {
            return Ok(());
        };
        // An upward shift excuses a restrained axis only while it is no
        // longer deeply restrained relative to genuine positive drives.
        let excused_by_shift = self.shifted_up(axis) && !(val <= -0.50 && self.highest >= 0.20);
        let is_relative_high = val >= self.nth_high - 1e-9;
        if val < 0.0 && self.restrained_poles.contains(axis) && !excused_by_shift {
            return Err(failure(format!(
                "character_stance.leading_drives names '{axis}' ({val:+.2}), which is one of your restrained_poles in character_state without a meaningful upward shift; cite dominant or positively shifted axes instead"
            )));
        }
        if val <= -0.20 && !is_relative_high && !excused_by_shift {
            return Err(failure(format!(
                "character_stance.leading_drives names '{axis}' ({val:+.2}), which is currently restrained in character_state without a meaningful positive shift; cite active leading or positively shifted axes instead"
            )));
        }
        Ok(())
    }

    pub(crate) fn validate_restrained_axis(&self, axis: &str) -> Result<()> {
        let Some(&val) = self.values.get(axis) else {
            return Ok(());
        };
        let down = self.shifted_down(axis);
        if self.dominant_poles.contains(axis) && !down {
            return Err(failure(format!(
                "character_stance.restrained_axes names '{axis}' ({val:+.2}), which is one of your dominant_poles in character_state without a downward shift; cite low/restrained or downward-shifted axes instead (or [])"
            )));
        }
        let is_relative_low = self.restrained_poles.contains(axis)
            || (val <= self.third_low + 1e-9 && self.highest - val >= 0.15)
            || (val <= self.mean - 0.15
                && self.highest - val >= 0.30
                && !self.dominant_poles.contains(axis));
        if val >= 0.45 && !is_relative_low && !down {
            return Err(failure(format!(
                "character_stance.restrained_axes names '{axis}' ({val:+.2}), which is currently a dominant positive drive in character_state without a downward shift; cite low/restrained or downward-shifted axes instead (or [])"
            )));
        }
        Ok(())
    }

    pub(crate) fn validate_strong_drives(&self, leading: &BTreeSet<&str>) -> Result<()> {
        if !self.strong_drives.is_empty()
            && !self
                .strong_drives
                .iter()
                .any(|&(axis, _)| leading.contains(axis))
        {
            let top_list = self
                .strong_drives
                .iter()
                .take(MAX_LEADING_DRIVES)
                .map(|(axis, val)| format!("{axis} ({val:+.2})"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(failure(format!(
                "character_stance.leading_drives omits all of your strongest active drives in character_state ({top_list}); include at least one active drive >= +0.65 in leading_drives"
            )));
        }
        Ok(())
    }

    pub(crate) fn legal_axes(&self, contract: &FeatureContract) -> (Vec<String>, Vec<String>) {
        let mut leading_scored: Vec<(&str, f64)> = Vec::new();
        let mut restrained_scored: Vec<(&str, f64)> = Vec::new();
        for axis_def in &contract.outputs {
            let axis = axis_def.id.as_str();
            let Some(&val) = self.values.get(axis) else {
                continue;
            };
            if self.validate_leading_axis(axis).is_ok() {
                leading_scored.push((axis, val));
            }
            if self.validate_restrained_axis(axis).is_ok() {
                restrained_scored.push((axis, val));
            }
        }
        // Under development_version >= 20, at least one strong drive (>= +0.65)
        // must appear in leading_drives. Restrict legal_leading_axes to strong
        // drives when any exist so local-LLM constrained decoding cannot omit them.
        if !self.strong_drives.is_empty() {
            let strong_leading: Vec<(&str, f64)> = leading_scored
                .iter()
                .copied()
                .filter(|&(axis, _)| self.strong_drives.iter().any(|&(s, _)| s == axis))
                .collect();
            if !strong_leading.is_empty() {
                leading_scored = strong_leading;
            }
        }
        leading_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        restrained_scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        let legal_leading_axes = leading_scored
            .into_iter()
            .map(|(axis, _)| axis.to_owned())
            .collect();
        let legal_restrained_axes = restrained_scored
            .into_iter()
            .map(|(axis, _)| axis.to_owned())
            .collect();
        (legal_leading_axes, legal_restrained_axes)
    }
}

fn validate_character_stance(
    snapshot: &Snapshot,
    decision: &DecisionV4,
    stance: &CharacterStance,
) -> Result<()> {
    let contract = FeatureContract::standard();
    if stance.leading_drives.is_empty() || stance.leading_drives.len() > MAX_LEADING_DRIVES {
        return Err(failure(
            "character_stance.leading_drives must list 1 to 4 distinct output inclination axes from character_state",
        ));
    }
    if stance.restrained_axes.len() > MAX_RESTRAINED_AXES {
        return Err(failure(
            "character_stance.restrained_axes must list at most 6 distinct output inclination axes from character_state (use [] if none apply)",
        ));
    }
    let mut leading = BTreeSet::new();
    for raw in &stance.leading_drives {
        let Some(axis) = parse_stance_axis(raw, &contract) else {
            return Err(failure(format!(
                "character_stance.leading_drives entry {raw:?} does not name a valid output inclination axis from character_state.inclinations"
            )));
        };
        if !leading.insert(axis) {
            return Err(failure(format!(
                "character_stance.leading_drives repeats axis '{axis}'; list each driving axis once"
            )));
        }
    }
    let mut restrained = BTreeSet::new();
    for raw in &stance.restrained_axes {
        let Some(axis) = parse_stance_axis(raw, &contract) else {
            return Err(failure(format!(
                "character_stance.restrained_axes entry {raw:?} does not name a valid output inclination axis from character_state.inclinations (use [] if no axes are restrained)"
            )));
        };
        if leading.contains(axis) {
            return Err(failure(format!(
                "character_stance cannot list '{axis}' in both leading_drives and restrained_axes on the same turn"
            )));
        }
        if !restrained.insert(axis) {
            return Err(failure(format!(
                "character_stance.restrained_axes repeats axis '{axis}'; list each restrained axis once"
            )));
        }
    }
    let effect = stance.discretionary_effect.trim();
    if is_boilerplate_effect(effect) {
        return Err(failure(
            "character_stance.discretionary_effect must be a concrete sentence naming how your active drives and restraints shape this turn's discretionary actions or communication (not blank or boilerplate)",
        ));
    }
    let effect_lower = effect.to_ascii_lowercase();
    if effect_lower == decision.work.reason.trim().to_ascii_lowercase() {
        return Err(failure(
            "character_stance.discretionary_effect must explain how your character shapes this turn's discretionary choices rather than repeating work.reason verbatim",
        ));
    }
    if stance
        .leading_drives
        .iter()
        .chain(&stance.restrained_axes)
        .any(|item| item.trim().to_ascii_lowercase() == effect_lower)
    {
        return Err(failure(
            "character_stance.discretionary_effect must describe the concrete discretionary effect on this turn rather than merely repeating an axis label",
        ));
    }
    if let Some(policy) = CharacterStancePolicy::from_snapshot(snapshot) {
        for &axis in &leading {
            policy.validate_leading_axis(axis)?;
        }
        for &axis in &restrained {
            policy.validate_restrained_axis(axis)?;
        }
        policy.validate_strong_drives(&leading)?;
    }
    Ok(())
}

/// Reject a wait that nothing in the runtime can end: no other participant is
/// active, the work remains unfinished, and the persona neither set its own
/// timer, woke anyone, started anything that will report back, nor waits on a
/// real open sub-activity/parent return. Checked transactionally against live
/// state so concurrent waits cannot slip past each other. This forces no
/// particular action; the persona still chooses to continue, set a timer,
/// wake a peer, or stop honestly.
fn validate_wait_can_end(
    db: &Connection,
    snapshot: &Snapshot,
    decision: &DecisionV4,
    wake_at_unix: Option<i64>,
    on_events: &[String],
) -> Result<()> {
    if wake_at_unix.is_some()
        || snapshot.data["work"]["record"]["kind"] == "social"
        || snapshot.data["participation"]["accepted"] != true
    {
        return Ok(());
    }
    // Live transactional peer liveness check (prevents concurrent-wait races and
    // cross-activity execution false positives).
    let mut waiting_peers: Vec<(String, Value)> = Vec::new();
    for record in store::list(db, "participation")? {
        if record.body["work"] != snapshot.work || record.body["persona"] == snapshot.actor {
            continue;
        }
        let p: Participation = decode(&record.body)?;
        if p.declined || p.departure.is_some() || p.closed_by_activity.is_some() {
            continue;
        }
        if store::stopped(db, &snapshot.work, &p.persona)?.is_some() {
            continue;
        }
        let peer_has_inference: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE actor=?1 AND work=?2 AND state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched'))",
            params![p.persona, snapshot.work],
            |r| r.get(0),
        )?;
        let peer_has_outbox: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE actor=?1 AND work=?2 AND state IN ('pending','dispatched'))",
            params![p.persona, snapshot.work],
            |r| r.get(0),
        )?;
        let peer_active = (!p.accepted && !matches!(p.continuation, Continuation::Stop { .. }))
            || p.pending_resume.is_some()
            || matches!(
                p.continuation,
                Continuation::Ready { .. } | Continuation::Wait { wake_at_unix: Some(_), .. }
            )
            || (matches!(p.continuation, Continuation::Wait { .. })
                && store::waiting_arrival(db, &p)?)
            || peer_has_inference
            || peer_has_outbox;
        if peer_active {
            return Ok(());
        }
        if !matches!(p.continuation, Continuation::Stop { .. }) {
            waiting_peers.push((p.persona, record.body["continuation"].clone()));
        }
    }
    let unfinished_outcomes = store::in_work(db, "outcome", &snapshot.work)?
        .iter()
        .any(|o| {
            let state = o.body["state"].as_str();
            let state_unfinished = !matches!(state, Some("claimed_complete" | "withdrawn"));
            let has_remaining = snapshot.development_version >= 20
                && state == Some("claimed_complete")
                && o.body["remaining"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item.as_str().map_or(true, |s| !s.trim().is_empty()))
                });
            state_unfinished || has_remaining
        });
    let has_claimed_complete_delivery: bool = if snapshot.development_version >= 20 {
        let current_work_handle = store::required(db, "work", &snapshot.work)?
            .reference
            .handle();
        let deliveries: Vec<store::Record> = store::list(db, "delivery")?
            .into_iter()
            .filter(|r| {
                r.body["work"].as_str() == Some(snapshot.work.as_str())
                    && r.body["scope"].as_str() == Some("claimed_complete")
            })
            .collect();
        if deliveries.is_empty() {
            false
        } else {
            let mandates = store::delivery_mandates(db, Some(&snapshot.work))?;
            let reviews = store::delivery_reviews(db)?;
            let mut valid = false;
            for delivery in deliveries {
                let handle = delivery.reference.handle();
                let mandate_matches = match delivery.body["mandate"].as_str() {
                    Some(m) => m == current_work_handle,
                    None => {
                        mandates
                            .get(&handle)
                            .and_then(|m| m["delivered_under"].as_str())
                            == Some(current_work_handle.as_str())
                    }
                };
                let rejected_by_operator = reviews
                    .get(&handle)
                    .and_then(|v| v["accepted"].as_bool())
                    == Some(false);
                if !mandate_matches || rejected_by_operator {
                    continue;
                }
                let delivery_seq: Option<i64> = db.query_row(
                    "SELECT MAX(e.seq) FROM events e JOIN objects o ON o.digest = e.digest
                     WHERE e.work = ?1 AND e.kind = 'delivery'
                       AND json_extract(CAST(o.bytes AS TEXT), '$.reference') = ?2",
                    params![snapshot.work, handle],
                    |r| r.get(0),
                )?;
                let followup_after_delivery: bool = if let Some(seq) = delivery_seq {
                    db.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM events
                            WHERE work = ?1
                              AND seq > ?2
                              AND kind IN ('explicit_resume', 'user_message')
                        )",
                        params![snapshot.work, seq],
                        |r| r.get(0),
                    )?
                } else {
                    let delivery_created: i64 = db.query_row(
                        "SELECT created FROM versions WHERE kind = 'delivery' AND id = ?1 AND revision = ?2",
                        params![delivery.reference.id, delivery.reference.revision],
                        |r| r.get(0),
                    )?;
                    db.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM events
                            WHERE work = ?1
                              AND created > ?2
                              AND kind IN ('explicit_resume', 'user_message')
                        )",
                        params![snapshot.work, delivery_created],
                        |r| r.get(0),
                    )?
                };
                if !followup_after_delivery {
                    valid = true;
                    break;
                }
            }
            valid
        }
    } else {
        db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM heads h JOIN objects o ON h.digest = o.digest
                WHERE h.kind = 'delivery'
                  AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
                  AND json_extract(CAST(o.bytes AS TEXT), '$.scope') = 'claimed_complete'
            )",
            [&snapshot.work],
            |r| r.get(0),
        )?
    };
    if !unfinished_outcomes && has_claimed_complete_delivery {
        return Ok(());
    }
    // First-class untimed wait on a pending human request or an unanswered
    // outgoing communication to the user.
    let has_same_turn_human_request = decision
        .operations
        .iter()
        .any(|op| op.tool == "human.request");
    let open_human_requests: Vec<store::Record> =
        store::in_work(db, "human_request", &snapshot.work)?
            .into_iter()
            .filter(|r| matches!(r.body["state"].as_str(), Some("open" | "in_progress")))
            .collect();
    let waits_on_human_request = on_events.iter().any(|e| {
        if let Some(alias) = e.strip_prefix('$') {
            decision
                .operations
                .iter()
                .any(|op| op.tool == "human.request" && op.id == alias)
        } else if let Some(rest) = e.strip_prefix("human_request:") {
            let req_id = rest.rsplit_once('@').map_or(rest, |(id, _)| id);
            open_human_requests.iter().any(|r| r.reference.id == req_id)
        } else if e == "human_request_progress" {
            has_same_turn_human_request || !open_human_requests.is_empty()
        } else {
            false
        }
    });
    if waits_on_human_request {
        return Ok(());
    }
    let waits_on_user_event = on_events.iter().any(|e| {
        matches!(
            e.as_str(),
            "user_message" | "requirements_amended" | "user_acceptance"
        )
    });
    if waits_on_user_event {
        let reply_targets_user = decision
            .reply
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
            && (super::activity_requests::origin(db, &snapshot.work)?.is_none()
                || decision.reply_to.as_deref().is_some_and(|parent| {
                    super::experience::check_reply(
                        db,
                        &snapshot.work,
                        Some(&snapshot.actor),
                        "user",
                        parent,
                    )
                    .is_ok()
                }));
        let same_turn_user_message = decision.operations.iter().any(|op| {
            op.tool == "peer.message"
                && op.input["to"].as_str() == Some("user")
                && op.input["text"]
                    .as_str()
                    .is_some_and(|t| !t.trim().is_empty())
        });
        if reply_targets_user
            || same_turn_user_message
            || has_same_turn_human_request
            || !open_human_requests.is_empty()
            || store::has_unanswered_user_communication(db, &snapshot.work, Some(&snapshot.actor))?
        {
            return Ok(());
        }
    }
    // Sub-activity / parent returns are owned by personas who will act only when
    // an open child or parent activity actually exists (or is opened right here).
    if on_events.iter().any(|e| e.starts_with("request_"))
        && (super::activity_requests::has_open_child_activity(db, &snapshot.work)?
            || decision.operations.iter().any(|op| {
                op.tool == "work.request"
                    && op.input["invitees"].as_array().is_some_and(|a| !a.is_empty())
            }))
    {
        return Ok(());
    }
    if on_events.iter().any(|e| e.starts_with("requester_"))
        && super::activity_requests::has_open_parent_activity(db, &snapshot.work)?
    {
        return Ok(());
    }
    let peer_woken_by_event = |peer_id: &str, cont: &Value, kind: &str, target: &str| {
        super::peer_wait::wait_matches_inbox_event(cont, peer_id, kind, target, true)
    };
    let peer_woken_by_pub = |cont: &Value, pub_kind: &str| {
        cont["on_peer_publication"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|watch| watch["peer"] == snapshot.actor && watch["kind"] == pub_kind)
    };
    let wakes_someone = decision.operations.iter().any(|op| {
        if tools::is_external(&op.tool) {
            return true;
        }
        match op.tool.as_str() {
            "work.request" => op.input["invitees"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "work.respond" => super::activity_requests::has_open_child_activity(db, &snapshot.work)
                .unwrap_or(false),
            "peer.invite" => op.input["persona"].as_str().is_some_and(|peer| {
                if peer == snapshot.actor
                    || store::stopped(db, &snapshot.work, peer)
                        .ok()
                        .flatten()
                        .is_some()
                {
                    return false;
                }
                if let Some((_, cont)) = waiting_peers.iter().find(|(id, _)| id.as_str() == peer) {
                    peer_woken_by_event(peer, cont, "contribution_proposal", peer)
                } else {
                    true
                }
            }),
            _ => waiting_peers.iter().any(|(peer_id, cont)| {
                let Some((kind, target, pub_kind)) =
                    super::peer_wait::op_event_for_peer(db, op, peer_id)
                else {
                    return false;
                };
                peer_woken_by_event(peer_id, cont, kind, &target)
                    || pub_kind.is_some_and(|pk| peer_woken_by_pub(cont, pk))
            }),
        }
    });
    let settlement_prefix = format!("participation:{}/{}@", snapshot.work, snapshot.actor);
    let wakes_settled_watcher = decision
        .operations
        .iter()
        .any(super::peer_wait::is_mutating_or_peer_visible_op)
        && waiting_peers.iter().any(|(_, cont)| {
            cont["on_peer_settled"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|basis| {
                    basis
                        .strip_prefix(&settlement_prefix)
                        .and_then(|rev| rev.parse::<i64>().ok())
                        .is_some_and(|rev| rev > 0 && rev <= snapshot.participation_revision)
                })
        });
    if wakes_someone || wakes_settled_watcher {
        return Ok(());
    }
    let has_work_job = store::job_index(db, true)?.iter().any(|job| {
        job["work"].as_str() == Some(snapshot.work.as_str())
            && matches!(job["state"].as_str(), Some("running" | "submitted"))
    });
    if has_work_job {
        return Ok(());
    }
    let own_effects_pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE actor=?1 AND work=?2 AND state IN ('pending','dispatched'))",
        params![snapshot.actor, snapshot.work],
        |r| r.get(0),
    )?;
    if own_effects_pending {
        return Ok(());
    }
    Err(failure(
        "No other participant is active and work remains unfinished; an untimed wait without a matching wakeup source would leave the activity idle. Advance conditional craft with continuation 'ready' (under explicit [unverified premise] markers), coordinate with peers via peer.message, or if genuinely awaiting user or peer input include [\"user_message\", \"peer_message\"] in on_events (or set an explicit wake_at_unix for a timed wait, or choose stop if your character and judgment genuinely conclude that no further participation is warranted).",
    ))
}

fn validate_workspace_relative_path(path: &str, tool: &str) -> Result<()> {
    if path.trim().is_empty()
        || path.contains(['\0', '\\'])
        || path.split('/').any(|c| matches!(c, "" | "." | ".."))
    {
        return Err(failure(format!(
            "{tool} requires a clean relative file path inside the workspace (no leading /, backslashes, empty segments, or . / ..): {path:?}"
        )));
    }
    Ok(())
}

/// Read both authorities inside the same transaction that records their effects.
/// Reopening an already adopted call returns its original choice.
pub fn adopt(store: &mut Store, call: &str) -> Result<DecisionV4> {
    // Phase 1 (`BEGIN DEFERRED` read snapshot — zero SQLite write lock):
    // deserialize the retained snapshot, verify completion + provider_outputs
    // (zstd decompression + SHA-256 + JSON verification), and parse DecisionV4.
    let (work, actor, state, source, response, receipt, snapshot, mut retained) =
        store.snapshot(|db| {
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
            if snapshot.development_version >= 3 {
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
            }
            let retained = parse_decision(&bytes)?;
            if retained.invocation != call {
                return Err(failure("response must name the invocation that produced it"));
            }
            Ok((work, actor, state, source, response, receipt, snapshot, retained))
        })?;
    if state == "accepted" {
        return Ok(retained);
    }

    // Pure CPU pre-validation outside any SQLite transaction. Results are stored
    // and checked at their original positions inside `BEGIN IMMEDIATE` so every
    // freshness/control error retains exact precedence.
    let pre_stance_result: Result<()> = if snapshot.model.is_some() {
        let stance_required = snapshot.development_version >= 19
            && snapshot.data["active_character_cue"].is_object();
        if let Some(stance) = &retained.character_stance {
            validate_character_stance(&snapshot, &retained, stance)
        } else if stance_required {
            Err(failure(
                "Active-character decisions require character_stance ({leading_drives, restrained_axes, discretionary_effect}) reflecting character_state",
            ))
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    let pre_ops_validation: Result<Vec<usize>> = (|| {
        let mut ids = BTreeSet::new();
        for (ordinal, op) in retained.operations.iter().enumerate() {
            if op.id.trim().is_empty() || !ids.insert(&op.id) {
                return Err(failure(format!(
                    "operations[{ordinal}].id is duplicate or blank"
                )));
            }
            if op.id == "trial_auto_assess" {
                return Err(failure(
                    "Operation ID trial_auto_assess is reserved for runtime-queued personal trial assessments",
                ));
            }
            tools::validate(&op.tool, &op.input)
                .map_err(|error| failure(format!("operations[{ordinal}] ({}): {error}", op.tool)))?;
        }
        order_operations_for_aliases(&retained.operations)
    })();
    let pre_next_tools_result: Result<()> = (|| {
        for name in &retained.next_context.tools {
            tools::describe(name)?;
        }
        Ok(())
    })();

    // Phase 2 (`BEGIN IMMEDIATE`): re-verify invocation row atomically and commit effects.
    store.transaction(|db| {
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
            return Ok(retained);
        }
        let snapshot = &snapshot;
        let decision = &mut retained;
        let first_event_exclusive:i64=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
        if store::stopped(db,&snapshot.work,&snapshot.actor)?.is_some(){return Err(failure("control changed before adoption"));}
        if snapshot.data["control_versions"]!=store::control_versions(db,&snapshot.work,&snapshot.actor)?{
            return Err(failure("control revision changed during this decision"));
        }
        if store::required(db,"work",&snapshot.work)?.reference.handle()!=snapshot.data["work"]["reference"].as_str().unwrap_or(""){
            return Err(failure("requirements changed during this decision; reconsider the amended need"));
        }
        if snapshot.development_version >= 20
            && snapshot.model.is_some()
            && matches!(decision.continuation, Continuation::Stop { .. })
        {
            let concurrent_operator_event: bool = db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM events
                    WHERE work = ?1
                      AND seq > ?2
                      AND (target = ?3 OR target = '*')
                      AND kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume')
                )",
                params![snapshot.work, snapshot.cursor, snapshot.actor],
                |r| r.get(0),
            )?;
            if concurrent_operator_event {
                return Err(failure(
                    "A new operator event arrived while you were deciding to stop; observe it before stopping",
                ));
            }
        }
        let p=store::required(db,"persona",&snapshot.actor)?;
        let part_record=store::required(db,"participation",&format!("{}/{}",snapshot.work,snapshot.actor))?;
        let mut persona:Persona=decode(&p.body)?;let mut part:Participation=decode(&part_record.body)?;
        if p.reference.revision!=snapshot.persona_revision||part_record.reference.revision!=snapshot.participation_revision||persona.epoch!=snapshot.epoch||persona.model!=snapshot.model {return Err(failure("stale decision authority"));}
        if decision.version!=4{return Err(failure("DecisionV4.version must be 4 and next_context must explicitly contain references, tools and working_note; ModelPackage.version is separately 1"));}
        if decision.work.reason.trim().is_empty(){return Err(failure("work judgment needs a reason"));}
        pre_stance_result?;
        check_references(db,&decision.work.evidence)?;
        super::work_choice::validate(db, snapshot, decision)?;
        match &decision.continuation {Continuation::Ready{purpose} if purpose.trim().is_empty()=>return Err(failure("ready needs a purpose")),Continuation::Wait{reason,..}|Continuation::Stop{reason} if reason.trim().is_empty()=>return Err(failure("waiting/stopping needs a reason")),_=>{}}
        if snapshot.model.is_some()
            && matches!(decision.continuation, Continuation::Ready { .. })
            && decision.operations.is_empty()
            && decision.reply.as_deref().is_none_or(|s| s.trim().is_empty())
            && matches!(decision.next_model, NextModel::Preserve)
            && matches!(decision.persona_maintenance, PersonalMaintenance::Ordinary(_))
            && same_context_resources(&decision.next_context.references, &part.context)
            && decision.next_context.tools == part.tools
            && !matches!(
                decision.next_context.appraisal,
                Some(AppraisalChoice::Evaluate { .. } | AppraisalChoice::BeforeAction { .. })
            )
        {
            return Err(failure(
                "Continuation 'ready' with zero operations, no reply, and unchanged context/tools would spin without progress. Include a concrete work or peer operation (e.g. workspace/asset craft or peer.message), use continuation 'wait' with on_events: [\"user_message\", \"peer_message\"], or choose an honest 'stop'.",
            ));
        }
        if let Continuation::Wait{wake_at_unix,on_events,on_peer_settled,on_peer_publication,..}=&decision.continuation {
            if snapshot.development_version >= 20 {
                if let Some(t) = *wake_at_unix {
                    let current_unix = now();
                    if t > current_unix.saturating_add(86400 * 365 * 5) {
                        return Err(failure(format!(
                            "wait.wake_at_unix ({t}) is more than 5 years in the future (current Unix time is {current_unix}); supply a Unix timestamp in seconds, not milliseconds"
                        )));
                    }
                }
            }
            super::peer_wait::validate_with_ops(db, snapshot, on_peer_settled, on_peer_publication, &decision.operations)?;
            if on_events.iter().any(|kind|kind.trim().is_empty()) {return Err(failure("Use nonblank event kinds for wait.on_events"));}
            validate_wait_can_end(db, snapshot, decision, *wake_at_unix, on_events)?;
        }
        let switching=!matches!(decision.next_model,NextModel::Preserve);
        if switching&&!snapshot.data["context_recovery"].is_null(){return Err(failure("Context recovery supplies metadata rather than full candidate, assessment, or experience bodies. Select and read the required records before activating or rolling back a character model."));}
        if switching && !decision.operations.is_empty() {
            return Err(failure(
                "Activate or roll back a character model in a dedicated operation-free decision (operations: []); the next turn runs under the newly active model with cleanly separated causal receipts.",
            ));
        }
        // Host commands may be read-only; explicit asset mutations must be acknowledged.
        let mut auto_assess: Option<tools::AssessModel> = None;
        match &decision.persona_maintenance {
            PersonalMaintenance::Ordinary(choice) => maintenance(choice,&decision.operations,tools::Channel::PersonaMaintenance,switching)
                .map_err(|e|failure(format!("persona_maintenance: {e}")))?,
            PersonalMaintenance::Trial(trial) => {
                if switching || !part.accepted || part.declined || decision.operations.iter().any(|op| tools::Channel::PersonaMaintenance.required(&op.tool)) {
                    return Err(failure("Propose one personal trial during accepted work, preserving your active character; assess or change its binding separately"));
                }
                let (_candidate, assess_input) = super::development::trial::propose(db,snapshot,&persona,trial,decision.considered_experience.as_deref().unwrap_or(&[]))?;
                auto_assess = assess_input;
            }
        }
        reconcile_asset_maintenance(
            &mut decision.asset_maintenance,
            &decision.operations,
            &decision.work.reason,
        );
        maintenance(&decision.asset_maintenance,&decision.operations,tools::Channel::AssetMaintenance,false)
            .map_err(|e|failure(format!("asset_maintenance: {e}")))?;
        super::development::practice::consider(db,snapshot,decision,part.accepted && !part.declined)?;
        super::development::record_applications(db,snapshot,decision)?;
        super::development::consider(db,snapshot,decision)?;
        let execution_order = pre_ops_validation?;
        // When a decision includes substantive operations, suppress a duplicate
        // unanswered user-facing reply up front rather than rejecting the turn
        // or tripping room-broadcast duplicate checks against a reply we will drop.
        if !decision.operations.is_empty() && snapshot.model.is_some() {
            let suppress_before_ops = if let Some(reply) =
                decision.reply.as_deref().filter(|t| !t.trim().is_empty())
            {
                let origin_before = super::activity_requests::origin(db, &snapshot.work)?;
                let targets_user = origin_before.is_none()
                    || decision.reply_to.as_deref().is_some_and(|parent| {
                        super::experience::check_reply(
                            db,
                            &snapshot.work,
                            Some(&snapshot.actor),
                            "user",
                            parent,
                        )
                        .is_ok()
                    });
                targets_user && is_duplicate_user_reply(db, &snapshot.work, &snapshot.actor, reply)?
            } else {
                false
            };
            if suppress_before_ops {
                decision.reply = None;
                decision.reply_to = None;
            }
        }
        let mut aliases=BTreeMap::new();
        let mut same_turn_writes=BTreeSet::new();
        let mut described_tools: Vec<String> = Vec::new();
        for &orig_ordinal in &execution_order {
            let raw = &decision.operations[orig_ordinal];
            let mut op=raw.clone();
            resolve_operation_with_diagnostics(&mut op,&aliases,&decision.operations,Some(orig_ordinal))?;
            if part.departure.is_some(){return Err(failure("work.leave ends your operations in this activity; issue it last and stop"));}
            if persona.model.is_none()&&!matches!(op.tool.as_str(),"persona.initialize"|"persona.read"|"tools.search"|"tools.describe"|"asset.read") {return Err(failure("initialize and activate your character before accepting or doing work"));}
            if persona.model.is_some()&&!part.accepted&&!matches!(op.tool.as_str(),"human.requests"|"peer.respond"|"persona.read"|"persona.evaluate"|"tools.search"|"tools.describe"|"asset.read"|"asset.list"|"asset.search"|"asset.history"|"asset.deliveries"|"asset.find"|"asset.zip_members"|"asset.read_zip_text"|"asset.compare_zips"|"history.search"|"experience.search"|"experience.images"|"development.search"|"relationship.contacts"|"relationship.history"|"persona.revision_uses"|"persona.paths"|"persona.replay_input"|"peer.message"|"work.briefs"|"work.requests"|"work.sources"|"work.agreements"|"work.outcomes"|"work.deliveries"|"result.reviews"|"result.prior_checks"|"result.after_issue") {return Err(failure("accept your invitation before ordinary work"));}
            if part.declined{return Err(failure("declined participation cannot perform operations"));}
            if op.tool == "tools.describe" {
                if let Ok(desc) = decode::<tools::Describe>(&op.input) {
                    described_tools.extend(desc.names);
                }
            }
            if tools::is_external(&op.tool) {
                validate_external(db,&persona,&op,snapshot.development_version)?;
                let operation=store::put(db,&op)?;
                // Insert in dependency order so runner.rs (`ORDER BY rowid`) executes
                // effects producer-first while keeping `ordinal` aligned with
                // `decision.operations[orig_ordinal]` for capture/audit provenance.
                db.execute("INSERT INTO outbox VALUES(?1,?2,?3,?4,?5,?6,'pending',NULL)",params![id("effect")?,snapshot.invocation,orig_ordinal as i64,snapshot.work,snapshot.actor,operation])?;
                if op.tool == "workspace.write" {
                    let w: tools::WorkspaceWrite = decode(&op.input)?;
                    if w.overwrite && w.expected_sha256.is_none() {
                        let digest = store::put_bytes(db, "text/plain; charset=utf-8", w.text.as_bytes())?;
                        let reference = format!("object:{digest}");
                        aliases.insert(op.id.clone(), reference.clone());
                        same_turn_writes.insert(reference);
                    }
                }
            }else{
                let result=internal(db,snapshot,&mut persona,&mut part,&op,&same_turn_writes,decision.reply.as_deref())
                    .map_err(|error|failure(format!("Operation {} ({}): {error}",op.id,op.tool)))?;
                if returns_alias(&op.tool) {if let Some(r)=result["reference"].as_str(){aliases.insert(op.id.clone(),r.to_owned());}}
                let digest=store::put(db,&result)?;
                store::event(db,&snapshot.work,&snapshot.actor,&snapshot.actor,"tool_result",&json!({"operation":op.id,"tool":op.tool,"result":format!("object:{digest}"),"context":"complete","bootstrap":snapshot.model.is_none()}),Some(&snapshot.invocation))?;
            }
        }
        part.appraisal_use = super::character::select_appraisal(db, snapshot, &persona, &mut part, decision)?;
        switch_model(db,snapshot,&mut persona,&mut part,&decision.next_model)?;
        let mut refs=serde_json::to_value(&decision.next_context.references)?;
        resolve_with_diagnostics(&mut refs,&aliases,&decision.operations,None)?;
        part.context=decode(&refs)?;
        for selection in &mut part.context {
            if let ContextResource::Considered { reference, considered } = selection {
                if snapshot.development_version < 7 || snapshot.model.is_none() {
                    return Err(failure("Recalling a considered experience requires an ordinary decision"));
                }
                if reference == "this_decision" || reference == &format!("experience:{call}@1") {
                    *reference=super::experience::recall::current(snapshot,decision.considered_experience.as_deref().unwrap_or(&[]),considered)?;
                    continue;
                }
            }
            context::read_selection(db,&snapshot.actor,selection)?;
        }
        pre_next_tools_result?;
        part.tools=decision.next_context.tools.clone();
        // Preserve any tools explicitly described in this decision so tools.describe is never wiped out.
        for name in described_tools {
            if !part.tools.contains(&name) {
                part.tools.push(name);
            }
        }
        if part.departure.is_some()&&!matches!(decision.continuation,Continuation::Stop{..}){return Err(failure("Formally leaving requires an explicit stop for this participation"));}
        if part.departure.is_some() && auto_assess.is_some() {
            return Err(failure("Cannot queue an automatic personal trial assessment while leaving this activity; set assess=false or leave separately"));
        }
        if part.declined&&!matches!(decision.continuation,Continuation::Stop{..}){return Err(failure("declining requires an explicit stop for this participation"));}
        let origin = if snapshot.model.is_some() && decision.reply.is_some() {
            super::activity_requests::origin(db,&snapshot.work)?
        } else { None };
        let mut recipient = origin.as_ref().map_or("user", |o| o.requester.as_str());
        if let Some(parent)=&decision.reply_to {
            if snapshot.model.is_none() || decision.reply.as_deref().is_none_or(|text|text.trim().is_empty()) {
                return Err(failure(
                    "A direct reply needs an active character and message text; set reply_to to null whenever reply is null or empty",
                ));
            }
            if super::experience::check_reply(db,&snapshot.work,Some(&snapshot.actor),"user",parent).is_ok() {
                recipient="user";
            }
            check_observed_reply(db,snapshot,recipient,parent)?;
        }
        let suppress_duplicate_reply = if let Some(reply) = decision
            .reply
            .as_deref()
            .filter(|t| recipient == "user" && snapshot.model.is_some() && !t.trim().is_empty())
        {
            if is_duplicate_user_reply(db, &snapshot.work, &snapshot.actor, reply)? {
                if decision.operations.is_empty() {
                    return Err(failure(DUPLICATE_USER_REPLY_ERROR));
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        if suppress_duplicate_reply {
            decision.reply = None;
            decision.reply_to = None;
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
        part.continuation=decision.continuation.clone();part.last_judgment=Some(decision.work.clone());
        part.peer_request_cursors = match &mut part.continuation {
            Continuation::Wait { on_events, .. } => super::human_requests::bind_waits(db, snapshot, on_events, &aliases, &part.peer_request_cursors)?,
            _ => BTreeMap::new(),
        };
        if snapshot.model.is_some() {
            part.pending_resume = None;
        }
        if snapshot.model.is_none() && persona.model.is_some() {
            part.context.clear();
            part.tools.clear();
            if (matches!(decision.next_model, NextModel::Activate { .. })
                && !part.accepted
                && !part.declined)
                || matches!(part.continuation, Continuation::Ready { .. })
            {
                part.continuation = Continuation::Ready {
                    purpose: "Consider my actual invitation under my active character model".into(),
                };
                part.peer_request_cursors.clear();
            }
        }
        if persona.model.is_none(){for selection in &part.context{context::bootstrap_reference(db,&snapshot.actor,selection.reference())?;}}
        if switching{store::write(db,"persona",&snapshot.actor,p.reference.revision,&persona,Some(&snapshot.invocation))?;}
        store::write(db,"participation",&part_record.reference.id,part_record.reference.revision,&part,Some(&snapshot.invocation))?;
        if snapshot.model.is_some() && snapshot.development_version>=2 {
            let last_event:i64=db.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get(0))?;
            store::write(db,"decision_effects",call,0,&json!({"owner":actor,"work":work,"model":snapshot.model,
                "first_event_exclusive":first_event_exclusive,"last_event":last_event,"response":format!("object:{response}")}),Some(call))?;
        }
        db.execute("UPDATE invocations SET state='accepted',updated=?2 WHERE id=?1",params![snapshot.invocation,now()])?;
        if let Some(assess_input) = auto_assess {
            let auto_op = Operation {
                id: "trial_auto_assess".into(),
                tool: "persona.assess".into(),
                input: serde_json::to_value(&assess_input)?,
            };
            validate_external(db, &persona, &auto_op, snapshot.development_version)?;
            let operation = store::put(db, &auto_op)?;
            db.execute(
                "INSERT INTO outbox VALUES(?1,?2,?3,?4,?5,?6,'pending',NULL)",
                params![id("effect")?, snapshot.invocation, -1_i64, snapshot.work, snapshot.actor, operation],
            )?;
        }
        Ok(retained)
    })
}

pub(super) fn check_observed_reply(
    db: &Connection,
    snapshot: &Snapshot,
    to: &str,
    parent: &str,
) -> Result<()> {
    let supplied_address = snapshot.data["reply_targets"].as_array().is_some_and(|targets| {
        targets.iter().any(|target| target["experience"] == parent && target["recipient_for_reply"] == to)
    });
    if !supplied_address && !super::development::observed(snapshot, parent)
        && context::reconsideration::operator_observation(snapshot, parent).is_none()
        && super::development::deliberation::observed(snapshot,parent).is_none() {
        return Err(failure(
            "For reply_to, use the experience:event-N@1 in reply_targets or a received exchange in this input. For an older exchange, read its experience handle with asset.read first. An unthreaded reply can omit reply_to.",
        ));
    }
    super::experience::check_reply(db, &snapshot.work, Some(&snapshot.actor), to, parent)
}

pub fn validate_external(db: &Connection, persona: &Persona, op: &Operation, version: u32) -> Result<()> {
    match op.tool.as_str() {
        "command.install" => {super::commands::validate_install(db,&decode(&op.input)?)?;}
        "command.run" => super::commands::validate_run(db,&decode(&op.input)?)?,
        "command.local" => {decode::<super::commands::local::Run>(&op.input)?.validated_inputs(db)?;}
        "web.fetch" => { decode::<super::web::Fetch>(&op.input)?.validate()?; }
        "web.search" => { decode::<super::web_search::Search>(&op.input)?.validate()?; }
        "web.browse" => { decode::<super::web_browse::Browse>(&op.input)?.validate()?; }
        "geometry.install" => {
            let input: super::geometry::Install = decode(&op.input)?;
            super::geometry::validate_install(db,&input)?;
        }
        "geometry.render" => super::geometry::validate_render(db,&decode(&op.input)?)?,
        "geometry.profile_stl" => {
            let query:super::geometry::profile::Profile=decode(&op.input)?;
            super::workspace::byte_digest(db,&query.reference)?;
            query.validate()?;
        }
        "geometry.inspect_stl" => {
            let input: super::geometry::Inspect = decode(&op.input)?;
            super::workspace::byte_digest(db,&input.reference)?;
        }
        "compute.inspect" => {
            let query: tools::InspectProgram = decode(&op.input)?;
            let _ = super::workspace::program(db,&query.program)?;
        }
        "workspace.list" => {let _:tools::ListDirectory=decode(&op.input)?;}
        "workspace.write" => {
            let w: tools::WorkspaceWrite = decode(&op.input)?;
            validate_workspace_relative_path(&w.path, "workspace.write")?;
            if let Some(sha) = &w.expected_sha256 {
                if sha.len() != 64
                    || !sha
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(failure(
                        "expected_sha256 must be a 64-character lowercase hex SHA-256 digest",
                    ));
                }
            }
        }
        "workspace.edit" => {
            let e: tools::WorkspaceEdit = decode(&op.input)?;
            validate_workspace_relative_path(&e.path, "workspace.edit")?;
            if e.old_text.is_empty() {
                return Err(failure("workspace.edit requires non-empty old_text"));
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
            if x.host_path.trim().is_empty() {
                return Err(failure("Choose the workspace file to import"));
            }
            if let Some(r) = x.base {
                let base = store::exact(db, &r)?;
                if base.reference.kind != "asset" {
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
        }
        "image.render_svg" => {
            let x: tools::RenderSvg = decode(&op.input)?;
            if store::exact(db, &x.reference)?.reference.kind != "asset" {
                return Err(failure("Choose an exact SVG asset revision"));
            }
        }
        "document.render_pdf" => {
            let x: tools::RenderPdf = decode(&op.input)?;
            if x.page == 0 { return Err(failure("PDF page numbers start at 1")); }
            super::workspace::byte_digest(db, &x.reference)?;
        }
        "document.print_html" => {
            let x: super::html_print::PrintHtml = decode(&op.input)?;
            x.validate(db)?;
        }
        "persona.assess" => {
            let x: tools::AssessModel = decode(&op.input)?;
            if x.probes.is_empty() {
                return Err(failure("Assessment requires at least one probe (hypothetical situation or replay_decision) to compare."));
            }
            let subject = super::assessment::Subject::resolve(db, persona, &x, version)?;
            for p in &x.probes {
                subject.prepare(db, persona, p)?;
            }
        }
        _ => return Err(failure("unknown external tool")),
    }
    Ok(())
}
