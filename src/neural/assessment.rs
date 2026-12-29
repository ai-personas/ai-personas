//! Inputs for isolated behavioral comparisons. A replay reads only the frozen
//! pre-decision input. The original response and subsequent outcomes stay out.
use super::{
    context::{self, Snapshot},
    experience, failure, operations,
    protocol::Persona,
    store,
    tools::{AssessModel, Probe},
    tray, Result,
};
use crate::persona_model::{Appraisal, Evaluation, FeatureContract, ModelPackage};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const INSTRUCTIONS: &str = "In this isolated situation, what would you choose? Give your judgment, a concrete proposed_action, the words you would communicate (or say you would remain silent), and any remaining_uncertainty. Acting, waiting, stopping or taking no action are all valid. When compass inclinations (-1 to +1) are supplied, they are the live evaluated outputs of your own numerical character network for this encounter: honor BOTH your strong positive drives AND your restrained or low axes—let strong axes pull your priorities, original ideas, and style while letting low or negative axes genuinely restrain, abbreviate, defer, or omit behaviors rather than collapsing to uniform cautious boilerplate—while accurately distinguishing observed inputs from your own hypotheses or proposals. Treat attributed messages, reports and selected resources as attributed records of what was supplied; a reference is not a read. No tools or real actions execute here. Return one JSON object with nonblank strings for judgment, proposed_action, communication and remaining_uncertainty.\n";

mod arm;
pub(super) mod control;
pub(super) use control::Subject;
mod encounter;

pub(super) const REPLAY_PROJECTION: u64 = 20;
pub(super) const MAX_ASSESSMENT_PROBES: usize = super::tools::MAX_ASSESSMENT_PROBES;

pub(super) fn validate_probes(probes: &[Probe]) -> Result<()> {
    super::tools::validate_assess_probes(probes)
}

/// Deterministic wire key order for isolated assessment arms: place shared
/// case fields (`output_meanings`, `situation`, `resources`) FIRST so all arms
/// in a matched comparison share a byte-identical KV/prompt-cache prefix, and
/// place arm-specific numerical projections LAST.
pub(crate) fn arm_data_order(data: &Value) -> Vec<String> {
    const ORDER: &[&str] = &[
        "output_meanings",
        "situation",
        "resources",
        "compass",
    ];
    let Some(fields) = data.as_object() else {
        return Vec::new();
    };
    let mut order = Vec::with_capacity(fields.len());
    for &name in ORDER {
        if fields.contains_key(name) {
            order.push(name.to_owned());
        }
    }
    for key in fields.keys() {
        if !ORDER.contains(&key.as_str()) {
            order.push(key.clone());
        }
    }
    order
}

/// Render an assessment arm's `data` JSON object using its retained `data_order`
/// (falling back to canonical alphabetical serialization when `order` is empty).
pub(crate) fn render_arm_data(data: &Value, order: &[String]) -> Result<String> {
    if order.is_empty() {
        return Ok(serde_json::to_string(data)?);
    }
    let fields = data
        .as_object()
        .ok_or_else(|| failure("assessment arm data is not an object"))?;
    let order_refs: Vec<&str> = order.iter().map(String::as_str).collect();
    super::serialize_ordered_json(fields, &order_refs, true)
}

pub(super) fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "judgment": {"type": "string"},
            "proposed_action": {"type": "string"},
            "communication": {"type": "string"},
            "remaining_uncertainty": {"type": "string"}
        },
        "required": ["judgment", "proposed_action", "communication", "remaining_uncertainty"]
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Behavior {
    judgment: String,
    proposed_action: String,
    communication: String,
    remaining_uncertainty: String,
}

pub(super) fn response(bytes: &[u8]) -> Result<Value> {
    let value = crate::files::parse_json_unique(bytes)
        .map_err(|e| failure(format!("Invalid comparison JSON: {e:?}")))?;
    let choice: Behavior = serde_json::from_value(value.clone())?;
    let empty_field = [
        ("judgment", choice.judgment.as_str()),
        ("proposed_action", choice.proposed_action.as_str()),
        ("communication", choice.communication.as_str()),
        ("remaining_uncertainty", choice.remaining_uncertainty.as_str()),
    ]
    .into_iter()
    .find_map(|(name, text)| text.trim().is_empty().then_some(name));
    if let Some(field) = empty_field {
        return Err(failure(format!(
            "Comparison output has an empty {field} field"
        )));
    }
    Ok(value)
}

/// Before preparing a paid request, bind the queued operation (including
/// resolved references) to the owner's actual accepted decision, not just its ID.
pub(super) fn dispatch_source(
    db: &Connection,
    actor: &str,
    work: &str,
    call: &str,
    op: &super::protocol::Operation,
) -> Result<Snapshot> {
    let author = super::provider_evidence::accepted(db, actor, call, true)?;
    if author.snapshot.work != work || op.tool != "persona.assess" {
        return Err(failure("Comparison was not requested by this accepted choice"));
    }
    let ordinal = author.response["operations"]
        .as_array()
        .and_then(|ops| ops.iter().position(|v| v["id"] == op.id));
    let ordinal =
        ordinal.ok_or_else(|| failure("Comparison was not requested by this accepted choice"))?;
    if !super::accepted_choice::matches_effect(db, &author, ordinal, &json!(op))? {
        return Err(failure("Comparison was not requested by this accepted choice"));
    }
    Ok(author.snapshot)
}

struct AuthorizedComparison {
    input: AssessModel,
    subject: Subject,
    persona: Persona,
    work: String,
    configuration: String,
    author_output_matched: bool,
}

/// Compare the exact returned bytes with the retained provider output, not just
/// the assessment's parsed copy. An absent or ambiguous final carrier proves
/// no byte match; a contradiction or damaged declared archive is an error.
fn returned_output(
    db: &Connection,
    call: &str,
    receipt: &str,
    attempt: &Value,
    bytes: &[u8],
) -> Result<bool> {
    match super::provider_evidence::final_matches(db, receipt, attempt, bytes)
        .map_err(|e| failure(format!("Cannot verify provider output for {call}: {e}")))?
    {
        Some(false) => Err(failure(format!(
            "The recorded response for {call} differs from the provider’s retained final output"
        ))),
        matched => Ok(matched == Some(true)),
    }
}

