//! The requested experimental subject, not a policy for ordinary choices.
use super::{arm::Condition, prepare_with_projection, Inputs, REPLAY_PROJECTION};
use crate::neural::{
    character, character_paths, context, failure,
    protocol::Persona,
    provider_evidence::Accepted,
    revision_uses, store,
    tools::{ActiveControl, AssessModel, Probe},
    tray, Result,
};
use crate::persona_model::{Appraisal, Evaluation, FeatureContract};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(in crate::neural) struct BlindArmAssignment {
    pub label: String,
    pub condition: Condition,
}

/// Matched frozen control parameters shared identically across all blind twin arms:
/// read-only `tool_specs` (empty; zero live tools execute), `tool_specs_digest`,
/// wire `temperature`, `seed`, and `configuration_sha256`.
pub(in crate::neural) fn matched_control_params(persona: &Persona) -> Result<Value> {
    let tool_specs = json!([]);
    let tool_specs_digest = crate::store::sha256_bytes(b"[]");
    let temperature = if crate::provider::is_chat_completions_mode(persona.provider.mode) {
        json!(0.3)
    } else {
        Value::Null
    };
    let configuration_sha256 = persona.provider.configuration_sha256()?;
    Ok(json!({
        "tool_specs": tool_specs,
        "tool_specs_digest": tool_specs_digest,
        "temperature": temperature,
        "seed": Value::Null,
        "configuration_sha256": configuration_sha256,
    }))
}

pub(super) fn opt_f64_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.is_finite() && y.is_finite() && (x - y).abs() <= 1e-9,
        _ => false,
    }
}

/// Verify any frozen control descriptor fields (`tool_specs`, `tool_specs_digest`,
/// `temperature`, `seed`, `configuration_sha256`) recorded on `fixed`.
/// For blind-twin projections (`projection >= 18`), all five keys are required.
pub(super) fn verify_fixed_control(
    fixed: &Value,
    persona: &Persona,
    projection: u64,
) -> Result<()> {
    if projection >= 18 {
        for key in [
            "tool_specs",
            "tool_specs_digest",
            "temperature",
            "seed",
            "configuration_sha256",
        ] {
            if fixed.get(key).is_none() {
                return Err(failure(format!(
                    "Matched comparison is missing required frozen control field {key}"
                )));
            }
        }
    }
    let expected = matched_control_params(persona)?;
    if let Some(specs) = fixed.get("tool_specs") {
        let Some(arr) = specs.as_array() else {
            return Err(failure("Matched comparison tool_specs must be a JSON array"));
        };
        if !arr.is_empty() {
            return Err(failure(
                "Blind-twin assessment arms must remain read-only with empty tool_specs",
            ));
        }
    }
    if let Some(digest) = fixed.get("tool_specs_digest") {
        let specs = fixed.get("tool_specs").unwrap_or(&expected["tool_specs"]);
        let expected_digest = crate::store::sha256_bytes(&serde_json::to_vec(specs)?);
        if digest.as_str() != Some(expected_digest.as_str()) {
            return Err(failure(
                "Matched comparison tool_specs_digest differs from its frozen tool_specs",
            ));
        }
    }
    if let Some(temp) = fixed.get("temperature") {
        if !temp.is_null() && temp.as_f64().is_none_or(|t| !t.is_finite()) {
            return Err(failure("Matched comparison temperature must be null or a finite number"));
        }
        if !opt_f64_eq(temp.as_f64(), expected["temperature"].as_f64()) {
            return Err(failure(
                "Matched comparison temperature differs from the frozen provider configuration",
            ));
        }
    }
    if let Some(seed) = fixed.get("seed") {
        if !seed.is_null() && seed.as_i64().is_none() && seed.as_u64().is_none() {
            return Err(failure("Matched comparison seed must be null or an integer"));
        }
    }
    if let Some(cfg) = fixed.get("configuration_sha256") {
        if cfg != &expected["configuration_sha256"] {
            return Err(failure(
                "Matched comparison configuration_sha256 differs from the frozen provider configuration",
            ));
        }
    }
    Ok(())
}

