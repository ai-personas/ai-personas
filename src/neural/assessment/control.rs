//! The requested experimental subject, not a policy for ordinary choices.
use super::{arm::Condition, prepare_with_projection, Inputs, REPLAY_PROJECTION};
use crate::neural::{
    character, character_paths, failure,
    protocol::Persona,
    provider_evidence::Accepted,
    revision_uses, store,
    tools::{ActiveControl, AssessModel, Probe},
    Result,
};
use crate::persona_model::{Appraisal, FeatureContract};
use rusqlite::Connection;
use serde_json::{json, Value};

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
        version: u32,
    ) -> Result<Self> {
        let active = persona
            .model
            .as_deref()
            .ok_or_else(|| failure("Activate a character before comparing its behavior"))?;
        if input.control.is_some() && version < 18 {
            return Err(failure(
                "This decision input did not offer an active control selection",
            ));
        }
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
/// much later reuse (or even a fresh identical appraisal) is not its author.
fn appraisal_source(
    db: &Connection,
    s: &crate::neural::context::Snapshot,
    view: &Value,
) -> Result<Value> {
    let origin = &view["provenance"];
    let call = origin["invocation"]
        .as_str()
        .ok_or_else(|| failure("Missing original appraisal decision"))?;
    let seq = origin["event"]
        .as_i64()
        .filter(|n| *n <= s.observation_through.unwrap_or(s.cursor))
        .ok_or_else(|| failure("Appraisal must have reached this choice"))?;
    let (kind, id): (String, String) = db.query_row(
        "SELECT kind,digest FROM events WHERE seq=?1 AND actor=?2 AND target=?2 AND work=?3 AND invocation=?4",
        rusqlite::params![seq, s.actor, s.work, call], |r| Ok((r.get(0)?,r.get(1)?)))?;
    let event: Value = store::object(db, &id)?;
    let result: Value = store::object(
        db,
        event["result"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
            .ok_or_else(|| failure("Missing original appraisal result"))?,
    )?;
    if kind == "appraisal_selected"
        && origin["method"] == "pre_decision_appraisal"
        && event["method"] == "pre_decision_appraisal"
    {
        let (snap_dig, resp_dig, receipt_dig): (String, String, String) = db.query_row(
            "SELECT snapshot, response, receipt FROM invocations WHERE id=?1 AND actor=?2 AND work=?3 AND state='probe_complete'",
            rusqlite::params![call, s.actor, s.work],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        store::verify_completion(
            db,
            call,
            &s.actor,
            &s.work,
            &snap_dig,
            &resp_dig,
            &receipt_dig,
            "probe_complete",
        )?;
        let snap: Value = store::object(db, &snap_dig)?;
        let attempt: Value = store::object(db, &receipt_dig)?;
        let prompt = snap["prompt"]
            .as_str()
            .ok_or_else(|| failure("Missing original pre-decision appraisal prompt"))?;
        let resp_bytes = store::bytes(db, &resp_dig)?;
        crate::neural::provider_evidence::check_final(db, &receipt_dig, &attempt, &resp_bytes)?;
        let (parsed, parsed_reason) = crate::neural::appraisal_phase::parse_response(
            &resp_bytes,
            snap["data"]["now_unix"].as_i64(),
        )?;
        let through = snap["observation_through"].as_i64().unwrap_or(0);
        if snap["purpose"] != "pre_decision_appraisal"
            || snap["actor"] != s.actor
            || snap["work"] != s.work
            || snap["model"] != json!(s.model)
            || snap["epoch"] != s.epoch
            || seq <= through
            || attempt["response_completed"] != true
            || attempt["audit"]["invocation_id"] != call
            || attempt["audit"]["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes())
            || origin["record"] != format!("object:{id}")
            || origin["request"] != format!("object:{snap_dig}")
            || origin["response"] != format!("object:{resp_dig}")
            || event["reason"] != parsed_reason
            || result["evaluation"] != view["reference"]
            || parsed != Some(serde_json::from_value(view["appraisal"].clone())?)
        {
            return Err(failure(
                "The pre-decision contextual response does not match its owner’s appraisal call",
            ));
        }
        return Ok(json!({
            "decision": format!("experience:{call}@1"),
            "event": format!("experience:event-{seq}@1"),
            "method": origin["method"],
        }));
    }
    let choice = crate::neural::accepted_choice::Choice::load(db, &s.actor, &s.work, call)?;
    let reply = &choice.accepted.response;
    let appraisal = match (kind.as_str(), origin["method"].as_str()) {
        ("appraisal_selected", Some(method @ ("next_context.appraisal" | "before_action")))
            if event["method"] == method =>
        {
            let next = &reply["next_context"]["appraisal"];
            let expected = if method == "before_action" {
                "before_action"
            } else {
                "evaluate"
            };
            (next["kind"] == expected).then(|| next["appraisal"].clone())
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
        || result["evaluation"] != view["reference"]
        || appraisal
            .map(serde_json::from_value::<Appraisal>)
            .transpose()?
            != Some(serde_json::from_value(view["appraisal"].clone())?)
    {
        return Err(failure(
            "The contextual response does not match its owner’s earlier appraisal choice",
        ));
    }
    Ok(
        json!({"decision":format!("experience:{call}@1"),"event":format!("experience:event-{seq}@1"),"method":origin["method"]}),
    )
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
    let c = &s.data["last_contextual_evaluation"];
    let b = &s.data["baseline_character"];
    if !c["outputs"].is_object()
        || !b["outputs"].is_object()
        || accepted.binding == "accepted_record"
    {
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
    let supplied = character::supply_body(
        s,
        &accepted.input_digest,
        &accepted.receipt_digest,
        &response,
        receipt,
    );
    let usage = character::original_use(db, &s.invocation, &supplied)?.ok_or_else(|| {
        failure("This control requires the choice’s original character-use edition")
    })?;
    let package = character_paths::package(db, digest, &s.actor)?;
    let contract = FeatureContract::standard();
    for (view, appraisal) in [
        (b, Appraisal::default()),
        (c, serde_json::from_value(c["appraisal"].clone())?),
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
    Ok(
        json!({"character_use":usage,"appraisal_source":appraisal_source(db, s, c)?,"package":digest,"configuration_sha256":config,
        "contextual":c["reference"],"own_baseline":b["reference"],"scope":"common outputs only; option inclinations unchanged"}),
    )
}