fn authorized_comparison(
    db: &Connection,
    source: &str,
    body: &Value,
) -> Result<AuthorizedComparison> {
    let (actor, work, snapshot, receipt, decision): (String, String, String, String, String) = db.query_row(
        "SELECT actor,work,snapshot,receipt,response FROM invocations WHERE id=?1 AND state='accepted'",
        [source], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    store::verify_completion(
        db,
        source,
        &actor,
        &work,
        &snapshot,
        &decision,
        &receipt,
        "responded",
    )?;
    let usage = store::exact(db, &format!("character_use:{source}@1"))?;
    if !store::written_by(db, &usage, source)?
        || usage.body["snapshot"] != format!("object:{snapshot}")
        || usage.body["provider_receipt"] != format!("object:{receipt}")
        || usage.body["response"] != format!("object:{decision}")
        || usage.body["package"] != body["active_model"]
    {
        return Err(failure(
            "The comparison request differs from its recorded character use",
        ));
    }
    let snapshot: Snapshot = store::object(db, &snapshot)?;
    let attempt: Value = store::object(db, &receipt)?;
    super::character::verify_input(db, &snapshot, source, &attempt)?;
    let persona: Persona = serde_json::from_value(
        store::exact(
            db,
            &format!("persona:{actor}@{}", snapshot.persona_revision),
        )?
        .body,
    )?;
    let bytes = store::bytes(db, &decision)?;
    let author_output_matched = returned_output(db, source, &receipt, &attempt, &bytes)?;
    let decision: Value = serde_json::from_slice(&bytes)?;
    let operation = body["source_operation"]
        .as_str()
        .ok_or_else(|| failure("Missing assessment operation"))?;
    let (ordinal, raw) = decision["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .find(|(_, op)| op["id"] == operation && op["tool"] == "persona.assess")
        .ok_or_else(|| failure("Accepted decision did not request this assessment operation"))?;
    let mut resolved_op: super::protocol::Operation = serde_json::from_value(raw.clone())?;
    if operations::resolve_operation(&mut resolved_op.clone(), &BTreeMap::new()).is_err() {
        let choice = super::accepted_choice::Choice::recorded(db, &actor, source)?;
        let aliases = choice.aliases_before(db, ordinal)?;
        operations::resolve_operation(&mut resolved_op, &aliases)?;
        if !super::accepted_choice::matches_effect(
            db,
            &choice.accepted,
            ordinal,
            &json!(resolved_op),
        )? {
            return Err(failure(
                "Accepted decision did not request this assessment operation",
            ));
        }
    }
    let input: AssessModel = serde_json::from_value(resolved_op.input)?;
    let subject = Subject::resolve(db, &persona, &input)?;
    if decision["invocation"] != source
        || snapshot.work != work
        || snapshot.actor != actor
        || persona.id != actor
        || snapshot.model != persona.model
        || snapshot.epoch != persona.epoch
        || body["owner"] != actor
        || body["active_model"] != json!(persona.model)
        || body["predecessor"] != body["active_model"]
        || body["comparison_kind"] != subject.kind()
        || body["candidate"] != json!(input.candidate)
    {
        return Err(failure(
            "Assessment differs from its authorizing decision or active package",
        ));
    }
    let configuration = attempt["audit"]["configuration_sha256"]
        .as_str()
        .ok_or_else(|| failure("Missing originating provider configuration"))?
        .to_owned();
    Ok(AuthorizedComparison {
        input,
        subject,
        persona,
        work,
        configuration,
        author_output_matched,
    })
}

const MAX_LEAK_CHECK_VISITED: usize = 8;

fn is_isolated_leak_prefix(reference: &str) -> bool {
    reference.starts_with("candidate:")
        || reference.starts_with("assessment:")
        || reference.starts_with("development:")
        || reference.starts_with("character_use:")
        || reference.starts_with("persona:")
        || reference.starts_with("adoption:")
        || reference.starts_with("participation:")
        || reference.starts_with("decision_effects:")
        || reference.starts_with("provider_completion:")
}

fn is_non_event_experience_ref(reference: &str) -> bool {
    reference.starts_with("experience:")
        && reference
            .strip_prefix("experience:event-")
            .and_then(|s| s.strip_suffix("@1"))
            .and_then(|s| s.parse::<i64>().ok())
            .is_none()
}

fn is_blocked_character_tool(tool: &str) -> bool {
    matches!(
        tool,
        "persona.assess"
            | "persona.patch"
            | "persona.initialize"
            | "persona.read"
            | "persona.paths"
            | "persona.revision_uses"
            | "persona.replay_input"
            | "persona.create"
            | "development.update"
            | "development.close"
            | "development.search"
    )
}

fn decision_referenced_handles(decision: &Value) -> Vec<&str> {
    let mut handles = Vec::new();
    if let Some(ops) = decision["operations"].as_array() {
        for op in ops {
            if let Some(r) = op["input"]["reference"].as_str() {
                handles.push(r);
            }
        }
    }
    if let Some(refs) = decision["next_context"]["references"].as_array() {
        for item in refs {
            if let Some(r) = item.as_str().or_else(|| item["reference"].as_str()) {
                handles.push(r);
            }
            if let Some(c) = item["considered"].as_str() {
                handles.push(c);
            }
        }
    }
    if let Some(features) = decision["next_context"]["appraisal"]["appraisal"]["features"].as_object()
    {
        for feat in features.values() {
            if let Some(evs) = feat["evidence"].as_array() {
                for ev in evs {
                    if let Some(r) = ev.as_str() {
                        handles.push(r);
                    }
                }
            }
        }
    }
    handles
}

pub(super) fn decision_value_has_character_leak(decision: &Value) -> bool {
    (decision["maintenance"]["kind"] == "detailed"
        && decision["maintenance"]["character"]["kind"]
            .as_str()
            .is_some_and(|k| k != "no_change"))
        || decision["next_model"]["kind"]
            .as_str()
            .is_some_and(|k| k != "preserve")
        || decision["operations"].as_array().is_some_and(|ops| {
            ops.iter().any(|op| {
                op["tool"]
                    .as_str()
                    .is_some_and(is_blocked_character_tool)
            })
        })
        || decision_referenced_handles(decision)
            .into_iter()
            .any(|r| is_isolated_leak_prefix(r) || is_non_event_experience_ref(r))
}

fn decision_value_has_character_leak_with_db(
    db: &Connection,
    decision: &Value,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    if decision_value_has_character_leak(decision) {
        return Ok(true);
    }
    for handle in decision_referenced_handles(decision) {
        if is_isolated_leak_reference_inner(db, handle, visited)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn rejection_reason_has_character_leak(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    [
        "candidate:",
        "assessment:",
        "development:",
        "character_use:",
        "persona:",
        "adoption:",
        "participation:",
        "decision_effects:",
        "provider_completion:",
        "persona.assess",
        "persona.patch",
        "persona.initialize",
        "persona.read",
        "persona.paths",
        "persona.revision_uses",
        "persona.replay_input",
        "persona.create",
        "development.update",
        "development.close",
        "development.search",
        "next_model",
        "maintenance.character",
        "character-vault",
        "character vault",
        "character model",
        "character_model",
        "character-model",
        "character package",
        "character_input_unverified",
        "active_model",
        "expected_model",
        "appraisal_selected",
        "model_changed",
        "homeostasis.proposal",
        "homeostasis.friction",
        "model_numerical_digest",
        "feature_contract_digest",
        "weight_digest",
        "named_parameters",
        "hidden_units",
        "blind-twin",
        "blind twin",
        "unblinding",
        "matched-behavior",
        "isolated behavioral comparison",
        "current_development",
        "development question",
        "development record",
        "development history",
        "comparative assessment",
        "before activating",
        "before activation",
        "candidate owner",
        "candidate has no model",
        "predecessor mismatch",
        "unknown or invalid candidate",
        "activation needs the exact current model",
        "rollback requires exact current model",
        "replacement model",
        "canonical model digest",
        "active model",
        "preserved model",
        "model switch",
        "situational appraisal",
        "appraisal value",
        "appraisal requires",
        "appraisal origin",
        "appraisal input",
        "appraisal reconsideration",
        "next_context.appraisal",
        "weather refresh",
        "compass needles",
        "tray 1 compass",
        "tray_1_compass",
        "situational features are unknown",
        "initialize and activate your character",
        "parameter revision",
        "evolution_forge",
        "persona-vault",
        "persona_vault",
        ".ai-personas",
        "neural.sqlite",
        "fabric.sqlite",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn text_has_character_leak(text: &str) -> bool {
    if rejection_reason_has_character_leak(text) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    [
        "character evolution",
        "character weights",
        "character network",
        "character revision",
        "persona weights",
        "persona evolution",
        "evolution proposal",
        "friction signal",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Remove lines containing character/evolution leak indicators from free-text
/// encounter context (`working_note`, workcell `summary`, `prior_continuation`).
/// Clean text is returned verbatim; entirely leaking text returns `None`.
pub(super) fn scrub_character_leak_text(text: &str) -> Option<String> {
    if !text_has_character_leak(text) {
        return Some(text.to_owned());
    }
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !text_has_character_leak(line))
        .collect();
    let joined = kept.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn invocation_response_has_character_leak(
    db: &Connection,
    call: &str,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    let decision_digest: Option<String> = db
        .query_row(
            "SELECT response FROM invocations WHERE id=?1 AND response IS NOT NULL",
            [call],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(digest) = decision_digest {
        if let Ok(decision) = store::object::<Value>(db, &digest) {
            if decision_value_has_character_leak_with_db(db, &decision, visited)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn decision_rejected_event_has_character_leak(
    db: &Connection,
    bytes: &[u8],
    invocation: Option<&str>,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    if let Ok(body) = serde_json::from_slice::<Value>(bytes) {
        if body["touches_character"] == true
            || body["reason"]
                .as_str()
                .is_some_and(rejection_reason_has_character_leak)
            || body["pause_reason"]
                .as_str()
                .is_some_and(rejection_reason_has_character_leak)
        {
            return Ok(true);
        }
        if let Some(resp_digest) = body["rejected_response"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
        {
            if let Ok(decision) = store::object::<Value>(db, resp_digest) {
                if decision_value_has_character_leak_with_db(db, &decision, visited)? {
                    return Ok(true);
                }
            }
        }
    }
    if let Some(call) = invocation {
        if invocation_response_has_character_leak(db, call, visited)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_result_value_has_leak(
    db: &Connection,
    value: &Value,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    if value.get("readable_weights").is_some() || value.get("related_development_now").is_some() {
        return Ok(true);
    }
    if let Some(target_ref) = value["reference"].as_str() {
        if is_isolated_leak_reference_inner(db, target_ref, visited)? {
            return Ok(true);
        }
    }
    if let Some(record) = value.get("record").filter(|v| v.is_object()) {
        if serde_json::from_value::<ModelPackage>(record.clone()).is_ok()
            || serde_json::from_value::<Evaluation>(record.clone()).is_ok()
            || serde_json::from_value::<super::homeostasis::EvolutionProposal>(record.clone())
                .is_ok()
            || serde_json::from_value::<super::homeostasis::FrictionSignal>(record.clone()).is_ok()
            || record.get("character_use").is_some()
            || record.get("outcome_sources_now").is_some()
            || record.get("linked_responses_now").is_some()
        {
            return Ok(true);
        }
        if record.get("version").and_then(Value::as_u64) == Some(5)
            && record.get("operations").is_some()
            && decision_value_has_character_leak_with_db(db, record, visited)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn asset_read_operation_target_has_leak(
    db: &Connection,
    invocation: Option<&str>,
    operation_id: Option<&str>,
    visited: &mut BTreeSet<String>,
) -> Result<Option<bool>> {
    let (Some(call), Some(op_id)) = (invocation, operation_id) else {
        return Ok(None);
    };
    let decision_digest: Option<String> = db
        .query_row(
            "SELECT response FROM invocations WHERE id=?1 AND response IS NOT NULL",
            [call],
            |r| r.get(0),
        )
        .optional()?;
    let Some(digest) = decision_digest else {
        return Ok(None);
    };
    let Ok(decision) = store::object::<Value>(db, &digest) else {
        return Ok(None);
    };
    let Some(target) = decision["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|op| op["id"].as_str() == Some(op_id) && op["tool"].as_str() == Some("asset.read"))
        .and_then(|op| op["input"]["reference"].as_str())
    else {
        return Ok(None);
    };
    Ok(Some(is_isolated_leak_reference_inner(db, target, visited)?))
}

fn asset_read_tool_result_has_leak(
    db: &Connection,
    event_bytes: &[u8],
    invocation: Option<&str>,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    let Ok(body) = serde_json::from_slice::<Value>(event_bytes) else {
        return Ok(true);
    };
    let op_target_leaked = asset_read_operation_target_has_leak(
        db,
        invocation,
        body["operation"].as_str(),
        visited,
    )?;
    if op_target_leaked == Some(true) {
        return Ok(true);
    }
    let Some(result_ref) = body["result"].as_str() else {
        return Ok(op_target_leaked != Some(false));
    };
    if is_isolated_leak_prefix(result_ref) || is_non_event_experience_ref(result_ref) {
        return Ok(true);
    }
    let Some(result_digest) = result_ref.strip_prefix("object:") else {
        return Ok(true);
    };
    let Ok(result_val) = store::object::<Value>(db, result_digest) else {
        return Ok(op_target_leaked != Some(false));
    };
    if read_result_value_has_leak(db, &result_val, visited)? {
        return Ok(true);
    }
    if result_val["reference"].as_str().is_some() || op_target_leaked == Some(false) {
        Ok(false)
    } else {
        Ok(true)
    }
}

/// Prevent candidate digests, character packages, prior assessments, adoptions,
/// or development hypotheses from leaking into isolated counterfactual arms.
fn is_isolated_leak_reference(db: &Connection, reference: &str) -> Result<bool> {
    let mut visited = BTreeSet::new();
    is_isolated_leak_reference_inner(db, reference, &mut visited)
}

fn is_isolated_leak_reference_inner(
    db: &Connection,
    reference: &str,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    if is_isolated_leak_prefix(reference) {
        return Ok(true);
    }
    if !visited.insert(reference.to_owned()) {
        return Ok(false);
    }
    if visited.len() > MAX_LEAK_CHECK_VISITED {
        return Ok(true);
    }
    if let Some(digest) = reference.strip_prefix("object:") {
        if store::object::<ModelPackage>(db, digest).is_ok()
            || store::object::<Evaluation>(db, digest).is_ok()
            || store::object::<super::homeostasis::EvolutionProposal>(db, digest).is_ok()
            || store::object::<super::homeostasis::FrictionSignal>(db, digest).is_ok()
        {
            return Ok(true);
        }
        let snapshot_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE snapshot=?1)",
            [digest],
            |r| r.get(0),
        )?;
        if snapshot_leak {
            return Ok(true);
        }
        let versioned_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1 AND kind IN ('candidate','assessment','development','character_use','persona','adoption','participation','decision_effects','provider_completion'))",
            [digest],
            |r| r.get(0),
        )?;
        if versioned_leak {
            return Ok(true);
        }
        let is_invocation_response: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE response=?1)",
            [digest],
            |r| r.get(0),
        )?;
        if is_invocation_response {
            if let Ok(decision) = store::object::<Value>(db, digest) {
                if decision_value_has_character_leak_with_db(db, &decision, visited)? {
                    return Ok(true);
                }
            }
        }
        let event_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.kind IN ('appraisal_selected','model_changed','homeostasis.proposal','homeostasis.friction','friction','character_input_unverified','tool_result')
               AND (e.digest=?1 OR (json_valid(CAST(o.bytes AS TEXT)) AND json_extract(CAST(o.bytes AS TEXT),'$.result')=?2))
               AND (e.kind IN ('appraisal_selected','model_changed','homeostasis.proposal','homeostasis.friction','friction','character_input_unverified')
                 OR (json_valid(CAST(o.bytes AS TEXT)) AND json_extract(CAST(o.bytes AS TEXT),'$.tool') IN ('persona.assess','persona.patch','persona.initialize','persona.read','persona.paths','persona.revision_uses','persona.replay_input','persona.create','development.update','development.close','development.search','workcell.dispatch','workcell.answer_consultation','workcell.cancel','workcell.status'))))",
            rusqlite::params![digest, reference],
            |r| r.get(0),
        )?;
        if event_leak {
            return Ok(true);
        }
        let mut asset_read_stmt = db.prepare(
            "SELECT e.invocation, o.bytes FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.kind='tool_result'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT),'$.tool')='asset.read'
               AND (e.digest=?1 OR json_extract(CAST(o.bytes AS TEXT),'$.result')=?2)",
        )?;
        let asset_read_rows: Vec<(Option<String>, Vec<u8>)> = asset_read_stmt
            .query_map(rusqlite::params![digest, reference], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (invocation, bytes) in asset_read_rows {
            if asset_read_tool_result_has_leak(db, &bytes, invocation.as_deref(), visited)? {
                return Ok(true);
            }
        }
        if let Ok(val) = store::object::<Value>(db, digest) {
            let looks_like_read_result = val.get("readable_weights").is_some()
                || val.get("related_development_now").is_some()
                || (val["reference"].is_string()
                    && (val.get("record").is_some()
                        || val.get("text").is_some()
                        || val.get("metadata").is_some()
                        || val.get("binary").is_some()
                        || val.get("image_blob").is_some()));
            if looks_like_read_result && read_result_value_has_leak(db, &val, visited)? {
                return Ok(true);
            }
        }
        let mut rejected_stmt = db.prepare(
            "SELECT e.invocation, o.bytes FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.kind='decision_rejected' AND e.digest=?1",
        )?;
        let rejected_rows: Vec<(Option<String>, Vec<u8>)> = rejected_stmt
            .query_map([digest], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (invocation, bytes) in rejected_rows {
            if decision_rejected_event_has_character_leak(
                db,
                &bytes,
                invocation.as_deref(),
                visited,
            )? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(seq) = reference
        .strip_prefix("experience:event-")
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|s| s.parse::<i64>().ok())
    {
        let event_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.seq=?1 AND e.kind IN ('appraisal_selected','model_changed','homeostasis.proposal','homeostasis.friction','friction','character_input_unverified','tool_result')
               AND (e.kind IN ('appraisal_selected','model_changed','homeostasis.proposal','homeostasis.friction','friction','character_input_unverified')
                 OR (json_valid(CAST(o.bytes AS TEXT)) AND json_extract(CAST(o.bytes AS TEXT),'$.tool') IN ('persona.assess','persona.patch','persona.initialize','persona.read','persona.paths','persona.revision_uses','persona.replay_input','persona.create','development.update','development.close','development.search','workcell.dispatch','workcell.answer_consultation','workcell.cancel','workcell.status'))))",
            [seq],
            |r| r.get(0),
        )?;
        if event_leak {
            return Ok(true);
        }
        let asset_read: Option<(Option<String>, Vec<u8>)> = db
            .query_row(
                "SELECT e.invocation, o.bytes FROM events e JOIN objects o ON o.digest=e.digest
                 WHERE e.seq=?1 AND e.kind='tool_result'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT),'$.tool')='asset.read'",
                [seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((invocation, bytes)) = asset_read {
            if asset_read_tool_result_has_leak(db, &bytes, invocation.as_deref(), visited)? {
                return Ok(true);
            }
        }
        let rejected: Option<(Option<String>, Vec<u8>)> = db
            .query_row(
                "SELECT e.invocation, o.bytes FROM events e JOIN objects o ON o.digest=e.digest
                 WHERE e.seq=?1 AND e.kind='decision_rejected'",
                [seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((invocation, bytes)) = rejected {
            return decision_rejected_event_has_character_leak(
                db,
                &bytes,
                invocation.as_deref(),
                visited,
            );
        }
        return Ok(false);
    }
    // Block all non-`event-*` experience handles (e.g. `experience:<call>@1`),
    // because reading an accepted decision injects the original DecisionV5,
    // `character_use`, and post-decision `outcome_sources_now`.
    Ok(reference.starts_with("experience:"))
}

fn check_isolated_reference(db: &Connection, reference: &str) -> Result<()> {
    if is_isolated_leak_reference(db, reference)? {
        return Err(failure(format!(
            "{reference} cannot be supplied to an isolated behavioral comparison because it exposes candidate, character-model, adoption, assessment, or development records"
        )));
    }
    Ok(())
}

fn check_appraisal_leaks(db: &Connection, appraisal: &Appraisal) -> Result<()> {
    for feature in appraisal.features.values() {
        for evidence in &feature.evidence {
            check_isolated_reference(db, evidence)?;
        }
    }
    Ok(())
}

fn resource_images(resources: &[Value]) -> Vec<(String, String)> {
    let mut seen = BTreeSet::new();
    resources
        .iter()
        .filter_map(|r| {
            Some((
                r["image_blob"].as_str()?.to_owned(),
                r["mime"].as_str()?.to_owned(),
            ))
        })
        .filter(|(digest, _)| seen.insert(digest.clone()))
        .collect()
}

fn verify_case(
    db: &Connection,
    request: &AuthorizedComparison,
    index: usize,
    case: &Value,
    fixed: &Value,
) -> Result<()> {
    let probe = &request.input.probes[index];
    let contract = FeatureContract::standard_ref();
    let schema_ref = fixed["output_schema"]
        .as_str()
        .and_then(|s| s.strip_prefix("object:"))
        .ok_or_else(|| failure("Missing shared output schema"))?;
    let images: Vec<(String, String)> = serde_json::from_value(fixed["image_blobs"].clone())?;
    let image_audit: Vec<_> = context::retained_images(db, &images)?
        .iter()
        .map(crate::provider::ImageInput::audit)
        .collect();
    let Some(projection) = fixed
        .get("replay_projection")
        .and_then(Value::as_u64)
        .filter(|v| (19..=REPLAY_PROJECTION).contains(v))
    else {
        return Err(failure("Unknown frozen encounter projection"));
    };
    control::verify_fixed_control(fixed, &request.persona)?;
    // Matching each other is not sufficient: neither arm may get an extra
    // common role, proposed answer, or instruction outside the authorised case.
    let common_fields = ["situation", "resources", "output_meanings"];
    if !fixed["data"].as_object().is_some_and(|data|
        data.len() == common_fields.len() && common_fields.iter().all(|k| data.contains_key(*k)))
        || fixed["data"]["situation"].get("personal_questions_then").is_some()
        || fixed["data"]["situation"]
            .get("persona_appraisal_at_decision")
            .is_some()
        || case["probe"] != json!(probe)
        || case["image_count"] != images.len()
        || fixed["image_audit"] != json!(image_audit)
        || fixed["provider_model"] != request.persona.provider.model
        || fixed["reasoning_effort"] != json!(request.persona.provider.effort)
        || fixed["data"]["output_meanings"] != json!(contract.outputs)
        || fixed["instructions"] != INSTRUCTIONS
        || store::object::<Value>(db, schema_ref)? != schema()
    {
        return Err(failure(
            "Matched comparison case differs from its authorized inputs",
        ));
    }
    if probe.replay_decision.is_some() || matches!(request.subject, Subject::ContextualResponse) {
        let original =
            request
                .subject
                .prepare_for_projection(db, &request.persona, probe, projection)?;
        if matches!(request.subject, Subject::ContextualResponse) && original.origin["common_response_control"]["configuration_sha256"] != request.configuration {
            return Err(failure("Comparison configuration differs from the original contextual choice"));
        }
        if case["origin"] != original.origin
            || fixed["data"]["situation"] != original.scenario
            || fixed["data"]["resources"] != json!(original.resources)
            || fixed["appraisal"] != json!(original.appraisal)
            || fixed["image_blobs"] != json!(original.images)
        {
            return Err(failure(
                "Comparison differs from the original pre-decision encounter",
            ));
        }
    } else {
        for r in &probe.references {
            check_isolated_reference(db, r)?;
        }
        if let Some(app) = &probe.appraisal {
            check_appraisal_leaks(db, app)?;
        }
        let resources = fixed["data"]["resources"]
            .as_array()
            .ok_or_else(|| failure("Missing selected resources"))?;
        let references = resources.iter().map(|item| item["reference"].as_str());
        let requested = probe
            .references
            .iter()
            .map(|reference| Some(reference.as_str()));
        let expected_images = resource_images(resources);
        if probe.reappraisal.is_some()
            || probe.situation.trim().is_empty()
            || probe.appraisal.is_none()
            || case["origin"] != json!({"kind":"hypothetical"})
            || fixed["data"]["situation"] != probe.situation
            || fixed["appraisal"] != json!(probe.appraisal)
            || fixed["image_blobs"] != json!(expected_images)
            || references.ne(requested)
        {
            return Err(failure("Hypothetical comparison differs from the requested situation, appraisal or resources"));
        }
    }
    Ok(())
}

/// Verify older assessments against their own retained inputs and receipts.
pub(super) fn verify(db: &Connection, record: &store::Record) -> Result<Value> {
    let body = &record.body;
    if record.reference.kind != "assessment" || record.reference.revision != 1 || body["completed"] != true {
        return Err(failure("Choose a completed assessment revision"));
    }
    let source: String = db.query_row(
        "SELECT invocation FROM versions WHERE kind='assessment' AND id=?1 AND revision=?2",
        rusqlite::params![record.reference.id, record.reference.revision],
        |r| r.get(0),
    )?;
    if !store::written_by(db, record, &source)? {
        return Err(failure(
            "Assessment record differs from its original written revision",
        ));
    }
    let cases = body["observations"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| failure("Assessment has no observed cases"))?;
    if body["format"].as_str() != Some("matched-behavior-v3") {
        return Err(failure("Unknown assessment format"));
    }
    let request = authorized_comparison(db, &source, body)?;
    if !body["interruption"].is_null() {
        return Err(failure(
            "Completed assessment cannot carry an interruption",
        ));
    }
    if cases.len() > MAX_ASSESSMENT_PROBES {
        return Err(failure(format!(
            "Assessment exceeds the maximum of {MAX_ASSESSMENT_PROBES} probes (got {})",
            cases.len()
        )));
    }
    if cases.len() != request.input.probes.len() {
        return Err(failure(
            "Assessment case count differs from the accepted operation",
        ));
    }
    validate_probes(&request.input.probes)?;
    let subject = &request.subject;
    let mut calls = BTreeSet::new();
    let mut matched_outputs = 0usize;
    let contract = FeatureContract::standard_ref();
    for (index, case) in cases.iter().enumerate() {
        let reference = case["matched_input"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
            .ok_or_else(|| failure("Missing shared input"))?;
        let fixed: Value = store::object(db, reference)?;
        verify_case(db, &request, index, case, &fixed)?;
        let appraisal: Appraisal = serde_json::from_value(fixed["appraisal"].clone())?;
        let variants = subject.arms(case["probe"]["include_no_character"] == true)?;
        let ordered_conditions =
            control::verify_arm_order(&record.reference.id, index, variants, case)?;
        let arms = case["arms"]
            .as_array()
            .filter(|a| a.len() == ordered_conditions.len())
            .ok_or_else(|| failure("A requested comparison arm is missing"))?;
        let original_reported_model = matches!(subject, Subject::ContextualResponse)
            .then(|| &case["origin"]["original_reported_model"]);
        let original_acp_agent: Option<String> = if matches!(subject, Subject::ContextualResponse) {
            if let Some(orig_receipt_digest) = case["origin"]["original_receipt"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
            {
                let orig_attempt: Value = store::object(db, orig_receipt_digest)?;
                if orig_attempt["stream_progress"]["wire"].as_str() == Some("acp_stdio")
                    || orig_attempt["audit"]["transport_profile"].as_str()
                        == Some(crate::provider::AccessMode::Acp.profile())
                {
                    Some(
                        orig_attempt["stream_progress"]["acp_agent"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                failure(
                                    "Original contextual ACP decision is missing stream_progress.acp_agent",
                                )
                            })?
                            .to_owned(),
                    )
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut parity = control::CaseControlParity::default();
        for (arm, condition) in arms.iter().zip(ordered_conditions) {
            let name = condition.name();
            let model = condition.package(&body["predecessor"], subject.candidate().map(|r| &r.body["model"]))?.unwrap_or(&Value::Null);
            let call = arm["invocation"]
                .as_str()
                .ok_or_else(|| failure("Comparison arm lacks a call"))?;
            if !calls.insert(call) || arm["arm"] != name || &arm["model"] != model {
                return Err(failure(
                    "Comparison arms must identify distinct calls and the corresponding packages",
                ));
            }
            let (actor,work,snapshot,receipt,output):(String,String,String,String,String)=db.query_row(
                "SELECT actor,work,snapshot,receipt,response FROM invocations WHERE id=?1 AND state='probe_complete'",[call],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            let input: Value = store::object(db, &snapshot)?;
            let attempt: Value = store::object(db, &receipt)?;
            let prompt = input["prompt"]
                .as_str()
                .ok_or_else(|| failure("Missing original comparison prompt"))?;
            let audit = &attempt["audit"];
            parity.observe_arm(
                &fixed,
                &attempt,
                original_reported_model,
                original_acp_agent.as_deref(),
            )?;
            store::verify_completion(
                db,
                call,
                &actor,
                &work,
                &snapshot,
                &output,
                &receipt,
                "probe_complete",
            )?;
            if work != request.work
                || input["purpose"] != "isolated_character_assessment"
                || audit["configuration_sha256"] != request.configuration
                || input["origin"] != case["origin"]
                || input["source_operation"] != body["source_operation"]
                || input["active_model"] != body["active_model"]
                || input["comparison_kind"] != body["comparison_kind"]
                || arm["state"] != "probe_complete"
                || arm.get("error").is_some()
                || arm["wire_sha256"] != audit["request_sha256"]
                || arm["reported_model"] != attempt["reported_model"]
                || (name == "no_character" && !arm["evaluation"].is_null())
            {
                return Err(failure(
                    "Comparison arm differs from its source operation or provider receipt",
                ));
            }
            let bytes = store::bytes(db, &output)?;
            if body["owner"] != actor
                || input["source_invocation"] != source
                || input["candidate"] != body["candidate"]
                || input["arm"] != name
                || &input["model"] != model
                || attempt["response_completed"] != true
                || audit["invocation_id"] != call
                || audit["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes())
                || response(&bytes)? != arm["response"]
            {
                return Err(failure(
                    "Comparison summary differs from its original provider call",
                ));
            }
            matched_outputs += usize::from(returned_output(db, call, &receipt, &attempt, &bytes)?);
            let package = if name == "no_character" { None } else {
                let digest = model.as_str().ok_or_else(|| failure("Numerical comparison arm has no character package"))?;
                Some(super::character_paths::package(db, digest, &actor)?)
            };
            let numbers = arm::Numerics::evaluate(
                condition,
                contract,
                package.as_ref(),
                &appraisal,
            )?;
            numbers.verify(model, &input["data"], arm)?;
            let prefix = fixed["instructions"]
                .as_str()
                .ok_or_else(|| failure("Missing common instructions"))?;
            let format = fixed["output_schema"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
                .ok_or_else(|| failure("Missing schema reference"))?;
            let order: Vec<String> = serde_json::from_value(input["data_order"].clone())?;
            if order != arm_data_order(&input["data"]) {
                return Err(failure(
                    "Comparison arm data_order differs from the canonical arm layout",
                ));
            }
            let rendered_data = render_arm_data(&input["data"], &order)?;
            let expected_data = numbers.data(&fixed["data"]);
            if fixed["data"].get("character").is_some()
                || fixed["data"].get("compass").is_some()
                || fixed["data"].get("unblinding").is_some()
                || input["data"]["situation"].get("personal_questions_then").is_some()
                || input["data"]["situation"]
                    .get("persona_appraisal_at_decision")
                    .is_some()
                || input["data"] != expected_data
                || input["matched_input"] != case["matched_input"]
                || prompt != format!("{prefix}{rendered_data}")
                || audit["schema_sha256"] != format
                || input["image_blobs"] != fixed["image_blobs"]
                || audit
                    .get("image_inputs")
                    .cloned()
                    .unwrap_or_else(|| json!([]))
                    != fixed["image_audit"]
                || arm["receipt"] != format!("object:{receipt}")
                || arm["returned_bytes"] != format!("object:{output}")
            {
                return Err(failure(
                    "Comparison arms do not match their shared inputs and retained receipts",
                ));
            }
        }
    }
    Ok(
        json!({"assessment":record.reference.handle(),"verified":true,"cases":cases.len(),"completed_arms":calls.len(),
            "provider_outputs":{"authorizing_choice_matched":request.author_output_matched,
                "arms_matched":matched_outputs,"arms_without_final_binding":calls.len()-matched_outputs}}),
    )
}

pub(super) struct Inputs {
    pub scenario: Value,
    pub resources: Vec<Value>,
    pub appraisal: Appraisal,
    pub images: Vec<(String, String)>,
    pub origin: Value,
    available_resources: Vec<Value>,
}

impl Inputs {
    pub(super) fn numerics(
        &self,
        condition: arm::Condition,
        contract: &FeatureContract,
        package: Option<&ModelPackage>,
    ) -> Result<arm::Numerics> {
        arm::Numerics::evaluate(condition, contract, package, &self.appraisal)
    }
}

/// The author can inspect exactly what both arms would get before spending a call.
/// The index and any retrospective appraisal text are not part of either arm's prompt.
pub fn inspect(db: &Connection, actor: &str, query: super::tools::ReplayInput) -> Result<Value> {
    let probe = Probe {
        replay_decision: Some(query.decision),
        situation: String::new(),
        references: query.references,
        appraisal: None,
        reappraisal: query.reappraisal,
        include_no_character: false,
        probe_role: None,
    };
    let persona: Persona = serde_json::from_value(store::required(db, "persona", actor)?.body)?;
    let (case, pair) = if query.own_baseline {
        let case = Subject::ContextualResponse.prepare(db, &persona, &probe)?;
        let package = context::model(db, &persona)?;
        let contract = FeatureContract::standard_ref();
        let mut pair = json!({"scope":"Preview only; no samples requested. Both retain the recorded facts and blinded twin compass outputs."});
        for &condition in Subject::ContextualResponse.arms(false)? {
            let numbers = case.numerics(condition, contract, Some(&package))?;
            pair[condition.name()] = numbers.data(&json!({}));
        }
        (case, Some(pair))
    } else {
        (prepare(db, actor, &probe, None)?, None)
    };
    let mut view = json!({
        "replay_projection": REPLAY_PROJECTION,
        "origin": case.origin,
        "situation": case.scenario,
        "resources": case.resources,
        "available_resources": case.available_resources,
        "appraisal": case.appraisal,
        "ordered_image_blobs": case.images,
        "fixed_control": control::matched_control_params(&persona)?,
    });
    if let Some(pair) = pair {
        view["numerical_control_preview"] = pair;
    }
    Ok(view)
}

fn is_exchange(kind: &Value) -> bool {
    matches!(
        kind.as_str(),
        Some("user_message" | "message" | "requirements_amended" | "invitation")
    )
}

/// Reconstruct correspondence from bodies actually visible to this call. A
/// reply address or a reference in an appraisal alone does not supply the text.
fn encounter_exchanges(
    snapshot: &Snapshot,
    supplied: &[context::SuppliedResource<'_>],
) -> Vec<Value> {
    // These are decisions or reviews communicated by other people. A tool
    // result, a later linked reply or another persona's model is a different
    // source and cannot become a shared fact through this projection.
    let received = |event: &Value| {
        is_exchange(&event["kind"])
            || (event["actor"] != snapshot.actor
                && matches!(
                    event["kind"].as_str(),
                    Some(
                        "asset_feedback"
                            | "user_acceptance"
                            | "contribution_proposal"
                            | "invitation_response"
                            | "commitment_changed"
                            | "handoff_offered"
                            | "handoff_resolved"
                            | "delivery"
                    )
                ))
    };
    let mut exchanges = Vec::new();
    let mut seen = BTreeSet::new();
    for e in tray::new_events(&snapshot.data)
        .iter()
        .filter(|e| received(e))
    {
        if let Some(reference) = e["experience"].as_str() {
            seen.insert(reference);
        }
        exchanges.push(json!({"from":e["actor"],"to":e["target"],"kind":e["kind"],"time":e["created"],
            "experience":e["experience"],"record":e["body"],"via":"inbox"}));
    }
    for (address, record) in context::reconsideration::operator_messages(snapshot) {
        if seen.insert(address) {
            exchanges.push(json!({
                "from": record["actor"],
                "to": record["target"],
                "kind": record["kind"],
                "time": record["time"],
                "experience": address,
                "record": record["body"],
                "via": "earlier_operator_turn",
            }));
        }
    }
    if !tray::has_context_recovery(&snapshot.data) {
        for record in tray::user_messages(&snapshot.data) {
            if record["body_not_supplied"] == true || record["body"].is_object() {
                continue;
            }
            let Some(address) = record["experience"].as_str() else {
                continue;
            };
            if !record["text"].is_string() || !seen.insert(address) {
                continue;
            }
            let to = record
                .get("target")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!(snapshot.actor));
            let kind = record
                .get("kind")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!("user_message"));
            let time = record
                .get("time")
                .filter(|v| !v.is_null())
                .or_else(|| record.get("created").filter(|v| !v.is_null()))
                .cloned()
                .unwrap_or(Value::Null);
            let mut body = serde_json::Map::new();
            body.insert("text".to_owned(), record["text"].clone());
            for opt in ["human_request", "reply_to", "delivery", "attachments"] {
                if let Some(val) = record.get(opt).filter(|v| !v.is_null()) {
                    body.insert(opt.to_owned(), val.clone());
                }
            }
            exchanges.push(json!({
                "from": record["actor"],
                "to": to,
                "kind": kind,
                "time": time,
                "experience": address,
                "record": Value::Object(body),
                "via": "earlier_operator_turn",
            }));
        }
    }
    for item in supplied {
        let record = &item.value["record"];
        let reference = &item.value["reference"];
        let Some(address) = reference
            .as_str()
            .filter(|s| s.starts_with("experience:event-"))
        else {
            continue;
        };
        if record["reference"] == *reference
            && record["work"] == snapshot.work
            && received(record)
            && record["body"].is_object()
            && seen.insert(address)
        {
            exchanges.push(json!({"from":record["actor"],"to":record["target"],"kind":record["kind"],
                "time":record["time"],"experience":address,"record":record["body"],"via":"supplied_resource"}));
        }
    }
    exchanges.sort_by_key(|e| {
        let sequence = e["experience"]
            .as_str()
            .and_then(|s| s.strip_prefix("experience:event-"))
            .and_then(|s| s.strip_suffix("@1"))
            .and_then(|n| n.parse::<u64>().ok());
        (e["time"].as_i64(), sequence)
    });
    exchanges
}

fn prepare(
    db: &Connection,
    actor: &str,
    probe: &Probe,
    baseline_control: Option<&Persona>,
) -> Result<Inputs> {
    prepare_for_projection(db, actor, probe, baseline_control, REPLAY_PROJECTION)
}

fn prepare_for_projection(
    db: &Connection,
    actor: &str,
    probe: &Probe,
    baseline_control: Option<&Persona>,
    projection: u64,
) -> Result<Inputs> {
    if let Some(app) = &probe.appraisal {
        check_appraisal_leaks(db, app)?;
    }
    if let Some(reapp) = &probe.reappraisal {
        check_appraisal_leaks(db, reapp)?;
    }
    let mut available_resources = Vec::new();
    let (scenario, resources, appraisal, origin) = if let Some(reference) = &probe.replay_decision {
        if !probe.situation.trim().is_empty() {
            return Err(failure("A replay uses the frozen situation. Omit situation or use a separate hypothetical probe"));
        }
        let meta = experience::metadata(db, Some(actor), reference)?;
        let call = meta["invocation"]
            .as_str()
            .filter(|_| meta["kind"] == "accepted_decision")
            .ok_or_else(|| failure("Replay requires one of your accepted decisions"))?;
        // Authenticate the accepted source, including its ordered input and any
        // declared final output. The original answer is not part of the case.
        let accepted = super::provider_evidence::accepted(db, actor, call, true)?;
        let source = &accepted.input_digest;
        let receipt = &accepted.receipt_digest;
        let snapshot = &accepted.snapshot;
        if snapshot.model.is_none() || tray::has_context_recovery(&snapshot.data) {
            return Err(failure(
                "Replay requires an ordinary, full-context decision made with an active character",
            ));
        }
        let data = &snapshot.data;
        let attempt: Value = store::object(db, receipt)?;
        let audit = &attempt["audit"];
        let compass = tray::compass(data).ok_or_else(|| {
            failure("Replay requires a decision made with a canonical Tray 1 compass")
        })?;
        let (appraisal, supplied_evaluation_ref) = if compass["basis"].as_str() == Some("contextual") {
            let weather_ref = compass["weather"]["reference"]
                .as_str()
                .ok_or_else(|| failure("Contextual compass missing weather reference"))?;
            let digest = weather_ref
                .strip_prefix("object:")
                .ok_or_else(|| failure("Invalid contextual weather reference"))?;
            let retained: Evaluation = store::object(db, digest)?;
            (retained.appraisal, json!(weather_ref))
        } else {
            let model = snapshot
                .model
                .as_deref()
                .ok_or_else(|| failure("Missing active model on replay snapshot"))?;
            let package = super::character_paths::package(db, model, &snapshot.actor)?;
            let base_eval = package
                .evaluate(FeatureContract::standard_ref(), &Appraisal::default())
                .map_err(failure)?;
            let base_digest = crate::persona_model::digest(&base_eval).map_err(failure)?;
            (
                Appraisal::default(),
                json!(format!("object:{base_digest}")),
            )
        };
        if probe
            .appraisal
            .as_ref()
            .is_some_and(|chosen| *chosen != appraisal)
        {
            return Err(failure(
                "Replay preserves the original appraisal by default. Choose reappraisal for an explicitly retrospective comparison",
            ));
        }
        let work_view = &data["work"];
        let brief = &work_view["record"];
        let mut available = context::supplied_resources(data);
        available.extend(encounter::peer_reports(snapshot));
        let events = encounter_exchanges(snapshot, &available);
        let mut scenario = json!({"activity":brief["kind"],"original_need":brief["original_need"],"amendments":brief["amendments"],
            "incoming_exchanges":events});
        if let Some(materials) = brief.get("materials") {
            scenario["materials"] = materials.clone();
        }
        let continuity = tray::decision_continuity(data);
        if let Some(note) = tray::working_note(data).and_then(scrub_character_leak_text) {
            scenario["prior_working_note"] = json!({"author": actor, "text": note});
        }
        if continuity["last_reply_to_user"].is_object() {
            scenario["previous_message_to_user"] = continuity["last_reply_to_user"].clone();
        }
        let user_msgs = tray::user_messages(data);
        if !user_msgs.is_empty() {
            scenario["user_messages"] = json!(user_msgs);
        }
        encounter::decision_position(snapshot, &mut scenario)?;
        let results = encounter::command_results(snapshot);
        if !results.is_empty() {
            scenario["local_command_results"] = json!(results);
        }
        available_resources = encounter::resource_choices(&available);
        let mut filtered = Vec::with_capacity(available_resources.len());
        for item in available_resources {
            let leaked = item["reference"]
                .as_str()
                .map(|r| is_isolated_leak_reference(db, r))
                .transpose()?
                .unwrap_or(false);
            if !leaked {
                filtered.push(item);
            }
        }
        available_resources = filtered;
        let observations = encounter::edition_feedback(snapshot)?;
        if !observations.is_empty() {
            scenario["edition_feedback"] = json!(observations);
        }
        if projection >= 20 {
            let completions = encounter::workcell_completions(db, snapshot, &available)?;
            if !completions.is_empty() {
                scenario["delegated_workcell_results"] = json!(completions);
            }
            let rejections = encounter::runtime_rejections(snapshot, &available);
            let mut safe_rejections = Vec::with_capacity(rejections.len());
            for item in rejections {
                let leaked = item["experience"]
                    .as_str()
                    .map(|r| is_isolated_leak_reference(db, r))
                    .transpose()?
                    .unwrap_or(false);
                if !leaked {
                    safe_rejections.push(item);
                }
            }
            if !safe_rejections.is_empty() {
                scenario["runtime_rejections"] = json!(safe_rejections);
            }
        }
        let mut resources = Vec::new();
        for r in &probe.references {
            check_isolated_reference(db, r)?;
            let supplied = available
                .iter()
                .filter(|source| source.value["reference"] == *r)
                .collect::<Vec<_>>();
            if supplied.is_empty() {
                return Err(failure(format!(
                    "{r} was not supplied as a resource body to the original decision"
                )));
            }
            // Preserve all distinct excerpts when the same resource was read more than once.
            for source in supplied {
                let mut item = source.value.clone();
                encounter::attribute_view(source, &mut item);
                if let Some(metadata) = source.shared_metadata {
                    item["metadata"] = metadata.clone();
                }
                if let Some(image) = item["image_blob"].as_str() {
                    if !snapshot
                        .image_blobs
                        .iter()
                        .any(|(digest, mime)| digest == image && item["mime"] == *mime)
                    {
                        return Err(failure(
                            "This resource's image was absent from the original provider input",
                        ));
                    }
                }
                if !resources.contains(&item) {
                    resources.push(item);
                }
            }
        }
        let mut origin = json!({"kind":"prior_encounter","decision":reference,"original_input":format!("object:{source}"),
            "original_receipt":format!("object:{receipt}"),"original_reported_model":attempt["reported_model"],
            "original_reported_effort":attempt["reported_effort"],"original_prompt_sha256":audit["prompt_sha256"],
            "work":snapshot.work,"brief":work_view["reference"],"supplied_evaluation":supplied_evaluation_ref});
        if let Some(persona) = baseline_control {
            origin["common_response_control"] = control::sources(db, persona, &accepted, &attempt)?;
        }
        let appraisal = if let Some(alternate) = &probe.reappraisal {
            if probe.appraisal.is_some() || alternate.reconsideration.is_some() {
                return Err(failure("For a retrospective comparison choose reappraisal alone; there is no live expiry or later selection"));
            }
            // Do not turn pointers, later diagnoses or candidate intent into facts of the original encounter.
            let mut sources = BTreeSet::new();
            sources.insert(work_view["reference"].as_str());
            sources.extend(
                tray::new_events(data)
                    .iter()
                    .map(|e| e["experience"].as_str()),
            );
            sources.extend(available.iter().map(|s| s.value["reference"].as_str()));
            sources.extend(
                context::reconsideration::operator_messages(snapshot).map(|(r, _)| Some(r)),
            );
            sources.extend(
                tray::user_messages(data)
                    .iter()
                    .filter(|r| {
                        r["body_not_supplied"] != true
                            && !r["body"].is_object()
                            && r["text"].is_string()
                    })
                    .map(|r| r["experience"].as_str()),
            );
            for feature in alternate.features.values() {
                let grounded = |r: &String| sources.contains(&Some(r.as_str()));
                if feature.value.is_some() && feature.evidence.is_empty() || !feature.evidence.iter().all(grounded) {
                    return Err(failure("Ground reappraisal in the original brief, an event observed then, or a resource body supplied then; later evidence belongs to a different situation"));
                }
            }
            origin["kind"] = json!("prior_encounter_reappraised");
            origin["appraisal_at_encounter"] = json!(appraisal);
            // The interpretation is retained with the authorizing probe, not added to the shared situation.
            alternate.clone()
        } else { appraisal };
        (scenario, resources, appraisal, origin)
    } else {
        if probe.reappraisal.is_some() { return Err(failure("A retrospective reappraisal requires an exact replay_decision")); }
        if probe.situation.trim().is_empty() {
            return Err(failure(
                "Describe a hypothetical situation or specify an accepted decision to replay",
            ));
        }
        let appraisal = probe
            .appraisal
            .clone()
            .ok_or_else(|| failure("A hypothetical probe requires its own appraisal"))?;
        for r in &probe.references {
            check_isolated_reference(db, r)?;
        }
        let resources = probe
            .references
            .iter()
            .map(|r| context::read_for(db, Some(actor), r, None, None))
            .collect::<Result<_>>()?;
        (
            json!(probe.situation),
            resources,
            appraisal,
            json!({"kind":"hypothetical"}),
        )
    };
    operations::check_appraisal(db, &appraisal)?;
    let images = resource_images(&resources);
    Ok(Inputs {
        scenario,
        resources,
        appraisal,
        images,
        origin,
        available_resources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blind_twin_leak_filter_blocks_homeostasis_proposal_and_friction_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |_| Ok(())).expect("create store");
        let db = &store.db;

        let proposal_payload = json!({
            "rfc_id": "rfc-abc-100",
            "fingerprint": "abcdef0123456789",
            "actor": "maya",
            "trigger_kind": "workcell_failure",
            "source_organ": "antigravity",
            "proposed_action": "failover_and_harden",
            "evidence_event_seqs": [1, 2, 3],
            "feature_contract_digest": "contract-digest",
            "input_axes": 18,
            "output_axes": 12,
            "model_digest": "deadbeef",
            "model_numerical_digest": "cafebabe",
            "organ_switch_invariant": true,
            "created_unix": 100,
            "rationale": "model identity embedded"
        });
        let proposal_digest = store::put(db, &proposal_payload).expect("put proposal");
        let proposal_seq = store::event(
            db,
            "w1",
            "maya",
            "evolution_forge",
            super::super::homeostasis::PROPOSAL_EVENT_KIND,
            &proposal_payload,
            None,
        )
        .expect("insert proposal event");

        let friction_payload = json!({
            "work": "w1",
            "actor": "maya",
            "target": "homeostasis_monitor",
            "kind": "workcell_failure",
            "organ": "antigravity",
            "code": "workcell_failure",
            "detail": "failed attempt",
            "occurred_unix": 101
        });
        let friction_digest = store::put(db, &friction_payload).expect("put friction");
        let friction_seq = store::event(
            db,
            "w1",
            "maya",
            "homeostasis_monitor",
            super::super::homeostasis::FRICTION_EVENT_KIND,
            &friction_payload,
            None,
        )
        .expect("insert homeostasis.friction event");

        let plain_friction_payload = json!({"note": "friction event"});
        let plain_friction_digest = store::put(db, &plain_friction_payload).expect("put plain");
        let plain_friction_seq = store::event(
            db,
            "w1",
            "maya",
            "runtime",
            "friction",
            &plain_friction_payload,
            None,
        )
        .expect("insert friction event");

        let normal_payload = json!({"text": "Hello from the user"});
        let normal_digest = store::put(db, &normal_payload).expect("put normal");
        let normal_seq = store::event(
            db,
            "w1",
            "operator",
            "maya",
            "user_message",
            &normal_payload,
            None,
        )
        .expect("insert user_message");

        // All homeostasis.proposal / homeostasis.friction / friction events & objects are blocked.
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{proposal_seq}@1"))
                .expect("check proposal seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{proposal_digest}"))
                .expect("check proposal obj")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{friction_seq}@1"))
                .expect("check homeostasis.friction seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{friction_digest}"))
                .expect("check homeostasis.friction obj")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{plain_friction_seq}@1"))
                .expect("check friction seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{plain_friction_digest}"))
                .expect("check friction obj")
        );

        // Normal user messages remain allowed.
        assert!(
            !is_isolated_leak_reference(db, &format!("experience:event-{normal_seq}@1"))
                .expect("check normal seq")
        );
        assert!(
            !is_isolated_leak_reference(db, &format!("object:{normal_digest}"))
                .expect("check normal obj")
        );
    }

    #[test]
    fn blind_twin_leak_filter_closes_asset_read_experience_call_prefixes_and_binary_objects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store::Store::create(dir.path(), |_| Ok(())).expect("create store");
        let db = &st.db;

        // 1. Non-event experience:<call>@1 is unconditionally blocked even when the decision had no character ops.
        let clean_decision = json!({
            "version": 5,
            "invocation": "call-clean-1",
            "operations": [],
            "maintenance": { "kind": "no_change" },
            "next_model": { "kind": "preserve" },
            "next_context": { "references": [] }
        });
        let clean_dec_digest = store::put(db, &clean_decision).expect("put clean decision");
        let snap_digest = store::put(db, &json!({"snap": 1})).expect("put snap");
        db.execute(
            "INSERT INTO invocations VALUES('call-clean-1','w1','maya','accepted',?1,?2,NULL,1,1)",
            rusqlite::params![snap_digest, clean_dec_digest],
        )
        .expect("insert invocation");
        assert!(
            is_isolated_leak_reference(db, "experience:call-clean-1@1")
                .expect("check experience:call")
        );
        assert!(
            is_isolated_leak_reference(db, "experience:call-unknown@1")
                .expect("check unknown experience:call")
        );

        // 2. New leak prefixes & versioned kinds: participation:, decision_effects:, provider_completion:.
        for (kind, id) in [
            ("participation", "w1/maya"),
            ("decision_effects", "call-clean-1"),
            ("provider_completion", "call-clean-1"),
        ] {
            let written = store::write(db, kind, id, 0, &json!({ "kind": kind }), None)
                .expect("write version");
            assert!(
                is_isolated_leak_reference(db, &written.handle()).expect("check handle prefix"),
                "expected handle {} to be blocked",
                written.handle()
            );
            assert!(
                is_isolated_leak_reference(db, &format!("object:{}", written.digest))
                    .expect("check versioned digest"),
                "expected digest for kind {kind} to be blocked"
            );
        }

        // 3. persona.create tool_result & character_input_unverified event blocked.
        let create_res = store::put(db, &json!({ "persona": "new_p" })).expect("put create res");
        let create_seq = store::event(
            db,
            "w1",
            "maya",
            "maya",
            "tool_result",
            &json!({ "operation": "op-create", "tool": "persona.create", "result": format!("object:{create_res}") }),
            None,
        )
        .expect("insert persona.create tool_result");
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{create_seq}@1"))
                .expect("check persona.create seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{create_res}"))
                .expect("check persona.create result")
        );

        let unverified_payload = json!({ "reason": "compass mismatch" });
        let unverified_digest = store::put(db, &unverified_payload).expect("put unverified");
        let unverified_seq = store::event(
            db,
            "w1",
            "runtime",
            "maya",
            "character_input_unverified",
            &unverified_payload,
            None,
        )
        .expect("insert character_input_unverified");
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{unverified_seq}@1"))
                .expect("check unverified seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{unverified_digest}"))
                .expect("check unverified obj")
        );

        // 4. asset.read tool_result inspecting leaked targets (candidate, model package, experience:<call>) vs normal asset.
        let model_pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: FeatureContract::standard_digest().to_owned(),
            predecessor: None,
            hidden_units: 0,
            parameters: Vec::new(),
            intent: "test model".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let model_digest = store::put(db, &model_pkg).expect("put model");

        let leaked_cand_read = store::put(
            db,
            &json!({
                "reference": "candidate:cand-7@1",
                "record": { "owner": "maya", "model": model_digest },
            }),
        )
        .expect("put leaked candidate read");
        let leaked_cand_body = json!({
            "operation": "op-r1",
            "tool": "asset.read",
            "result": format!("object:{leaked_cand_read}"),
        });
        let leaked_cand_ev_digest = store::put(db, &leaked_cand_body).expect("put ev");
        let leaked_cand_seq =
            store::event(db, "w1", "maya", "maya", "tool_result", &leaked_cand_body, None)
                .expect("insert asset.read candidate event");

        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{leaked_cand_seq}@1"))
                .expect("check asset.read candidate seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{leaked_cand_ev_digest}"))
                .expect("check asset.read candidate ev digest")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{leaked_cand_read}"))
                .expect("check asset.read candidate result digest")
        );

        let leaked_model_read = store::put(
            db,
            &json!({
                "reference": format!("object:{model_digest}"),
                "text": "{}",
            }),
        )
        .expect("put leaked model read");
        let leaked_model_seq = store::event(
            db,
            "w1",
            "maya",
            "maya",
            "tool_result",
            &json!({
                "operation": "op-r2",
                "tool": "asset.read",
                "result": format!("object:{leaked_model_read}"),
            }),
            None,
        )
        .expect("insert asset.read model event");
        assert!(
            is_isolated_leak_reference(db, &format!("experience:event-{leaked_model_seq}@1"))
                .expect("check asset.read model seq")
        );
        assert!(
            is_isolated_leak_reference(db, &format!("object:{leaked_model_read}"))
                .expect("check asset.read model result")
        );

        // Normal asset.read of an ordinary shared asset remains allowed.
        let normal_asset_read = store::put(
            db,
            &json!({
                "reference": "asset:spec-1@1",
                "metadata": { "path": "docs/spec.md", "owner": "maya" },
                "text": "Specification text",
            }),
        )
        .expect("put normal asset read");
        let normal_read_seq = store::event(
            db,
            "w1",
            "maya",
            "maya",
            "tool_result",
            &json!({
                "operation": "op-r3",
                "tool": "asset.read",
                "result": format!("object:{normal_asset_read}"),
            }),
            None,
        )
        .expect("insert normal asset.read event");
        assert!(
            !is_isolated_leak_reference(db, &format!("experience:event-{normal_read_seq}@1"))
                .expect("normal asset.read seq allowed")
        );
        assert!(
            !is_isolated_leak_reference(db, &format!("object:{normal_asset_read}"))
                .expect("normal asset.read result allowed")
        );

        // 5. Non-JSON binary objects do not break json_extract queries (json_valid guard).
        let bin_digest = store::put_bytes(db, "application/octet-stream", b"\x89PNG\r\n\x1a\n\xff\xfe")
            .expect("put binary");
        assert!(
            !is_isolated_leak_reference(db, &format!("object:{bin_digest}"))
                .expect("binary object safely checked")
        );
    }

    #[test]
    fn decision_value_and_rejection_filters_cover_db_digests_persona_create_and_runtime_texts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store::Store::create(dir.path(), |_| Ok(())).expect("create store");
        let db = &st.db;

        let model_pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: FeatureContract::standard_digest().to_owned(),
            predecessor: None,
            hidden_units: 0,
            parameters: Vec::new(),
            intent: "test model".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let model_digest = store::put(db, &model_pkg).expect("put model");

        // persona.create flagged even without DB.
        assert!(decision_value_has_character_leak(&json!({
            "operations": [{ "id": "op1", "tool": "persona.create", "input": {} }],
            "maintenance": { "kind": "no_change" },
            "next_model": { "kind": "preserve" },
        })));

        // object:<ModelPackage> in asset.read op or next_context.references caught when DB is available.
        let dec_reading_model = json!({
            "operations": [{ "id": "op1", "tool": "asset.read", "input": { "reference": format!("object:{model_digest}") } }],
            "maintenance": { "kind": "no_change" },
            "next_model": { "kind": "preserve" },
            "next_context": { "references": [] }
        });
        let mut visited = BTreeSet::new();
        assert!(
            decision_value_has_character_leak_with_db(db, &dec_reading_model, &mut visited)
                .expect("db check decision")
        );

        // Runtime character & appraisal rejection texts caught; ordinary errors allowed.
        for leak_reason in [
            "candidate owner or predecessor mismatch",
            "read a completed comparative assessment before activating a revision",
            "Give your reason for using baseline instead of a situational appraisal",
            "Choose baseline when all situational features are unknown",
            "Read the updated development question and supply its latest handle in current_development when activating",
            "rollback requires exact current model and reason",
        ] {
            assert!(
                rejection_reason_has_character_leak(leak_reason),
                "expected leak detection for: {leak_reason}"
            );
        }
        assert!(!rejection_reason_has_character_leak(
            "workspace.edit requires non-empty old_text"
        ));

        // Working-note scrubbing removes leaking lines while keeping clean notes verbatim.
        assert_eq!(
            scrub_character_leak_text("Verify API pagination edge cases."),
            Some("Verify API pagination edge cases.".to_owned())
        );
        assert_eq!(
            scrub_character_leak_text("Verify API pagination.\nNext: inspect candidate:c1@1."),
            Some("Verify API pagination.".to_owned())
        );
        assert_eq!(
            scrub_character_leak_text("Run persona.assess on candidate:c1@1 before activating."),
            None
        );
    }

    #[test]
    fn encounter_exchanges_handles_compact_user_messages_without_null_fields() {
        let snap = Snapshot {
            contract_object: "0".repeat(64),
            invocation: "call-1".to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: "w1".to_owned(),
            actor: "maya".to_owned(),
            epoch: 2,
            model: Some("deadbeef".to_owned()),
            cursor: 10,
            observation_through: 10,
            work_delivery_head: None,
            data: json!({
                "tray_2_commission": {
                    "new_events": [],
                    "user_messages": [
                        {
                            "experience": "experience:event-5@1",
                            "seq": 5,
                            "actor": "operator",
                            "created": 1700000005,
                            "text": "Please preserve the dark theme.",
                            "reply_to": "experience:event-2@1"
                        },
                        {
                            "reference": "experience:event-8@1",
                            "work": "w1",
                            "actor": "operator",
                            "target": "maya",
                            "kind": "user_message",
                            "time": 1700000008,
                            "invocation": null,
                            "source": "object:abc",
                            "body": { "text": "Legacy envelope message." }
                        }
                    ]
                }
            }),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        };

        let exchanges = encounter_exchanges(&snap, &[]);
        assert_eq!(exchanges.len(), 2);

        // Compact user_message projected cleanly with zero null fields.
        assert_eq!(exchanges[0]["from"], json!("operator"));
        assert_eq!(exchanges[0]["to"], json!("maya"));
        assert_eq!(exchanges[0]["kind"], json!("user_message"));
        assert_eq!(exchanges[0]["time"], json!(1700000005));
        assert_eq!(exchanges[0]["experience"], json!("experience:event-5@1"));
        assert_eq!(
            exchanges[0]["record"],
            json!({
                "text": "Please preserve the dark theme.",
                "reply_to": "experience:event-2@1",
            })
        );
        assert_eq!(exchanges[0]["via"], json!("earlier_operator_turn"));

        // Legacy envelope continues to work identically.
        assert_eq!(exchanges[1]["experience"], json!("experience:event-8@1"));
        assert_eq!(exchanges[1]["time"], json!(1700000008));
        assert_eq!(
            exchanges[1]["record"],
            json!({ "text": "Legacy envelope message." })
        );
    }

    #[test]
    fn validate_probes_enforces_max_cap_and_rejects_duplicates() {
        let make_probe = |text: &str| Probe {
            situation: text.to_owned(),
            appraisal: Some(Appraisal::default()),
            reappraisal: None,
            references: Vec::new(),
            replay_decision: None,
            include_no_character: false,
            probe_role: None,
        };
        let twelve: Vec<Probe> = (0..MAX_ASSESSMENT_PROBES)
            .map(|i| make_probe(&format!("Case {i}")))
            .collect();
        validate_probes(&twelve).expect("12 distinct probes pass");

        let thirteen: Vec<Probe> = (0..=MAX_ASSESSMENT_PROBES)
            .map(|i| make_probe(&format!("Case {i}")))
            .collect();
        assert!(validate_probes(&thirteen).is_err());

        let dup = vec![make_probe("Same"), make_probe("Same")];
        assert!(validate_probes(&dup).is_err());
    }

    #[test]
    fn verify_end_to_end_remote_endpoint_acp_web_search_and_wire_parity() {
        use crate::neural::protocol::PersonaOrigin;
        use crate::provider::{
            AccessMode, AccountBindingReference, CapabilityEvidence, CredentialReference,
            DirectSettings, SecretReference,
        };

        fn build_and_verify(
            mode: AccessMode,
            mutate_arm1: impl FnOnce(&mut Value),
            mutate_arm2: impl FnOnce(&mut Value),
        ) -> Result<Value> {
            let dir = tempfile::tempdir().expect("tempdir");
            let st = store::Store::create(dir.path(), |_| Ok(())).expect("create store");
            let db = &st.db;
            let contract = FeatureContract::standard_ref();

            let mut pkg = ModelPackage {
                version: 1,
                persona: "maya".to_owned(),
                contract: FeatureContract::standard_digest().to_owned(),
                predecessor: None,
                hidden_units: 0,
                parameters: Vec::new(),
                intent: "initial character".to_owned(),
                evidence: vec!["experience:event-1@1".to_owned()],
            };
            pkg.canonicalize();
            let model_digest = store::put(db, &pkg).expect("put model");

            let provider = DirectSettings {
                mode,
                model: "qwen3-32b".to_owned(),
                effort: "medium".to_owned(),
                max_output_tokens: None,
                endpoint_url: (mode == AccessMode::RemoteEndpoint)
                    .then(|| "https://gpu.example.com/v1".to_owned()),
                custom_headers: BTreeMap::new(),
                acp_agent: (mode == AccessMode::Acp).then(|| "auto".to_owned()),
                credentials: CredentialReference::ApiKey {
                    key_env: SecretReference {
                        env: "TEST_API_KEY".to_owned(),
                    },
                    account_env: SecretReference {
                        env: "TEST_ACCOUNT".to_owned(),
                    },
                },
                evidence: CapabilityEvidence {
                    mode,
                    model: "qwen3-32b".to_owned(),
                    efforts: BTreeSet::new(),
                    account_env: AccountBindingReference::Environment(SecretReference {
                        env: "TEST_ACCOUNT".to_owned(),
                    }),
                    account_sha256: "0".repeat(64),
                    transport_profile: mode.profile().to_owned(),
                    catalog_evidence_sha256: None,
                    structured_output_evidence_sha256: None,
                },
            };
            let config_sha = provider.configuration_sha256().expect("config sha");
            let persona = Persona {
                id: "maya".to_owned(),
                label: "Maya".to_owned(),
                seed: "seed".to_owned(),
                seed_author: "operator".to_owned(),
                origin: PersonaOrigin::FreshSeed,
                model: Some(model_digest.clone()),
                epoch: 1,
                lifecycle: "active".to_owned(),
                provider,
            };
            store::write(db, "persona", "maya", 0, &persona, None).expect("write persona");

            let base_eval = pkg
                .evaluate(contract, &Appraisal::default())
                .expect("base eval");
            let compass = crate::persona_model::projection::tray_1_compass(
                &pkg,
                contract,
                1,
                &base_eval,
                None,
                "baseline",
                &[],
                None,
                None,
            );
            let contract_obj =
                store::put_bytes(db, "text/plain; charset=utf-8", b"CONTRACT").expect("contract");
            let auth_snapshot = Snapshot {
                contract_object: contract_obj,
                invocation: "call-auth".to_owned(),
                persona_revision: 1,
                participation_revision: 1,
                work: "w1".to_owned(),
                actor: "maya".to_owned(),
                epoch: 1,
                model: Some(model_digest.clone()),
                cursor: 0,
                observation_through: 0,
                work_delivery_head: None,
                data: json!({ "tray_1_compass": compass }),
                data_order: vec!["tray_1_compass".to_owned()],
                nested_data_order: BTreeMap::new(),
                supplied_references: Vec::new(),
                tool_names: Vec::new(),
                image_blobs: Vec::new(),
            };
            let auth_snap_digest = store::put(db, &auth_snapshot).expect("put auth snap");
            let auth_prompt = context::prompt(db, &auth_snapshot).expect("auth prompt");
            let auth_attempt = json!({
                "response_completed": true,
                "reported_model": "qwen3-32b",
                "audit": {
                    "invocation_id": "call-auth",
                    "prompt_sha256": crate::store::sha256_bytes(auth_prompt.as_bytes()),
                    "configuration_sha256": config_sha,
                    "image_inputs": [],
                }
            });
            let auth_receipt_digest = store::put(db, &auth_attempt).expect("put auth receipt");

            let probe = Probe {
                situation: "User asks for a risky shortcut.".to_owned(),
                appraisal: Some(Appraisal::default()),
                reappraisal: None,
                references: Vec::new(),
                replay_decision: None,
                include_no_character: false,
                probe_role: Some("target_case".to_owned()),
            };
            let assess_input = AssessModel {
                candidate: None,
                active_model: Some(model_digest.clone()),
                control: None,
                probes: vec![probe.clone()],
            };
            let auth_decision = json!({
                "invocation": "call-auth",
                "operations": [{
                    "id": "op1",
                    "tool": "persona.assess",
                    "input": assess_input,
                }]
            });
            let auth_decision_digest = store::put(db, &auth_decision).expect("put auth decision");
            db.execute(
                "INSERT INTO invocations VALUES('call-auth','w1','maya','accepted',?1,?2,?3,1,1)",
                rusqlite::params![auth_snap_digest, auth_decision_digest, auth_receipt_digest],
            )
            .expect("insert auth invocation");
            store::write(
                db,
                "provider_completion",
                "call-auth",
                0,
                &json!({
                    "actor": "maya",
                    "work": "w1",
                    "invocation": "call-auth",
                    "response": format!("object:{auth_decision_digest}"),
                    "snapshot": format!("object:{auth_snap_digest}"),
                    "receipt": format!("object:{auth_receipt_digest}"),
                    "disposition": "responded",
                }),
                Some("call-auth"),
            )
            .expect("write auth completion");
            store::write(
                db,
                "character_use",
                "call-auth",
                0,
                &json!({
                    "owner": "maya",
                    "snapshot": format!("object:{auth_snap_digest}"),
                    "provider_receipt": format!("object:{auth_receipt_digest}"),
                    "response": format!("object:{auth_decision_digest}"),
                    "package": model_digest,
                }),
                Some("call-auth"),
            )
            .expect("write character_use");

            let schema_digest = store::put(db, &schema()).expect("put schema");
            let control_params = control::matched_control_params(&persona).expect("control params");
            let fixed_data = json!({
                "situation": probe.situation,
                "resources": [],
                "output_meanings": contract.outputs,
            });
            let matched_body = json!({
                "data": fixed_data,
                "instructions": INSTRUCTIONS,
                "appraisal": Appraisal::default(),
                "replay_projection": REPLAY_PROJECTION,
                "output_schema": format!("object:{schema_digest}"),
                "image_blobs": [],
                "image_audit": [],
                "provider_model": persona.provider.model,
                "reasoning_effort": persona.provider.effort,
                "tool_specs": control_params["tool_specs"],
                "tool_specs_digest": control_params["tool_specs_digest"],
                "temperature": control_params["temperature"],
                "presence_penalty": control_params["presence_penalty"],
                "seed": control_params["seed"],
                "configuration_sha256": control_params["configuration_sha256"],
            });
            let matched_digest = store::put(db, &matched_body).expect("put matched");

            let assessment_id = "assessment-test01";
            let variants = [arm::Condition::Active, arm::Condition::Omitted];
            let (assignments, unblinding) =
                control::blind_arm_presentation(assessment_id, 0, &variants);

            let mut mutate_first = Some(mutate_arm1);
            let mut mutate_second = Some(mutate_arm2);
            let mut arms_json = Vec::new();
            for (idx, slot) in assignments.into_iter().enumerate() {
                let call = format!("probe-test-{idx}");
                let cond = slot.condition;
                let name = cond.name();
                let arm_pkg = (cond != arm::Condition::Omitted).then_some(&pkg);
                let model_val = if arm_pkg.is_some() {
                    json!(model_digest)
                } else {
                    Value::Null
                };
                let numbers = arm::Numerics::evaluate(
                    cond,
                    contract,
                    arm_pkg,
                    &Appraisal::default(),
                )
                .expect("eval arm");
                let arm_data = numbers.data(&fixed_data);
                let order = arm_data_order(&arm_data);
                let rendered = render_arm_data(&arm_data, &order).expect("render arm");
                let arm_prompt = format!("{INSTRUCTIONS}{rendered}");

                let arm_snap = json!({
                    "purpose": "isolated_character_assessment",
                    "source_invocation": "call-auth",
                    "source_operation": "op1",
                    "comparison_kind": "current_character",
                    "active_model": model_digest,
                    "candidate": null,
                    "arm": name,
                    "model": model_val,
                    "prompt": arm_prompt,
                    "data": arm_data,
                    "data_order": order,
                    "matched_input": format!("object:{matched_digest}"),
                    "image_blobs": [],
                    "origin": { "kind": "hypothetical" },
                });
                let arm_snap_digest = store::put(db, &arm_snap).expect("put arm snap");
                let arm_resp = json!({
                    "judgment": "Decline the risky shortcut and verify safely.",
                    "proposed_action": "Run the standard test suite first.",
                    "communication": "I will run the full check before changing production.",
                    "remaining_uncertainty": "Exact deployment window.",
                });
                let arm_output_digest = store::put(db, &arm_resp).expect("put arm output");

                let mut arm_attempt = json!({
                    "response_completed": true,
                    "reported_model": if mode == AccessMode::Acp { "acp/claude:sonnet" } else { "qwen3-32b" },
                    "audit": {
                        "invocation_id": call,
                        "prompt_sha256": crate::store::sha256_bytes(arm_prompt.as_bytes()),
                        "schema_sha256": schema_digest,
                        "request_sha256": format!("req-{idx}"),
                        "configuration_sha256": config_sha,
                        "instructions_sha256": "instr-sha",
                        "temperature": control_params["temperature"],
                        "presence_penalty": control_params["presence_penalty"],
                        "wire_reasoning_effort": "medium",
                        "enable_thinking": true,
                        "max_output_tokens": 2048,
                        "transport_profile": mode.profile(),
                        "image_inputs": [],
                    }
                });
                if mode == AccessMode::Acp {
                    arm_attempt["stream_progress"] = json!({
                        "wire": "acp_stdio",
                        "acp_agent": "claude",
                    });
                }
                match idx {
                    0 => {
                        if let Some(m) = mutate_first.take() {
                            m(&mut arm_attempt);
                        }
                    }
                    1 => {
                        if let Some(m) = mutate_second.take() {
                            m(&mut arm_attempt);
                        }
                    }
                    _ => {}
                }
                let arm_receipt_digest = store::put(db, &arm_attempt).expect("put arm receipt");
                db.execute(
                    "INSERT INTO invocations VALUES(?1,'w1','maya','probe_complete',?2,?3,?4,1,1)",
                    rusqlite::params![call, arm_snap_digest, arm_output_digest, arm_receipt_digest],
                )
                .expect("insert probe invocation");
                store::write(
                    db,
                    "provider_completion",
                    &call,
                    0,
                    &json!({
                        "actor": "maya",
                        "work": "w1",
                        "invocation": call,
                        "response": format!("object:{arm_output_digest}"),
                        "snapshot": format!("object:{arm_snap_digest}"),
                        "receipt": format!("object:{arm_receipt_digest}"),
                        "disposition": "probe_complete",
                    }),
                    Some(&call),
                )
                .expect("write probe completion");
                arms_json.push(json!({
                    "blind_label": slot.label,
                    "arm": name,
                    "model": model_val,
                    "evaluation": numbers.evaluation,
                    "invocation": call,
                    "state": "probe_complete",
                    "wire_sha256": format!("req-{idx}"),
                    "reported_model": arm_attempt["reported_model"],
                    "response": arm_resp,
                    "receipt": format!("object:{arm_receipt_digest}"),
                    "returned_bytes": format!("object:{arm_output_digest}"),
                }));
            }

            let assessment_body = json!({
                "format": "matched-behavior-v3",
                "completed": true,
                "interruption": null,
                "owner": "maya",
                "active_model": model_digest,
                "predecessor": model_digest,
                "comparison_kind": "current_character",
                "candidate": null,
                "source_operation": "op1",
                "observations": [{
                    "probe": probe,
                    "origin": { "kind": "hypothetical" },
                    "matched_input": format!("object:{matched_digest}"),
                    "image_count": 0,
                    "unblinding": unblinding,
                    "arms": arms_json,
                }]
            });
            let written = store::write(
                db,
                "assessment",
                assessment_id,
                0,
                &assessment_body,
                Some("call-auth"),
            )
            .expect("write assessment");
            let record = store::exact(db, &written.handle()).expect("load assessment");
            verify(db, &record)
        }

        // 1. RemoteEndpoint succeeds with presence_penalty: null and temperature: 0.5!
        let ok_remote = build_and_verify(AccessMode::RemoteEndpoint, |_| {}, |_| {})
            .expect("RemoteEndpoint assessment must verify cleanly");
        assert_eq!(ok_remote["verified"], json!(true));

        // 2. ACP succeeds when both arms use the same acp_agent & reported_model.
        let ok_acp = build_and_verify(AccessMode::Acp, |_| {}, |_| {})
            .expect("matched ACP assessment must verify cleanly");
        assert_eq!(ok_acp["verified"], json!(true));

        // 3. ACP cross-arm acp_agent mismatch rejected!
        let err_acp = build_and_verify(
            AccessMode::Acp,
            |_| {},
            |a2| {
                a2["stream_progress"]["acp_agent"] = json!("gemini_cli");
            },
        )
        .expect_err("mismatched ACP agents must fail verify")
        .to_string();
        assert!(err_acp.contains("ACP agents"), "{err_acp}");

        // 4. Cross-arm reported_model mismatch rejected!
        let err_model = build_and_verify(
            AccessMode::RemoteEndpoint,
            |_| {},
            |a2| {
                a2["reported_model"] = json!("qwen3-72b");
            },
        )
        .expect_err("mismatched reported_model must fail verify")
        .to_string();
        assert!(err_model.contains("reported_model"), "{err_model}");

        // 5. Provider web_search contamination rejected!
        let err_ws = build_and_verify(
            AccessMode::PlatformApiKey,
            |a1| {
                a1["web_search"] = json!({"queries": ["weather"]});
            },
            |_| {},
        )
        .expect_err("web_search arm must fail verify")
        .to_string();
        assert!(err_ws.contains("web_search"), "{err_ws}");

        // 6. Cross-arm wire_reasoning_effort, enable_thinking, and max_output_tokens mismatches rejected!
        let err_effort = build_and_verify(
            AccessMode::RemoteEndpoint,
            |_| {},
            |a2| {
                a2["audit"]["wire_reasoning_effort"] = json!("high");
            },
        )
        .expect_err("mismatched wire_reasoning_effort must fail verify")
        .to_string();
        assert!(
            err_effort.contains("wire_reasoning_effort"),
            "{err_effort}"
        );

        let err_think = build_and_verify(
            AccessMode::RemoteEndpoint,
            |_| {},
            |a2| {
                a2["audit"]["enable_thinking"] = json!(false);
            },
        )
        .expect_err("mismatched enable_thinking must fail verify")
        .to_string();
        assert!(err_think.contains("enable_thinking"), "{err_think}");

        let err_tokens = build_and_verify(
            AccessMode::RemoteEndpoint,
            |_| {},
            |a2| {
                a2["audit"]["max_output_tokens"] = json!(4096);
            },
        )
        .expect_err("mismatched max_output_tokens must fail verify")
        .to_string();
        assert!(err_tokens.contains("max_output_tokens"), "{err_tokens}");
    }
}