/// Deterministically randomize anonymous arm presentation (`Arm A`, `Arm B`, ...)
/// from the CSPRNG-generated `assessment_id` and `case_index` using a SHA-256-keyed
/// Fisher-Yates shuffle. The sealed unblinding map belongs ONLY on the assessment
/// record—never inside any arm prompt.
pub(in crate::neural) fn blind_arm_presentation(
    assessment_id: &str,
    case_index: usize,
    conditions: &[Condition],
) -> (Vec<BlindArmAssignment>, Value) {
    let mut shuffled = conditions.to_vec();
    for i in (1..shuffled.len()).rev() {
        let mut hasher = Sha256::new();
        hasher.update(b"blind-twin-shuffle-v1:");
        hasher.update(assessment_id.as_bytes());
        hasher.update(b":");
        hasher.update(case_index.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(i.to_string().as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&digest[..8]);
        let j = (u64::from_le_bytes(bytes) as usize) % (i + 1);
        shuffled.swap(i, j);
    }
    let mut presentation_order = Vec::with_capacity(shuffled.len());
    let mut arm_map = serde_json::Map::new();
    let mut assignments = Vec::with_capacity(shuffled.len());
    for (idx, condition) in shuffled.into_iter().enumerate() {
        let letter = char::from(b'A'.saturating_add(u8::try_from(idx).unwrap_or(25)));
        let label = format!("Arm {letter}");
        presentation_order.push(label.clone());
        arm_map.insert(label.clone(), json!(condition.name()));
        assignments.push(BlindArmAssignment { label, condition });
    }
    let unblinding = json!({
        "scheme": "blind-twin-shuffle-v1",
        "assessment_id": assessment_id,
        "case_index": case_index,
        "presentation_order": presentation_order,
        "arms": Value::Object(arm_map),
    });
    (assignments, unblinding)
}

/// Verify the presented arm order and any sealed `unblinding` map on a case record.
/// For blind-twin projections (`projection >= 18`), a non-null `unblinding` map is required.
pub(super) fn verify_arm_order(
    assessment_id: &str,
    case_index: usize,
    variants: &[Condition],
    case: &Value,
    projection: u64,
) -> Result<Vec<Condition>> {
    let arms = case["arms"]
        .as_array()
        .filter(|a| a.len() == variants.len())
        .ok_or_else(|| failure("A requested comparison arm is missing"))?;
    if let Some(unblinding) = case.get("unblinding").filter(|v| !v.is_null()) {
        let (assignments, expected_map) =
            blind_arm_presentation(assessment_id, case_index, variants);
        if *unblinding != expected_map {
            return Err(failure(
                "Assessment unblinding map differs from the deterministic blind-twin shuffle for this assessment ID",
            ));
        }
        for (arm, slot) in arms.iter().zip(&assignments) {
            if arm["blind_label"].as_str() != Some(slot.label.as_str())
                || arm["arm"].as_str() != Some(slot.condition.name())
            {
                return Err(failure(
                    "Assessment arm presentation differs from its sealed unblinding map",
                ));
            }
        }
        return Ok(assignments.into_iter().map(|a| a.condition).collect());
    }
    if projection >= 18 {
        return Err(failure(
            "Blind-twin assessment case is missing its sealed unblinding map",
        ));
    }
    let mut remaining = variants.to_vec();
    let mut ordered = Vec::with_capacity(arms.len());
    for arm in arms {
        let name = arm["arm"]
            .as_str()
            .ok_or_else(|| failure("Comparison arm lacks condition name"))?;
        let pos = remaining.iter().position(|c| c.name() == name).ok_or_else(|| {
            failure("Comparison arms must identify distinct calls and the corresponding packages")
        })?;
        ordered.push(remaining.remove(pos));
    }
    Ok(ordered)
}

pub(in crate::neural) enum Subject {
    Candidate(store::Record),
    Current,
    ContextualResponse,
}

impl Subject {
    /// Resolve against the edition that authorized the operation, not today's head.
    pub(in crate::neural) fn resolve(
        db: &Connection,
        persona: &Persona,
        input: &AssessModel,
        _version: u32,
    ) -> Result<Self> {
        let active = persona
            .model
            .as_deref()
            .ok_or_else(|| failure("Activate a character before comparing its behavior"))?;
        match (&input.candidate, &input.active_model) {
            (Some(_), None) if input.control.is_some() => Err(failure(
                "Select an active control only with active_model, not a candidate",
            )),
            (Some(reference), None) => {
                let candidate = revision_uses::issued_candidate(db, &persona.id, reference)?;
                if candidate.body["predecessor"] != active {
                    return Err(failure(
                        "Assessment candidate predecessor differs from your active character model",
                    ));
                }
                Ok(Self::Candidate(candidate))
            }
            (None, Some(reference))
                if reference.strip_prefix("object:").unwrap_or(reference) == active =>
            {
                Ok(if input.control == Some(ActiveControl::OwnBaseline) {
                    Self::ContextualResponse
                } else {
                    Self::Current
                })
            }
            (None, Some(_)) => Err(failure(
                "Select your exact active_model digest from identity",
            )),
            _ => Err(failure("Choose exactly one of candidate or active_model")),
        }
    }

    pub(in crate::neural) fn kind(&self) -> &'static str {
        match self {
            Self::Candidate(_) => "candidate_revision",
            Self::Current => "current_character",
            Self::ContextualResponse => "contextual_response",
        }
    }

    pub(in crate::neural) fn candidate(&self) -> Option<&store::Record> {
        if let Self::Candidate(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub(in crate::neural) fn arms(&self, include_omitted: bool) -> Result<&'static [Condition]> {
        use Condition::*;
        match self {
            Self::Candidate(_) if include_omitted => Ok(&[Active, Candidate, Omitted]),
            Self::Candidate(_) => Ok(&[Active, Candidate]),
            Self::Current => Ok(&[Active, Omitted]),
            Self::ContextualResponse if include_omitted => Err(failure(
                "own_baseline compares two owned numerical responses, not omission",
            )),
            Self::ContextualResponse => Ok(&[Contextual, OwnBaseline]),
        }
    }

    pub(in crate::neural) fn prepare(
        &self,
        db: &Connection,
        persona: &Persona,
        probe: &Probe,
    ) -> Result<Inputs> {
        self.project(db, persona, probe, REPLAY_PROJECTION)
    }

    pub(super) fn project(
        &self,
        db: &Connection,
        persona: &Persona,
        probe: &Probe,
        projection: u64,
    ) -> Result<Inputs> {
        self.arms(probe.include_no_character)?;
        let control = if matches!(self, Self::ContextualResponse) {
            if projection < 9
                || probe.replay_decision.is_none()
                || probe.appraisal.is_some()
                || probe.reappraisal.is_some()
            {
                return Err(failure("own_baseline requires the original appraisal of a recorded contextual choice; omit appraisal and reappraisal"));
            }
            Some(persona)
        } else {
            None
        };
        prepare_with_projection(db, &persona.id, probe, projection, control)
    }
}

/// Follow the recorded evaluation event, not the latest identical digest. A
/// much later keep (or even a fresh identical appraisal) is not its author.
fn appraisal_source(
    db: &Connection,
    s: &crate::neural::context::Snapshot,
    origin: &Value,
    eval_ref: &str,
    expected_appraisal: &Appraisal,
) -> Result<Value> {
    let call = origin["invocation"]
        .as_str()
        .ok_or_else(|| failure("Missing original appraisal decision"))?;
    let seq = origin["event"]
        .as_i64()
        .filter(|n| *n <= s.observation_through.unwrap_or(s.cursor))
        .ok_or_else(|| failure("Appraisal must have reached this choice"))?;
    let (kind, id): (String, String) = db.query_row(
        "SELECT kind,digest FROM events WHERE seq=?1 AND actor=?2 AND target=?2 AND work=?3 AND invocation=?4",
        rusqlite::params![seq, s.actor, s.work, call],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let event: Value = store::object(db, &id)?;
    let result: Value = store::object(
        db,
        event["result"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
            .ok_or_else(|| failure("Missing original appraisal result"))?,
    )?;
    let choice = crate::neural::accepted_choice::Choice::load(db, &s.actor, &s.work, call)?;
    let reply = &choice.accepted.response;
    let appraisal = match (kind.as_str(), origin["method"].as_str()) {
        ("appraisal_selected", Some(method @ ("next_context.appraisal" | "refresh")))
            if event["method"] == method =>
        {
            let next = &reply["next_context"]["appraisal"];
            matches!(next["kind"].as_str(), Some("evaluate" | "refresh"))
                .then(|| next["appraisal"].clone())
        }
        ("tool_result", Some("persona.evaluate")) if event["tool"] == "persona.evaluate" => {
            let (op, _, _) = choice.at_result(db, "persona.evaluate", seq)?;
            Some(op.input["appraisal"].clone())
        }
        _ => None,
    };
    if !choice.contains(seq)
        || choice.accepted.snapshot.model != s.model
        || choice.accepted.snapshot.epoch != s.epoch
        || origin["record"] != format!("object:{id}")
        || origin["request"] != format!("object:{}", choice.accepted.input_digest)
        || result["evaluation"] != eval_ref
        || appraisal
            .map(serde_json::from_value::<Appraisal>)
            .transpose()?
            .as_ref()
            != Some(expected_appraisal)
    {
        return Err(failure(
            "The contextual response does not match its owner’s earlier appraisal choice",
        ));
    }
    Ok(json!({
        "decision": format!("experience:{call}@1"),
        "event": format!("experience:event-{seq}@1"),
        "method": origin["method"]
    }))
}

/// Bind both numerical views to what was on this owner's actual desk. The
/// control substitutes a whole, authentic baseline, never a synthetic axis or
/// a second reading of the facts. Equal vectors are valid. Only the verifier
/// and inspector get these source addresses, not the sampled reasoning model.
pub(super) fn sources(
    db: &Connection,
    persona: &Persona,
    accepted: &Accepted,
    receipt: &Value,
) -> Result<Value> {
    let s = &accepted.snapshot;
    let digest = s
        .model
        .as_deref()
        .ok_or_else(|| failure("Missing original character package"))?;
    let config = persona.provider.configuration_sha256()?;
    let then: Persona = serde_json::from_value(
        store::exact(db, &format!("persona:{}@{}", s.actor, s.persona_revision))?.body,
    )?;
    if s.actor != persona.id
        || s.model != persona.model
        || then.id != s.actor
        || then.model != s.model
        || then.epoch != s.epoch
    {
        return Err(failure(
            "Replay this control with the original owner and character package",
        ));
    }
    if accepted.binding == "accepted_record" {
        return Err(failure(
            "This choice did not receive both a verified contextual response and its own baseline",
        ));
    }
    if then.provider.configuration_sha256()? != config
        || receipt["audit"]["configuration_sha256"] != config
    {
        return Err(failure(
            "The original completed input does not bind this exact reasoning configuration",
        ));
    }
    let response: String = db.query_row(
        "SELECT response FROM invocations WHERE id=?1",
        [&s.invocation],
        |r| r.get(0),
    )?;
    let supplied = character::supply_body_with_db(
        db,
        s,
        &accepted.input_digest,
        &accepted.receipt_digest,
        &response,
        receipt,
    )?;
    let usage = character::original_use(db, &s.invocation, &supplied)?.ok_or_else(|| {
        failure("This control requires the choice’s original character-use edition")
    })?;
    let package = character_paths::package(db, digest, &s.actor)?;
    let contract = FeatureContract::standard();

    let compass = tray::compass(&s.data);

    if let Some(compass) = compass {
        if compass["basis"].as_str() != Some("contextual") {
            return Err(failure(
                "This choice did not receive both a verified contextual response and its own baseline",
            ));
        }
        let ctx_ref = compass["weather"]["reference"]
            .as_str()
            .ok_or_else(|| failure("Contextual compass is missing weather reference"))?;
        let ctx_digest = ctx_ref
            .strip_prefix("object:")
            .ok_or_else(|| failure("Invalid contextual compass reference"))?;
        let retained_ctx: Evaluation = store::object(db, ctx_digest)?;
        let expected_ctx = package
            .evaluate(&contract, &retained_ctx.appraisal)
            .map_err(failure)?;
        let expected_ctx_id = crate::persona_model::digest(&expected_ctx).map_err(failure)?;
        if expected_ctx_id != ctx_digest || retained_ctx != expected_ctx {
            return Err(failure(
                "The recorded contextual response differs from the original owned evaluation",
            ));
        }
        let expected_base = package
            .evaluate(&contract, &Appraisal::default())
            .map_err(failure)?;
        let base_id = crate::persona_model::digest(&expected_base).map_err(failure)?;
        let base_ref = format!("object:{base_id}");
        let part_rec = store::exact(
            db,
            &format!(
                "participation:{}/{}@{}",
                s.work, s.actor, s.participation_revision
            ),
        )?;
        let turn = part_rec.body["turn"].as_u64().unwrap_or(0);
        let origin = context::appraisal_provenance_through(
            db,
            &s.work,
            &s.actor,
            ctx_ref,
            turn,
            Some(s.observation_through.unwrap_or(s.cursor)),
        )?
        .ok_or_else(|| failure("Missing original appraisal provenance"))?;
        let source = appraisal_source(db, s, &origin, ctx_ref, &retained_ctx.appraisal)?;
        return Ok(json!({
            "character_use": usage,
            "appraisal_source": source,
            "package": digest,
            "configuration_sha256": config,
            "contextual": ctx_ref,
            "own_baseline": base_ref,
            "scope": "common outputs only; option inclinations unchanged"
        }));
    }

    // Historical pre-Tray-1 snapshot verification.
    let c = &s.data["last_contextual_evaluation"];
    let b = &s.data["baseline_character"];
    if !c["outputs"].is_object() || !b["outputs"].is_object() {
        return Err(failure(
            "This choice did not receive both a verified contextual response and its own baseline",
        ));
    }
    let ctx_appraisal: Appraisal = serde_json::from_value(c["appraisal"].clone())?;
    for (view, appraisal) in [
        (b, Appraisal::default()),
        (c, ctx_appraisal.clone()),
    ] {
        let e = package.evaluate(&contract, &appraisal).map_err(failure)?;
        let id = crate::persona_model::digest(&e).map_err(failure)?;
        if view["reference"] != format!("object:{id}")
            || view["full_forward_trace"] != view["reference"]
            || view["model"] != digest
            || view["contract"] != e.contract
            || view["appraisal"] != json!(appraisal)
            || view["outputs"] != json!(e.inclinations())
            || store::object::<Value>(db, &id)? != json!(e)
        {
            return Err(failure("The recorded baseline or contextual response differs from the original owned evaluation"));
        }
    }
    let ctx_ref = c["reference"]
        .as_str()
        .ok_or_else(|| failure("Missing contextual reference"))?;
    Ok(json!({
        "character_use": usage,
        "appraisal_source": appraisal_source(db, s, &c["provenance"], ctx_ref, &ctx_appraisal)?,
        "package": digest,
        "configuration_sha256": config,
        "contextual": c["reference"],
        "own_baseline": b["reference"],
        "scope": "common outputs only; option inclinations unchanged"
    }))
}
