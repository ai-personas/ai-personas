//! The requested experimental subject, not a policy for ordinary choices.
use super::{arm::Condition, prepare_for_projection, Inputs, REPLAY_PROJECTION};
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
/// wire `temperature`, `presence_penalty`, `seed`, and `configuration_sha256`.
pub(in crate::neural) fn matched_control_params(persona: &Persona) -> Result<Value> {
    let tool_specs = json!([]);
    let tool_specs_digest = crate::store::sha256_bytes(b"[]");
    let (temperature, presence_penalty) =
        if crate::provider::is_chat_completions_mode(persona.provider.mode) {
            let presence_penalty =
                if persona.provider.mode == crate::provider::AccessMode::RemoteEndpoint {
                    Value::Null
                } else {
                    json!(crate::provider::CHAT_COMPLETIONS_PRESENCE_PENALTY)
                };
            (
                json!(crate::provider::CHAT_COMPLETIONS_TEMPERATURE),
                presence_penalty,
            )
        } else {
            (Value::Null, Value::Null)
        };
    let configuration_sha256 = persona.provider.configuration_sha256()?;
    Ok(json!({
        "tool_specs": tool_specs,
        "tool_specs_digest": tool_specs_digest,
        "temperature": temperature,
        "presence_penalty": presence_penalty,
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

/// Verify the frozen control descriptor fields (`tool_specs`, `tool_specs_digest`,
/// `temperature`, `presence_penalty`, `seed`, `configuration_sha256`) recorded on `fixed`.
pub(super) fn verify_fixed_control(fixed: &Value, persona: &Persona) -> Result<()> {
    for key in [
        "tool_specs",
        "tool_specs_digest",
        "temperature",
        "presence_penalty",
        "seed",
        "configuration_sha256",
    ] {
        if fixed.get(key).is_none() {
            return Err(failure(format!(
                "Matched comparison is missing required frozen control field {key}"
            )));
        }
    }
    let expected = matched_control_params(persona)?;
    let Some(arr) = fixed["tool_specs"].as_array() else {
        return Err(failure("Matched comparison tool_specs must be a JSON array"));
    };
    if !arr.is_empty() {
        return Err(failure(
            "Blind-twin assessment arms must remain read-only with empty tool_specs",
        ));
    }
    let expected_digest = crate::store::sha256_bytes(&serde_json::to_vec(&fixed["tool_specs"])?);
    if fixed["tool_specs_digest"].as_str() != Some(expected_digest.as_str()) {
        return Err(failure(
            "Matched comparison tool_specs_digest differs from its frozen tool_specs",
        ));
    }
    let temp = &fixed["temperature"];
    if !temp.is_null() && temp.as_f64().is_none_or(|t| !t.is_finite()) {
        return Err(failure(
            "Matched comparison temperature must be null or a finite number",
        ));
    }
    if !opt_f64_eq(temp.as_f64(), expected["temperature"].as_f64()) {
        return Err(failure(
            "Matched comparison temperature differs from the frozen provider configuration",
        ));
    }
    let penalty = &fixed["presence_penalty"];
    if !penalty.is_null() && penalty.as_f64().is_none_or(|p| !p.is_finite()) {
        return Err(failure(
            "Matched comparison presence_penalty must be null or a finite number",
        ));
    }
    if !opt_f64_eq(penalty.as_f64(), expected["presence_penalty"].as_f64()) {
        return Err(failure(
            "Matched comparison presence_penalty differs from the frozen provider configuration",
        ));
    }
    let seed = &fixed["seed"];
    if !seed.is_null() && seed.as_i64().is_none() && seed.as_u64().is_none() {
        return Err(failure("Matched comparison seed must be null or an integer"));
    }
    if fixed["configuration_sha256"] != expected["configuration_sha256"] {
        return Err(failure(
            "Matched comparison configuration_sha256 differs from the frozen provider configuration",
        ));
    }
    Ok(())
}

/// Cross-arm provider control and anti-confounding parity tracker for one
/// matched comparison case. Ensures every arm in a case ran under identical
/// sampling, reasoning, token-cap, instruction, model, and ACP-harness settings,
/// and never used live provider `web_search`.
#[derive(Default)]
pub(super) struct CaseControlParity {
    temperature: Option<Option<f64>>,
    presence_penalty: Option<Option<f64>>,
    instructions_sha256: Option<Option<String>>,
    reported_model: Option<Option<String>>,
    wire_reasoning_effort: Option<Option<String>>,
    enable_thinking: Option<Option<bool>>,
    max_output_tokens: Option<Option<u64>>,
    is_acp_wire: Option<bool>,
    acp_agent: Option<String>,
}

impl CaseControlParity {
    pub(super) fn observe_arm(
        &mut self,
        fixed: &Value,
        attempt: &Value,
        original_reported_model: Option<&Value>,
        original_acp_agent: Option<&str>,
    ) -> Result<()> {
        if !attempt["web_search"].is_null() {
            return Err(failure(
                "Isolated comparison arm cannot use provider web_search",
            ));
        }

        let audit = &attempt["audit"];
        let arm_temp = audit["temperature"].as_f64();
        if !audit["temperature"].is_null() && arm_temp.is_none_or(|t| !t.is_finite()) {
            return Err(failure(
                "Comparison arm receipt has invalid provider temperature",
            ));
        }
        if let Some(prev_temp) = self.temperature {
            if !opt_f64_eq(prev_temp, arm_temp) {
                return Err(failure(
                    "Comparison arms in the same case used mismatched provider temperatures",
                ));
            }
        } else {
            self.temperature = Some(arm_temp);
        }
        if !opt_f64_eq(fixed["temperature"].as_f64(), arm_temp) {
            return Err(failure(
                "Comparison arm provider temperature differs from the frozen control descriptor",
            ));
        }

        let arm_presence_penalty = audit["presence_penalty"].as_f64();
        if !audit["presence_penalty"].is_null()
            && arm_presence_penalty.is_none_or(|p| !p.is_finite())
        {
            return Err(failure(
                "Comparison arm receipt has invalid provider presence_penalty",
            ));
        }
        if let Some(prev_penalty) = self.presence_penalty {
            if !opt_f64_eq(prev_penalty, arm_presence_penalty) {
                return Err(failure(
                    "Comparison arms in the same case used mismatched provider presence penalties",
                ));
            }
        } else {
            self.presence_penalty = Some(arm_presence_penalty);
        }
        if !opt_f64_eq(fixed["presence_penalty"].as_f64(), arm_presence_penalty) {
            return Err(failure(
                "Comparison arm provider presence_penalty differs from the frozen control descriptor",
            ));
        }

        let arm_instr = audit["instructions_sha256"].as_str().map(str::to_owned);
        if let Some(prev_instr) = &self.instructions_sha256 {
            if *prev_instr != arm_instr {
                return Err(failure(
                    "Comparison arms in the same case used mismatched provider instructions",
                ));
            }
        } else {
            self.instructions_sha256 = Some(arm_instr);
        }

        if !audit["wire_reasoning_effort"].is_null() && !audit["wire_reasoning_effort"].is_string()
        {
            return Err(failure(
                "Comparison arm receipt has invalid wire_reasoning_effort",
            ));
        }
        let arm_effort = audit["wire_reasoning_effort"].as_str().map(str::to_owned);
        if let Some(prev_effort) = &self.wire_reasoning_effort {
            if *prev_effort != arm_effort {
                return Err(failure(
                    "Comparison arms in the same case used mismatched wire_reasoning_effort",
                ));
            }
        } else {
            self.wire_reasoning_effort = Some(arm_effort);
        }

        if !audit["enable_thinking"].is_null() && !audit["enable_thinking"].is_boolean() {
            return Err(failure("Comparison arm receipt has invalid enable_thinking"));
        }
        let arm_thinking = audit["enable_thinking"].as_bool();
        if let Some(prev_thinking) = self.enable_thinking {
            if prev_thinking != arm_thinking {
                return Err(failure(
                    "Comparison arms in the same case used mismatched enable_thinking",
                ));
            }
        } else {
            self.enable_thinking = Some(arm_thinking);
        }

        if !audit["max_output_tokens"].is_null() && audit["max_output_tokens"].as_u64().is_none() {
            return Err(failure(
                "Comparison arm receipt has invalid max_output_tokens",
            ));
        }
        let arm_max_tokens = audit["max_output_tokens"].as_u64();
        if let Some(prev_max) = self.max_output_tokens {
            if prev_max != arm_max_tokens {
                return Err(failure(
                    "Comparison arms in the same case used mismatched max_output_tokens",
                ));
            }
        } else {
            self.max_output_tokens = Some(arm_max_tokens);
        }

        if !attempt["reported_model"].is_null() && !attempt["reported_model"].is_string() {
            return Err(failure("Comparison arm receipt has invalid reported_model"));
        }
        let arm_reported_model = attempt["reported_model"].as_str().map(str::to_owned);
        if let Some(orig_model) = original_reported_model {
            if !orig_model.is_null() && !orig_model.is_string() {
                return Err(failure(
                    "Original contextual decision has invalid reported_model",
                ));
            }
            if arm_reported_model.as_deref() != orig_model.as_str() {
                return Err(failure(
                    "Contextual comparison arm reported_model differs from the original decision",
                ));
            }
        }
        if let Some(prev_model) = &self.reported_model {
            if *prev_model != arm_reported_model {
                return Err(failure(
                    "Comparison arms in the same case used mismatched provider reported_model",
                ));
            }
        } else {
            self.reported_model = Some(arm_reported_model);
        }

        let arm_is_acp = attempt["stream_progress"]["wire"].as_str() == Some("acp_stdio")
            || audit["transport_profile"].as_str()
                == Some(crate::provider::AccessMode::Acp.profile());
        if let Some(prev_is_acp) = self.is_acp_wire {
            if prev_is_acp != arm_is_acp {
                return Err(failure(
                    "Comparison arms in the same case used mismatched transport wires",
                ));
            }
        } else {
            self.is_acp_wire = Some(arm_is_acp);
        }
        if original_acp_agent.is_some() && !arm_is_acp {
            return Err(failure(
                "Contextual comparison arm wire differs from the original ACP decision",
            ));
        }
        if arm_is_acp {
            let arm_acp_agent = attempt["stream_progress"]["acp_agent"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    failure("ACP comparison arm is missing stream_progress.acp_agent")
                })?;
            if let Some(orig_agent) = original_acp_agent {
                if !arm_acp_agent.eq_ignore_ascii_case(orig_agent.trim()) {
                    return Err(failure(
                        "Contextual comparison arm ACP agent differs from the original decision",
                    ));
                }
            }
            if let Some(prev_agent) = &self.acp_agent {
                if !prev_agent.eq_ignore_ascii_case(arm_acp_agent) {
                    return Err(failure(
                        "Comparison arms in the same case used mismatched ACP agents",
                    ));
                }
            } else {
                self.acp_agent = Some(arm_acp_agent.to_owned());
            }
        }

        Ok(())
    }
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

/// Verify the presented arm order and required sealed `unblinding` map on a case record.
pub(super) fn verify_arm_order(
    assessment_id: &str,
    case_index: usize,
    variants: &[Condition],
    case: &Value,
) -> Result<Vec<Condition>> {
    let arms = case["arms"]
        .as_array()
        .filter(|a| a.len() == variants.len())
        .ok_or_else(|| failure("A requested comparison arm is missing"))?;
    let unblinding = case
        .get("unblinding")
        .filter(|v| !v.is_null())
        .ok_or_else(|| {
            failure("Blind-twin assessment case is missing its sealed unblinding map")
        })?;
    let (assignments, expected_map) = blind_arm_presentation(assessment_id, case_index, variants);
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
    Ok(assignments.into_iter().map(|a| a.condition).collect())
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
    ) -> Result<Self> {
        super::validate_probes(&input.probes)?;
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
        self.prepare_for_projection(db, persona, probe, REPLAY_PROJECTION)
    }

    pub(in crate::neural) fn prepare_for_projection(
        &self,
        db: &Connection,
        persona: &Persona,
        probe: &Probe,
        projection: u64,
    ) -> Result<Inputs> {
        self.arms(probe.include_no_character)?;
        let control = if matches!(self, Self::ContextualResponse) {
            if probe.replay_decision.is_none()
                || probe.appraisal.is_some()
                || probe.reappraisal.is_some()
            {
                return Err(failure("own_baseline requires the original appraisal of a recorded contextual choice; omit appraisal and reappraisal"));
            }
            Some(persona)
        } else {
            None
        };
        prepare_for_projection(db, &persona.id, probe, control, projection)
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
        .filter(|n| *n <= s.observation_through)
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
    if then.provider.configuration_sha256()? != config
        || receipt["audit"]["configuration_sha256"] != config
    {
        return Err(failure(
            "The original completed input does not bind this exact reasoning configuration",
        ));
    }
    if persona.provider.mode == crate::provider::AccessMode::Acp {
        if let Some(pinned) = persona
            .provider
            .acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("auto"))
        {
            if receipt["stream_progress"]["wire"].as_str() == Some("acp_stdio")
                && !receipt["stream_progress"]["acp_agent"]
                    .as_str()
                    .map(str::trim)
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(pinned))
            {
                return Err(failure(
                    "The original completed input used a different ACP agent than the pinned reasoning configuration",
                ));
            }
        }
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
    let contract = FeatureContract::standard_ref();

    let compass = tray::compass(&s.data).ok_or_else(|| {
        failure("This choice did not receive both a verified contextual response and its own baseline")
    })?;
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
        .evaluate(contract, &retained_ctx.appraisal)
        .map_err(failure)?;
    let expected_ctx_id = crate::persona_model::digest(&expected_ctx).map_err(failure)?;
    if expected_ctx_id != ctx_digest || retained_ctx != expected_ctx {
        return Err(failure(
            "The recorded contextual response differs from the original owned evaluation",
        ));
    }
    let expected_base = package
        .evaluate(contract, &Appraisal::default())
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
        Some(s.observation_through),
    )?
    .ok_or_else(|| failure("Missing original appraisal provenance"))?;
    let source = appraisal_source(db, s, &origin, ctx_ref, &retained_ctx.appraisal)?;
    Ok(json!({
        "character_use": usage,
        "appraisal_source": source,
        "package": digest,
        "configuration_sha256": config,
        "contextual": ctx_ref,
        "own_baseline": base_ref,
        "scope": "common outputs"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::PersonaOrigin;
    use crate::provider::{
        AccessMode, AccountBindingReference, CapabilityEvidence, CredentialReference,
        DirectSettings, SecretReference,
    };
    use std::collections::{BTreeMap, BTreeSet};

    fn test_persona_for_mode(mode: AccessMode) -> Persona {
        let endpoint_url = match mode {
            AccessMode::RemoteEndpoint => Some("https://gpu.example.com/v1".to_owned()),
            _ => None,
        };
        let acp_agent = (mode == AccessMode::Acp).then(|| "auto".to_owned());
        let provider = DirectSettings {
            mode,
            model: "qwen3-32b".to_owned(),
            effort: "medium".to_owned(),
            max_output_tokens: None,
            endpoint_url,
            custom_headers: BTreeMap::new(),
            acp_agent,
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
        Persona {
            id: "maya".to_owned(),
            label: "Maya".to_owned(),
            seed: "seed".to_owned(),
            seed_author: "operator".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("deadbeef".to_owned()),
            epoch: 2,
            lifecycle: "active".to_owned(),
            provider,
        }
    }

    #[test]
    fn remote_endpoint_control_sets_null_presence_penalty_and_verifies() {
        let remote = test_persona_for_mode(AccessMode::RemoteEndpoint);
        let params = matched_control_params(&remote).expect("remote control params");
        assert_eq!(
            params["temperature"],
            json!(crate::provider::CHAT_COMPLETIONS_TEMPERATURE)
        );
        assert!(
            params["presence_penalty"].is_null(),
            "RemoteEndpoint must set presence_penalty to null to match chat_completions.rs"
        );
        verify_fixed_control(&params, &remote).expect("remote control verifies");

        // A stale 0.4 presence_penalty on RemoteEndpoint must fail verification.
        let mut stale = params.clone();
        stale["presence_penalty"] = json!(crate::provider::CHAT_COMPLETIONS_PRESENCE_PENALTY);
        assert!(verify_fixed_control(&stale, &remote).is_err());

        // LocalLlm and ColabCli keep CHAT_COMPLETIONS_PRESENCE_PENALTY = 0.4.
        for mode in [AccessMode::LocalLlm, AccessMode::ColabCli] {
            let local = test_persona_for_mode(mode);
            let local_params = matched_control_params(&local).expect("local control params");
            assert_eq!(
                local_params["temperature"],
                json!(crate::provider::CHAT_COMPLETIONS_TEMPERATURE)
            );
            assert_eq!(
                local_params["presence_penalty"],
                json!(crate::provider::CHAT_COMPLETIONS_PRESENCE_PENALTY)
            );
            verify_fixed_control(&local_params, &local).expect("local control verifies");
        }

        // Non-chat-completions modes keep both temperature and presence_penalty null.
        let platform = test_persona_for_mode(AccessMode::PlatformApiKey);
        let plat_params = matched_control_params(&platform).expect("platform control params");
        assert!(plat_params["temperature"].is_null());
        assert!(plat_params["presence_penalty"].is_null());
        verify_fixed_control(&plat_params, &platform).expect("platform control verifies");
    }

    #[test]
    fn case_control_parity_enforces_remote_endpoint_acp_web_search_and_wire_params() {
        let remote = test_persona_for_mode(AccessMode::RemoteEndpoint);
        let fixed_remote = matched_control_params(&remote).expect("remote fixed");
        let arm_ok = json!({
            "reported_model": "qwen3-32b",
            "audit": {
                "temperature": crate::provider::CHAT_COMPLETIONS_TEMPERATURE,
                "presence_penalty": null,
                "instructions_sha256": "aaa",
                "wire_reasoning_effort": "medium",
                "enable_thinking": true,
                "max_output_tokens": 2048,
                "transport_profile": AccessMode::RemoteEndpoint.profile(),
            }
        });
        let mut parity = CaseControlParity::default();
        parity
            .observe_arm(&fixed_remote, &arm_ok, None, None)
            .expect("arm 1 ok");
        parity
            .observe_arm(&fixed_remote, &arm_ok, None, None)
            .expect("arm 2 ok");

        // web_search non-null rejected.
        let mut with_web_search = arm_ok.clone();
        with_web_search["web_search"] = json!({"queries": ["live news"]});
        let mut ws_parity = CaseControlParity::default();
        let ws_err = ws_parity
            .observe_arm(&fixed_remote, &with_web_search, None, None)
            .expect_err("web_search arm must be rejected")
            .to_string();
        assert!(ws_err.contains("web_search"), "{ws_err}");

        // Cross-arm reported_model mismatch rejected.
        let mut diff_model = arm_ok.clone();
        diff_model["reported_model"] = json!("qwen3-72b");
        let mut model_parity = CaseControlParity::default();
        model_parity
            .observe_arm(&fixed_remote, &arm_ok, None, None)
            .expect("arm 1 ok");
        assert!(model_parity
            .observe_arm(&fixed_remote, &diff_model, None, None)
            .is_err());

        // ContextualResponse original reported_model mismatch rejected.
        let mut ctx_parity = CaseControlParity::default();
        assert!(ctx_parity
            .observe_arm(&fixed_remote, &arm_ok, Some(&json!("different-model")), None)
            .is_err());

        // Cross-arm wire_reasoning_effort, enable_thinking, and max_output_tokens mismatches rejected.
        for (field, mutated) in [
            ("wire_reasoning_effort", json!("high")),
            ("enable_thinking", json!(false)),
            ("max_output_tokens", json!(4096)),
        ] {
            let mut p = CaseControlParity::default();
            p.observe_arm(&fixed_remote, &arm_ok, None, None)
                .expect("arm 1 ok");
            let mut arm2 = arm_ok.clone();
            arm2["audit"][field] = mutated;
            let err = p
                .observe_arm(&fixed_remote, &arm2, None, None)
                .expect_err("mismatched wire parameter must be rejected")
                .to_string();
            assert!(err.contains(field), "expected {field} in error: {err}");
        }

        // ACP cross-arm acp_agent mismatch rejected; matching acp_agent accepted.
        let acp_persona = test_persona_for_mode(AccessMode::Acp);
        let fixed_acp = matched_control_params(&acp_persona).expect("acp fixed");
        let acp_arm_claude = json!({
            "reported_model": "acp/claude:sonnet",
            "stream_progress": { "wire": "acp_stdio", "acp_agent": "claude" },
            "audit": {
                "instructions_sha256": "bbb",
                "transport_profile": AccessMode::Acp.profile(),
            }
        });
        let mut acp_arm_gemini = acp_arm_claude.clone();
        acp_arm_gemini["stream_progress"]["acp_agent"] = json!("gemini_cli");

        let mut acp_ok = CaseControlParity::default();
        acp_ok
            .observe_arm(
                &fixed_acp,
                &acp_arm_claude,
                Some(&json!("acp/claude:sonnet")),
                Some("claude"),
            )
            .expect("acp arm 1 ok");
        acp_ok
            .observe_arm(
                &fixed_acp,
                &acp_arm_claude,
                Some(&json!("acp/claude:sonnet")),
                Some("claude"),
            )
            .expect("acp arm 2 ok");

        let mut acp_mismatch = CaseControlParity::default();
        acp_mismatch
            .observe_arm(&fixed_acp, &acp_arm_claude, None, None)
            .expect("acp arm 1 ok");
        let err = acp_mismatch
            .observe_arm(&fixed_acp, &acp_arm_gemini, None, None)
            .expect_err("mismatched acp_agent must be rejected")
            .to_string();
        assert!(err.contains("ACP agents"), "{err}");

        // Contextual ACP mismatch against original decision's acp_agent rejected.
        let mut acp_ctx_mismatch = CaseControlParity::default();
        assert!(acp_ctx_mismatch
            .observe_arm(
                &fixed_acp,
                &acp_arm_claude,
                Some(&json!("acp/claude:sonnet")),
                Some("opencode"),
            )
            .is_err());
    }

    #[test]
    fn blind_arm_presentation_and_verify_arm_order_are_deterministic_and_tamper_evident() {
        let variants = [Condition::Active, Condition::Candidate, Condition::Omitted];
        let (assignments, unblinding) = blind_arm_presentation("assessment-abc123", 0, &variants);
        assert_eq!(assignments.len(), 3);
        let arms: Vec<Value> = assignments
            .iter()
            .map(|slot| json!({ "blind_label": slot.label, "arm": slot.condition.name() }))
            .collect();
        let case = json!({ "unblinding": unblinding, "arms": arms });
        let verified = verify_arm_order("assessment-abc123", 0, &variants, &case)
            .expect("valid unblinding verifies");
        assert_eq!(
            verified,
            assignments.iter().map(|s| s.condition).collect::<Vec<_>>()
        );

        // Tampering with blind_label fails verification.
        let mut tampered = case.clone();
        tampered["arms"][0]["blind_label"] = json!("Arm Z");
        assert!(verify_arm_order("assessment-abc123", 0, &variants, &tampered).is_err());
    }
}
