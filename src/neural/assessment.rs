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
mod questions;

pub(super) const REPLAY_PROJECTION: u64 = 18;

/// Deterministic wire key order for isolated assessment arms: place shared
/// case fields (`output_meanings`, `situation`, `resources`) FIRST so all arms
/// in a matched comparison share a byte-identical KV/prompt-cache prefix, and
/// place arm-specific numerical projections LAST.
pub(crate) fn arm_data_order(data: &Value) -> Vec<String> {
    const ORDER: &[&str] = &[
        "output_meanings",
        "situation",
        "resources",
        "character",
        "compass",
        "option_inclinations",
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
    let subject = Subject::resolve(db, &persona, &input, snapshot.development_version)?;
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

/// Prevent candidate digests, character packages, prior assessments, adoptions,
/// or development hypotheses from leaking into isolated counterfactual arms.
fn is_isolated_leak_reference(db: &Connection, reference: &str) -> Result<bool> {
    if reference.starts_with("candidate:")
        || reference.starts_with("assessment:")
        || reference.starts_with("development:")
        || reference.starts_with("character_use:")
        || reference.starts_with("persona:")
        || reference.starts_with("question_use:")
        || reference.starts_with("adoption:")
    {
        return Ok(true);
    }
    if let Some(digest) = reference.strip_prefix("object:") {
        if store::object::<ModelPackage>(db, digest).is_ok()
            || store::object::<Evaluation>(db, digest).is_ok()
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
            "SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1 AND kind IN ('candidate','assessment','development','character_use','persona','question_use','adoption'))",
            [digest],
            |r| r.get(0),
        )?;
        if versioned_leak {
            return Ok(true);
        }
        let event_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.kind IN ('personal_trial_proposed','personal_practice','appraisal_selected','model_changed','tool_result')
               AND (e.digest=?1 OR json_extract(CAST(o.bytes AS TEXT),'$.result')=?2)
               AND (e.kind IN ('personal_trial_proposed','personal_practice','appraisal_selected','model_changed')
                 OR json_extract(CAST(o.bytes AS TEXT),'$.tool') IN ('persona.assess','persona.patch','persona.initialize','persona.evaluate','persona.read','persona.paths','persona.revision_uses','persona.replay_input','development.update','development.close','development.index','development.search')))",
            rusqlite::params![digest, reference],
            |r| r.get(0),
        )?;
        return Ok(event_leak);
    }
    if let Some(seq) = reference
        .strip_prefix("experience:event-")
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|s| s.parse::<i64>().ok())
    {
        let event_leak: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN objects o ON o.digest=e.digest
             WHERE e.seq=?1 AND e.kind IN ('personal_trial_proposed','personal_practice','appraisal_selected','model_changed','tool_result')
               AND (e.kind IN ('personal_trial_proposed','personal_practice','appraisal_selected','model_changed')
                 OR json_extract(CAST(o.bytes AS TEXT),'$.tool') IN ('persona.assess','persona.patch','persona.initialize','persona.evaluate','persona.read','persona.paths','persona.revision_uses','persona.replay_input','development.update','development.close','development.index','development.search')))",
            [seq],
            |r| r.get(0),
        )?;
        return Ok(event_leak);
    }
    if let Some(call) = reference
        .strip_prefix("experience:")
        .and_then(|s| s.strip_suffix("@1"))
    {
        let decision_digest: Option<String> = db
            .query_row(
                "SELECT response FROM invocations WHERE id=?1 AND response IS NOT NULL",
                [call],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(digest) = decision_digest {
            if let Ok(decision) = store::object::<Value>(db, &digest) {
                if matches!(
                    decision["persona_maintenance"]["kind"].as_str(),
                    Some("trial" | "defer")
                ) || (decision["maintenance"]["kind"] == "detailed"
                    && decision["maintenance"]["character"]["kind"]
                        .as_str()
                        .is_some_and(|k| k != "no_change"))
                    || decision["next_model"]["kind"]
                    .as_str()
                    .is_some_and(|k| k != "preserve")
                    || decision["operations"].as_array().is_some_and(|ops| {
                        ops.iter().any(|op| {
                            matches!(
                                op["tool"].as_str(),
                                Some(
                                    "persona.assess"
                                        | "persona.patch"
                                        | "persona.initialize"
                                        | "persona.evaluate"
                                        | "persona.read"
                                        | "persona.paths"
                                        | "persona.revision_uses"
                                        | "persona.replay_input"
                                        | "development.update"
                                        | "development.close"
                                        | "development.index"
                                        | "development.search"
                                )
                            )
                        })
                    })
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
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
    let contract = FeatureContract::standard();
    let schema_ref = fixed["output_schema"]
        .as_str()
        .and_then(|s| s.strip_prefix("object:"))
        .ok_or_else(|| failure("Missing shared output schema"))?;
    let images: Vec<(String, String)> = serde_json::from_value(fixed["image_blobs"].clone())?;
    let image_audit: Vec<_> = context::retained_images(db, &images)?
        .iter()
        .map(crate::provider::ImageInput::audit)
        .collect();
    let projection = match fixed.get("replay_projection") {
        None => 1,
        Some(value) => value
            .as_u64()
            .filter(|n| (2..=REPLAY_PROJECTION).contains(n))
            .ok_or_else(|| failure("Unknown frozen encounter projection"))?,
    };
    control::verify_fixed_control(fixed, &request.persona, projection)?;
    // Matching each other is not sufficient: neither arm may get an extra
    // common role, proposed answer, or instruction outside the authorised case.
    let common_fields = ["situation", "resources", "output_meanings"];
    if !fixed["data"].as_object().is_some_and(|data|
        data.len() == common_fields.len() && common_fields.iter().all(|k| data.contains_key(*k)))
        || (projection >= 18
            && (fixed["data"]["situation"].get("personal_questions_then").is_some()
                || fixed["data"]["situation"]
                    .get("persona_appraisal_at_decision")
                    .is_some()))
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
        let original = request.subject.project(db, &request.persona, probe, projection)?;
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
        if projection >= 12 {
            for r in &probe.references {
                check_isolated_reference(db, r)?;
            }
        }
        if projection >= 18 {
            if let Some(app) = &probe.appraisal {
                check_appraisal_leaks(db, app)?;
            }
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
    let authorization = match body["format"].as_str() {
        Some("matched-behavior-v3") => Some(authorized_comparison(db, &source, body)?),
        None | Some("matched-behavior-v1" | "matched-behavior-v2") => None,
        _ => return Err(failure("Unknown assessment format")),
    };
    let legacy;
    let subject = if let Some(request) = &authorization {
        if !body["interruption"].is_null() {
            return Err(failure(
                "Completed assessment cannot carry an interruption",
            ));
        }
        if cases.len() != request.input.probes.len() {
            return Err(failure(
                "Assessment case count differs from the accepted operation",
            ));
        }
        &request.subject
    } else {
        if body["comparison_kind"] == "contextual_response" { return Err(failure("Contextual control requires its authorizing operation")); }
        let reference = body["candidate"]
            .as_str()
            .ok_or_else(|| failure("Missing assessed candidate"))?;
        let candidate = store::exact(db, reference)?;
        if candidate.reference.kind != "candidate"
            || candidate.reference.handle() != reference
            || candidate.body["owner"] != body["owner"]
            || candidate.body["predecessor"] != body["predecessor"]
        {
            return Err(failure(
                "Assessment owner or predecessor differs from the candidate",
            ));
        }
        legacy = Subject::Candidate(candidate);
        &legacy
    };
    let mut calls = BTreeSet::new();
    let mut matched_outputs = 0usize;
    let contract = FeatureContract::standard();
    for (index, case) in cases.iter().enumerate() {
        let fixed = if authorization.is_some() || body["format"] == "matched-behavior-v2" {
            let reference = case["matched_input"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
                .ok_or_else(|| failure("Missing shared input"))?;
            let fixed: Value = store::object(db, reference)?;
            if let Some(request) = &authorization {
                verify_case(db, request, index, case, &fixed)?;
            }
            Some(fixed)
        } else {
            None
        };
        let appraisal: Appraisal = serde_json::from_value(
            fixed
                .as_ref()
                .map(|r| &r["appraisal"])
                .unwrap_or(&case["probe"]["appraisal"])
                .clone(),
        )?;
        let projection = match fixed.as_ref().and_then(|f| f.get("replay_projection")) {
            None => 1,
            Some(value) => value
                .as_u64()
                .filter(|n| (2..=REPLAY_PROJECTION).contains(n))
                .ok_or_else(|| failure("Unknown frozen encounter projection"))?,
        };
        let variants = subject.arms(case["probe"]["include_no_character"] == true)?;
        let ordered_conditions =
            control::verify_arm_order(&record.reference.id, index, variants, case, projection)?;
        let arms = case["arms"]
            .as_array()
            .filter(|a| a.len() == ordered_conditions.len())
            .ok_or_else(|| failure("A requested comparison arm is missing"))?;
        let mut case_temperature: Option<Option<f64>> = None;
        let mut case_instructions_sha256: Option<String> = None;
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
            let arm_temp = audit["temperature"].as_f64();
            if let Some(prev_temp) = case_temperature {
                if !control::opt_f64_eq(prev_temp, arm_temp) {
                    return Err(failure(
                        "Comparison arms in the same case used mismatched provider temperatures",
                    ));
                }
            } else {
                case_temperature = Some(arm_temp);
            }
            if let Some(instr_hash) = audit["instructions_sha256"].as_str() {
                if let Some(prev_instr) = &case_instructions_sha256 {
                    if prev_instr != instr_hash {
                        return Err(failure(
                            "Comparison arms in the same case used mismatched provider instructions",
                        ));
                    }
                } else {
                    case_instructions_sha256 = Some(instr_hash.to_owned());
                }
            }
            if let Some(fixed) = &fixed {
                if let Some(fixed_temp) = fixed.get("temperature") {
                    if !control::opt_f64_eq(fixed_temp.as_f64(), arm_temp) {
                        return Err(failure(
                            "Comparison arm provider temperature differs from the frozen control descriptor",
                        ));
                    }
                }
            }
            if let Some(request) = &authorization {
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
                &contract,
                package.as_ref(),
                &appraisal,
            )?;
            numbers.verify(model, &input["data"], arm, projection)?;
            if let Some(fixed) = &fixed {
                let prefix = fixed["instructions"]
                    .as_str()
                    .ok_or_else(|| failure("Missing common instructions"))?;
                let format = fixed["output_schema"]
                    .as_str()
                    .and_then(|r| r.strip_prefix("object:"))
                    .ok_or_else(|| failure("Missing schema reference"))?;
                let rendered_data = if projection >= 16 {
                    if let Some(raw_order) = input.get("data_order").filter(|v| !v.is_null()) {
                        let order: Vec<String> = serde_json::from_value(raw_order.clone())?;
                        if !order.is_empty() && order != arm_data_order(&input["data"]) {
                            return Err(failure(
                                "Comparison arm data_order differs from the canonical arm layout",
                            ));
                        }
                        render_arm_data(&input["data"], &order)?
                    } else {
                        serde_json::to_string(&input["data"])?
                    }
                } else {
                    if input.get("data_order").is_some_and(|v| !v.is_null()) {
                        return Err(failure(
                            "Historical comparison arm unexpectedly declared data_order",
                        ));
                    }
                    serde_json::to_string(&input["data"])?
                };
                let expected_data = numbers.data(&fixed["data"]);
                let data_matches = if projection >= 18 {
                    input["data"] == expected_data
                } else {
                    let mut actual_norm = input["data"].clone();
                    let mut expected_norm = expected_data;
                    if let Some(obj) = actual_norm.as_object_mut() {
                        obj.remove("compass");
                        obj.remove("option_inclinations");
                    }
                    if let Some(obj) = expected_norm.as_object_mut() {
                        obj.remove("compass");
                        obj.remove("option_inclinations");
                    }
                    actual_norm == expected_norm
                };
                if fixed["data"].get("character").is_some()
                    || fixed["data"].get("compass").is_some()
                    || fixed["data"].get("character_state").is_some()
                    || fixed["data"].get("active_character_cue").is_some()
                    || fixed["data"].get("option_inclinations").is_some()
                    || fixed["data"].get("unblinding").is_some()
                    || (projection >= 18
                        && (input["data"]["situation"].get("personal_questions_then").is_some()
                            || input["data"]["situation"]
                                .get("persona_appraisal_at_decision")
                                .is_some()))
                    || !data_matches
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
    }
    Ok(
        json!({"assessment":record.reference.handle(),"verified":true,"cases":cases.len(),"completed_arms":calls.len(),
            "provider_outputs":{"authorizing_choice_matched":authorization.as_ref().map(|r|r.author_output_matched),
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
        let contract = FeatureContract::standard();
        let mut pair = json!({"scope":"Preview only; no samples requested. Both retain the recorded facts and blinded twin compass outputs."});
        for &condition in Subject::ContextualResponse.arms(false)? {
            let numbers = case.numerics(condition, &contract, Some(&package))?;
            pair[condition.name()] = numbers.data(&json!({}));
        }
        (case, Some(pair))
    } else {
        (prepare_with_projection(db, actor, &probe, REPLAY_PROJECTION, None)?, None)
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
    projection: u64,
) -> Vec<Value> {
    // These are decisions or reviews communicated by other people. A tool
    // result, a later linked reply or another persona's model is a different
    // source and cannot become a shared fact through this projection.
    let received = |event: &Value| {
        is_exchange(&event["kind"])
            || (projection >= 3
                && event["actor"] != snapshot.actor
                && matches!(
                    event["kind"].as_str(),
                    Some(
                        "asset_feedback" | "user_acceptance"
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
        let mut entry = json!({"from":e["actor"],"to":e["target"],"kind":e["kind"],"time":e["created"],
            "experience":e["experience"],"record":e["body"]});
        if projection >= 7 { entry["via"] = json!("inbox"); }
        exchanges.push(entry);
    }
    if projection >= 7 {
        for (address, record) in context::reconsideration::operator_messages(snapshot) {
            if seen.insert(address) {
                exchanges.push(json!({"from":record["actor"],"to":record["target"],"kind":record["kind"],
                    "time":record["time"],"experience":address,"record":record["body"],"via":"earlier_operator_turn"}));
            }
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
            let mut entry = json!({"from":record["actor"],"to":record["target"],"kind":record["kind"],
                "time":record["time"],"experience":address,"record":record["body"]});
            if projection >= 7 { entry["via"] = json!("supplied_resource"); }
            exchanges.push(entry);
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

fn prepare_with_projection(
    db: &Connection,
    actor: &str,
    probe: &Probe,
    projection: u64,
    baseline_control: Option<&Persona>,
) -> Result<Inputs> {
    if projection >= 18 {
        if let Some(app) = &probe.appraisal {
            check_appraisal_leaks(db, app)?;
        }
        if let Some(reapp) = &probe.reappraisal {
            check_appraisal_leaks(db, reapp)?;
        }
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
        let compass = tray::compass(data);
        let (appraisal, supplied_evaluation_ref, is_contextual) = if let Some(compass) = compass {
            if compass["basis"].as_str() == Some("contextual") {
                let weather_ref = compass["weather"]["reference"]
                    .as_str()
                    .ok_or_else(|| failure("Contextual compass missing weather reference"))?;
                let digest = weather_ref
                    .strip_prefix("object:")
                    .ok_or_else(|| failure("Invalid contextual weather reference"))?;
                let retained: Evaluation = store::object(db, digest)?;
                (retained.appraisal, json!(weather_ref), true)
            } else {
                let model = snapshot
                    .model
                    .as_deref()
                    .ok_or_else(|| failure("Missing active model on replay snapshot"))?;
                let package = super::character_paths::package(db, model, &snapshot.actor)?;
                let base_eval = package
                    .evaluate(&FeatureContract::standard(), &Appraisal::default())
                    .map_err(failure)?;
                let base_digest = crate::persona_model::digest(&base_eval).map_err(failure)?;
                (
                    Appraisal::default(),
                    json!(format!("object:{base_digest}")),
                    false,
                )
            }
        } else {
            let contextual = &data["last_contextual_evaluation"];
            let is_ctx = contextual["outputs"].is_object();
            let evaluation = if is_ctx {
                contextual
            } else {
                &data["baseline_character"]
            };
            let appraisal: Appraisal = serde_json::from_value(evaluation["appraisal"].clone())?;
            (appraisal, evaluation["reference"].clone(), is_ctx)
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
        let work_view = if data["work"].is_object() {
            &data["work"]
        } else if tray::commission_field(data, "work").is_object() {
            tray::commission_field(data, "work")
        } else {
            &data["commission"]["work"]
        };
        let brief = &work_view["record"];
        let mut available = context::supplied_resources(data);
        if projection >= 7 { available.extend(encounter::peer_reports(snapshot)); }
        let events: Vec<_> = if projection == 1 {
            tray::new_events(data)
                .iter()
                .filter(|e| is_exchange(&e["kind"]))
                .map(|e| {
                    json!({"from":e["actor"],"to":e["target"],"kind":e["kind"],
                    "experience":e["experience"],"record":e["body"]})
                })
                .collect()
        } else {
            encounter_exchanges(snapshot, &available, projection)
        };
        let mut scenario = json!({"activity":brief["kind"],"original_need":brief["original_need"],"amendments":brief["amendments"],
            "incoming_exchanges":events});
        if let Some(materials) = brief.get("materials") {
            scenario["materials"] = materials.clone();
        }
        let continuity = tray::decision_continuity(data);
        let preceding = &continuity["previous_work_decision"];
        if let (Some(invocation), Some(note)) = (
            preceding["invocation"].as_str(),
            preceding["working_note"]
                .as_str()
                .filter(|text| !text.is_empty()),
        ) {
            scenario["prior_working_note"] = json!({"author":actor,
                "decision":format!("experience:{invocation}@1"),"text":note});
            if projection >= 2 {
                scenario["prior_working_note"]["time"] = preceding["completed"].clone();
            }
        } else if let Some(note) = tray::working_note(data) {
            scenario["prior_working_note"] = json!({"author": actor, "text": note});
        }
        let latest_comm = tray::commission_field(data, "latest_user_communication");
        if latest_comm.is_object() {
            scenario["previous_message_to_user"] = latest_comm.clone();
        } else if continuity["last_reply_to_user"].is_object() {
            scenario["previous_message_to_user"] = continuity["last_reply_to_user"].clone();
        }
        let user_msgs = tray::user_messages(data);
        if projection >= 18 && !user_msgs.is_empty() {
            scenario["user_messages"] = json!(user_msgs);
        }
        // Strip persona_appraisal_at_decision from blind twin replay scenarios (projection >= 18)
        // so arms cannot see the author's contextual appraisal metadata inside the shared situation.
        if is_contextual && projection < 18 {
            scenario["persona_appraisal_at_decision"] = json!(&appraisal);
        }
        if projection >= 7 {
            encounter::decision_position(snapshot, &mut scenario)?;
        } else if projection >= 2 {
            if let Some(purpose) = tray::participation(data)["continuation"]["purpose"].as_str() {
                scenario["purpose_at_decision"] = json!(purpose);
            }
        }
        // Strip personal_questions_then from blind twin replay scenarios (projection >= 18)
        // so arms cannot read the author's personal questions or self-coaching prompts.
        if (9..18).contains(&projection) {
            if let Some(view) = questions::project(db, snapshot)? {
                scenario["personal_questions_then"] = view;
            }
        }
        if projection >= 5 {
            let results = encounter::command_results(snapshot, projection);
            if !results.is_empty() { scenario["local_command_results"] = json!(results); }
            available_resources = encounter::resource_choices(&available);
            if projection >= 12 {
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
            }
        }
        if projection >= 6 {
            let observations = encounter::edition_feedback(snapshot)?;
            if !observations.is_empty() { scenario["edition_feedback"] = json!(observations); }
        }
        let mut resources = Vec::new();
        for r in &probe.references {
            if projection >= 12 {
                check_isolated_reference(db, r)?;
            }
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
            if projection < 4 || probe.appraisal.is_some() || alternate.reconsideration.is_some() {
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
            if projection >= 7 {
                sources.extend(context::reconsideration::operator_messages(snapshot).map(|(r, _)| Some(r)));
            }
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
        if projection >= 12 {
            for r in &probe.references {
                check_isolated_reference(db, r)?;
            }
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
