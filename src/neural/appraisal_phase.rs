//! Lightweight persona-authored situational appraisal preceding consequential
//! decisions. The persona itself interprets the incoming observations; the host
//! evaluates the persona's own numerical weights before the substantive decision
//! is prepared. No host-inferred semantics, no forced action, and no extra call
//! when an existing contextual appraisal remains applicable.
use super::{
    character, context, failure, id, now,
    protocol::{AppraisalUse, Participation, Persona},
    runner,
    store::{self, Store},
    Result,
};
use crate::{
    persona_model::{
        projection, Appraisal, AppraisalReconsideration, FeatureContract, FeatureValue,
    },
    provider,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const APPRAISAL_INSTRUCTIONS: &str = r#"You are appraising the current situation right BEFORE your decision so your own numerical character network can evaluate how you naturally respond to this moment.
Return one compact, minified single-line JSON object (no extra whitespace, indentation, or newlines) conforming strictly to appraisal_schema (including all four required top-level keys: "kind", "reason", "features", and "reconsideration"):
- Set kind="appraise" to score the situational inputs and modeled affect (valence, arousal, dominance) grounded in the observations below.
- Set kind="baseline" (with features=[] and reconsideration=null) ONLY if you genuinely want all situational inputs treated as unknown ([0.0, 0.0]).
Rules:
1. Appraise candidly from the events, observations, ideas, opportunities, peer messages, feedback, and stakes below, through YOUR OWN character's lens and sensitivities (your_baseline_character and your_signed_model_weights)—not as a generic or consensus observer. Different personas legitimately attend to different aspects of the same situation (for example, an exploratory, persistent character notices live unknowns and viable new avenues where a cautious verifier attends first to settled local bounds or risks). Your modeled affect (valence, arousal, dominance) should reflect how THIS moment genuinely lands for YOU right now.
2. Score ONLY the 18 situational and emotional INPUT axes listed in input_axes (uncertainty, ambiguity, novelty, evidence_conflict, consequence, reversibility, urgency, peer_relevance, obligation_gap, feasible_work, progress, repetition, integration_gap, social_opportunity, criticism, valence, arousal, dominance). NEVER score the 12 trait/inclination output names listed in output_inclination_axes_do_not_score (exploration, verification, clarification, collaboration, challenge, revision, integration, persistence, initiative, warmth, assertiveness, detail) and NEVER back-solve or fudge input scores to target a desired output inclination—report your genuine perception and let your own numerical network (h = ReLU(Uv + c); y = tanh(b + Wv + Vh)) compute your inclinations.
3. Calibrate magnitudes across the full bipolar [-1.0, +1.0] scale grounded in the current observations and the decision right in front of you (consult bipolar_calibration_guide in the interface definitions):
   - Reserve extreme magnitudes (|value| >= 0.65) for genuinely acute or clear-cut conditions bearing directly on this decision; use moderate magnitudes (±0.20..±0.55) for ordinary active or subdued conditions so your character network stays responsive (active ReLU gating and non-saturated tanh slopes 1 - y^2).
   - Use NEGATIVE values (-0.20..-0.90) whenever observations genuinely ground low, calm, resolved, absent, or opposite conditions, and POSITIVE values (+0.20..+0.90) whenever observations genuinely ground high, active, unresolved, or pressing conditions.
   - Omit an input axis ONLY when current observations give you no basis to judge it (unknown -> [0.0, 0.0]), NEVER merely because the condition is calm, low, or negative; use near-zero (-0.15..+0.15) when observations genuinely ground a mixed or neutral state.
4. Score completely FRESH from the current observations below. If previously_scored_axes is present, it lists only which input axis names were previously considered (without prior values) so you can re-evaluate whether they changed or resolved—NEVER anchor on prior appraisal numbers or assume earlier states persist.
5. Focus, conciseness & output budget: score ONLY the axes where fresh situational weather is clearly evidenced right now—typically 3–6 active axes prioritized from your_model_sensitivities, your_signed_model_weights, and modeled affect (valence, arousal, dominance). Omit uninvolved or unknown axes so (0.0, known=0) masking stays honest (never pad with filler axes). Keep "reason" to 1 concise sentence (<= 25 words) and each feature "interpretation" to 1 crisp clause (<= 15 words) so the entire minified JSON object stays compact (<= 350 tokens).
6. Grounding & handle hygiene: each item in features requires {"axis", "value", "evidence", "interpretation"} where axis is an exact ID from input_axes, value is a finite number in [-1.0, 1.0], interpretation is 1 crisp clause (<= 15 words) grounded in what happened, and evidence is a nonempty list of exact colon-delimited handle strings copied verbatim ONLY from available_evidence_handles. Prefer concise IMMUTABLE observation/mandate handles ('experience:event-<seq>@1', 'experience:call-<id>@1', 'work:work-<id>@<rev>') whenever an observed event or brief grounds the score, citing mutable 'outcome:...@<rev>' or 'asset:...@<rev>' handles only for facts visible solely on those records (concurrent peer edits bump outcome/asset revisions and immediately stale appraisals pinned to old revisions). NEVER invent handles, NEVER cite handles absent from available_evidence_handles, NEVER write JSON dot/bracket paths (e.g. 'recent_observations[0].body'), and NEVER write bare JSON keys (e.g. 'recent_observations', 'work', 'need_standing', 'open_outcomes', 'participation').
7. Always include the top-level "reconsideration" key: normally set "reconsideration": null (required when kind="baseline", and strongly preferred whenever default event-driven refresh suffices). Only set an object {"condition": "...", "at_unix": <int|null>, "event_kind": <string|null>} when you need a specific refresh trigger; ALWAYS set "at_unix": null unless scheduling a FUTURE expiration deadline strictly greater than now_unix (for example now_unix + 300)—NEVER copy now_unix into at_unix. Set "event_kind": null unless naming an exact incoming event kind.
8. Do not choose actions, run tools, or draft replies here—only emit the single-line JSON appraisal of what is happening right now."#;

fn bipolar_calibration_guide() -> Value {
    json!({
        "forward_pass": {
            "encoding": "Each scored axis supplies [value, 1.0]; each omitted unknown axis supplies [0.0, 0.0] (distinct from a scored 0.0 which supplies [0.0, 1.0]).",
            "equations": "h = ReLU(U*v + c); y = tanh(b + W*v + V*h)",
            "sensitivity_note": "Away from a ReLU threshold, dy_o/dv_j = (1 - y_o^2) * (W[o,2j] + sum_u V[o,u]*1(h_u>0)*U[u,2j]). Routine scores in [-0.75, +0.55] keep ReLU interaction gates selective and avoid saturating |y| >= 0.90 where (1 - y^2) <= 0.19."
        },
        "magnitude_bands": [
            {"range": "[-1.00, -0.60]", "meaning": "Strongly low, absent, opposite, resolved, or calm condition on this decision."},
            {"range": "[-0.55, -0.20]", "meaning": "Moderately low, routine, or subdued condition on this decision."},
            {"range": "[-0.15, +0.15]", "meaning": "Known mixed, balanced, or near-neutral condition (distinct from omitting an unknown axis)."},
            {"range": "[+0.20, +0.55]", "meaning": "Moderately high, active, open, or salient condition on this decision."},
            {"range": "[+0.60, +1.00]", "meaning": "Strongly high, acute, or intense condition bearing directly on this decision."}
        ],
        "situational_axis_anchors": {
            "uncertainty": "[-0.8..-0.3] facts, outcome, or scope are settled and well-characterized; [+0.2..+0.5] moderate open questions or unverified hypotheses; [+0.6..+0.9] major unresolved unknowns directly shaping this decision.",
            "ambiguity": "[-0.8..-0.3] requirements, goals, and criteria are explicit and clear; [+0.2..+0.5] partial specification or open interpretation; [+0.6..+0.9] underspecified, shifting, or conflicting intent.",
            "novelty": "[-0.8..-0.3] familiar, settled, or routine territory; [+0.2..+0.5] a fresh angle or variation on ongoing work; [+0.6..+0.9] unfamiliar, uncharted, or newly opened problem territory.",
            "evidence_conflict": "[-0.8..-0.3] observations, results, and viewpoints align consistently; [+0.2..+0.5] moderate tension or discrepancy across sources, results, or viewpoints; [+0.6..+0.95] direct contradiction between observations, results, or claims.",
            "consequence": "[-0.7..-0.2] low-stakes local check or minor step; [+0.2..+0.55] meaningful component or methodological choice; [+0.65..+0.95] high-stakes external commitment, final decision, or major turning point.",
            "reversibility": "[-0.9..-0.4] difficult or impossible to undo once taken; [+0.2..+0.55] revisable with moderate rework cost; [+0.6..+0.9] cleanly and cheaply reversible.",
            "urgency": "[-0.8..-0.3] no time pressure or deadline; [+0.2..+0.5] timely follow-up or coordination helpful; [+0.6..+0.95] explicit imminent deadline or urgent wake.",
            "peer_relevance": "[-0.7..-0.2] self-contained solo step; [+0.2..+0.55] peer context, input, or coordination moderately relevant; [+0.6..+0.95] direct peer dependency, review handoff, or active coordination.",
            "obligation_gap": "[-0.8..-0.3] commitments and goals appear satisfied; [+0.2..+0.55] ongoing work still remaining on commitments or goals; [+0.65..+0.95] substantial unmet, newly accepted, or reopened obligation.",
            "feasible_work": "[-0.8..-0.2] blocked on external input with no independent steps available; [+0.2..+0.55] clear bounded next step available; [+0.6..+0.9] strong, immediately executable avenues available.",
            "progress": "[-0.8..-0.2] setback, failure, or stalled progress; [+0.15..+0.55] incremental advance or learning; [+0.6..+0.9] major milestone, breakthrough, or strong convergence.",
            "repetition": "[-0.8..-0.3] fresh step or distinct new direction; [+0.2..+0.5] partially repetitive or revisiting similar ground; [+0.6..+0.95] repeating unchanged actions, retries, or messages without new information.",
            "integration_gap": "[-0.8..-0.3] parts are coherent and aligned; [+0.2..+0.55] separate pieces still need assembly or alignment; [+0.65..+0.95] concrete interface mismatch or unresolved integration gap.",
            "social_opportunity": "[-0.7..-0.2] solo execution moment with little social opening; [+0.2..+0.55] moderate opening for peer exchange or sync; [+0.6..+0.9] direct message, invitation, or collaborative exchange.",
            "criticism": "[-0.8..-0.3] no pushback or supportive feedback; [+0.2..+0.5] mild caveat, question, or refinement suggestion; [+0.6..+0.95] direct critique, dissent, or rejection.",
            "valence": "[-0.8..-0.2] felt strain, frustration, or dissatisfaction; [-0.15..+0.15] even-keeled neutral affect; [+0.2..+0.7] satisfaction, curiosity, or positive engagement.",
            "arousal": "[-0.7..-0.2] calm, low-activation pace; [+0.15..+0.45] alert, focused engagement; [+0.5..+0.85] heightened activation or intensity.",
            "dominance": "[-0.7..-0.2] constrained, blocked, or uncertain footing; [+0.15..+0.45] steady agency over tools and direction; [+0.5..+0.85] strong command and clear agency."
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppraisedAxis {
    axis: String,
    value: f64,
    evidence: Vec<String>,
    interpretation: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconsiderationInput {
    condition: String,
    at_unix: Option<i64>,
    event_kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreDecisionPayload {
    kind: String,
    reason: String,
    features: Vec<AppraisedAxis>,
    reconsideration: Option<ReconsiderationInput>,
}

/// Parse a pre-decision appraisal response into its canonical Appraisal (or None for baseline).
/// When `observed_at` is supplied, an exact echo of `observed_at` in `reconsideration.at_unix`
/// is normalized to `None` (no clock expiry) while strictly future deadlines remain intact and
/// genuinely past deadlines (`< observed_at`) are preserved for strict rejection.
pub(super) fn parse_response(
    bytes: &[u8],
    observed_at: Option<i64>,
) -> Result<(Option<Appraisal>, String)> {
    let raw = crate::files::parse_json_unique(bytes)
        .map_err(|e| failure(format!("invalid pre-decision appraisal JSON: {e:?}")))?;
    let Some(top) = raw.as_object() else {
        return Err(failure("pre-decision appraisal JSON must be an object"));
    };
    for req_key in ["kind", "reason", "features", "reconsideration"] {
        if !top.contains_key(req_key) {
            return Err(failure(format!(
                "pre-decision appraisal JSON missing required key '{req_key}'"
            )));
        }
    }
    if let Some(rec_val) = top.get("reconsideration").filter(|v| !v.is_null()) {
        let Some(rec_obj) = rec_val.as_object() else {
            return Err(failure(
                "pre-decision appraisal reconsideration must be an object or null",
            ));
        };
        for req_key in ["condition", "at_unix", "event_kind"] {
            if !rec_obj.contains_key(req_key) {
                return Err(failure(format!(
                    "pre-decision appraisal reconsideration missing required key '{req_key}'"
                )));
            }
        }
    }
    let payload: PreDecisionPayload = serde_json::from_value(raw)?;
    if payload.reason.trim().is_empty() {
        return Err(failure("pre-decision appraisal needs a nonblank reason"));
    }
    match payload.kind.as_str() {
        "baseline" => {
            if !payload.features.is_empty() {
                return Err(failure(
                    "baseline pre-decision appraisal must have empty features",
                ));
            }
            if payload.reconsideration.is_some() {
                return Err(failure(
                    "baseline pre-decision appraisal must set reconsideration to null",
                ));
            }
            Ok((None, payload.reason))
        }
        "appraise" => {
            let mut features = BTreeMap::new();
            for item in payload.features {
                if features.contains_key(&item.axis) {
                    return Err(failure(format!(
                        "duplicate appraisal axis '{}'",
                        item.axis
                    )));
                }
                features.insert(
                    item.axis,
                    FeatureValue {
                        value: Some(item.value),
                        evidence: item.evidence,
                        interpretation: item.interpretation,
                    },
                );
            }
            let reconsideration = payload.reconsideration.map(|r| {
                let at_unix = match (r.at_unix, observed_at) {
                    (Some(deadline), Some(now_ts)) if deadline == now_ts => None,
                    (other, _) => other,
                };
                AppraisalReconsideration {
                    condition: r.condition,
                    at_unix,
                    event_kind: r.event_kind,
                }
            });
            Ok((
                Some(Appraisal {
                    features,
                    reconsideration,
                }),
                payload.reason,
            ))
        }
        other => Err(failure(format!("unknown pre-decision appraisal kind '{other}'"))),
    }
}

/// Static Unix-second bounds for GBNF/llguidance/xgrammar schema cacheability
/// (compact 2-branch 10-digit regex; commit strictly validates `> prepared.observed_at`).
const STATIC_UNIX_SECONDS_MIN: i64 = 1_700_000_000;
const STATIC_UNIX_SECONDS_MAX: i64 = 3_999_999_999;

fn local_llm_appraisal_schema(
    contract: &FeatureContract,
    evidence_refs: &[String],
) -> Value {
    let axis_ids: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    let baseline_branch = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {"const": "baseline"},
            "reason": {"type": "string", "minLength": 1},
            "features": {"type": "array", "maxItems": 0},
            "reconsideration": {"type": "null"}
        },
        "required": ["kind", "reason", "features", "reconsideration"]
    });
    if evidence_refs.is_empty() {
        return baseline_branch;
    }
    let appraise_branch = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {"const": "appraise"},
            "reason": {"type": "string", "minLength": 1},
            "features": {
                "type": "array",
                "minItems": 1,
                "maxItems": 10,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "axis": {"type": "string", "enum": axis_ids},
                        "value": {"type": "number", "minimum": -1.0, "maximum": 1.0},
                        "evidence": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 2,
                            "items": {"type": "string", "enum": evidence_refs}
                        },
                        "interpretation": {"type": "string", "minLength": 1}
                    },
                    "required": ["axis", "value", "evidence", "interpretation"]
                }
            },
            "reconsideration": {
                "oneOf": [
                    {"type": "null"},
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "condition": {"type": "string", "minLength": 1},
                            "at_unix": {
                                "oneOf": [
                                    {"type": "null"},
                                    {
                                        "type": "integer",
                                        "minimum": STATIC_UNIX_SECONDS_MIN,
                                        "maximum": STATIC_UNIX_SECONDS_MAX
                                    }
                                ]
                            },
                            "event_kind": {
                                "oneOf": [
                                    {"type": "null"},
                                    {"type": "string", "minLength": 1}
                                ]
                            }
                        },
                        "required": ["condition", "at_unix", "event_kind"]
                    }
                ]
            }
        },
        "required": ["kind", "reason", "features", "reconsideration"]
    });
    json!({
        "oneOf": [appraise_branch, baseline_branch]
    })
}

fn appraisal_schema(contract: &FeatureContract) -> Value {
    let axis_ids: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {"type": "string", "enum": ["appraise", "baseline"]},
            "reason": {"type": "string"},
            "features": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "axis": {"type": "string", "enum": axis_ids},
                        "value": {"type": "number"},
                        "evidence": {
                            "type": "array",
                            "description": "Nonempty list of exact colon-delimited handle strings copied verbatim ONLY from available_evidence_handles (e.g. 'work:work-...@1', 'experience:event-...@1', 'outcome:outcome-...@1', 'asset:asset-...@1'). Never use JSON dot/bracket paths or bare JSON keys like 'recent_observations'.",
                            "items": {"type": "string"}
                        },
                        "interpretation": {"type": "string"}
                    },
                    "required": ["axis", "value", "evidence", "interpretation"]
                }
            },
            "reconsideration": {
                "description": "Normally null (required when kind='baseline' and strongly preferred whenever default event-driven refresh suffices). Supply an object only to set a custom refresh trigger.",
                "anyOf": [
                    {"type": "null"},
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "condition": {
                                "type": "string",
                                "description": "Non-empty condition describing when to refresh this appraisal."
                            },
                            "at_unix": {
                                "type": ["integer", "null"],
                                "description": "MUST be null unless scheduling a FUTURE expiration deadline strictly greater than now_unix (e.g. now_unix + 300). NEVER echo now_unix here."
                            },
                            "event_kind": {
                                "type": ["string", "null"],
                                "description": "Optional exact incoming event kind, or null."
                            }
                        },
                        "required": ["condition", "at_unix", "event_kind"]
                    }
                ]
            }
        },
        "required": ["kind", "reason", "features", "reconsideration"]
    })
}

fn stored_tool_result(db: &Connection, event: &Value) -> Option<Value> {
    let digest = event["body"]["result"].as_str()?.strip_prefix("object:")?;
    store::object::<Value>(db, digest).ok()
}

fn result_indicates_failure(result: &Value) -> bool {
    let failed = |obj: &Value| -> bool {
        obj.get("success").and_then(Value::as_bool) == Some(false)
            || obj.get("timed_out").and_then(Value::as_bool) == Some(true)
            || obj
                .get("exit_code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            || obj
                .get("error")
                .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))
            || obj
                .get("failure")
                .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))
            || obj
                .get("asset_update_failed")
                .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))
    };
    failed(result) || result.get("result").is_some_and(failed)
}

fn is_bookkeeping_event(event: &Value) -> bool {
    matches!(
        event["kind"].as_str(),
        Some(
            "appraisal_selected"
                | "decision_rejected"
                | "provider_failure"
                | "inference_recovery_scheduled"
                | "context_recovery_scheduled"
                | "output_recovery_scheduled"
                | "character_input_unverified"
                | "recovered_invocation"
                | "runner_failure"
        )
    ) || event["body"]["bootstrap"] == true
}

fn is_assessment_tool_result(event: &Value, actor: &str) -> bool {
    event["kind"].as_str() == Some("tool_result")
        && event["actor"].as_str() == Some(actor)
        && event["body"]["tool"].as_str() == Some("persona.assess")
}

fn is_failed_execution_tool_result(db: &Connection, event: &Value, actor: &str) -> bool {
    if event["kind"].as_str() != Some("tool_result") || event["actor"].as_str() != Some(actor) {
        return false;
    }
    let tool = event["body"]["tool"].as_str().unwrap_or("");
    if matches!(
        tool,
        "command.local"
            | "command.run"
            | "web.fetch"
            | "web.search"
            | "web.browse"
            | "compute.run"
            | "geometry.render"
            | "geometry.install"
            | "document.print_html"
            | "document.render_pdf"
            | "workspace.write"
            | "workspace.edit"
            | "workspace.bundle"
    ) {
        return stored_tool_result(db, event).is_some_and(|r| result_indicates_failure(&r));
    }
    false
}

fn is_high_signal_tool_result(db: &Connection, event: &Value, actor: &str) -> bool {
    is_assessment_tool_result(event, actor) || is_failed_execution_tool_result(db, event, actor)
}

fn text_mentions_handle(text: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "asset:",
        "delivery:",
        "outcome:",
        "agreement:",
        "package_review:",
        "experience:",
        "human_request:",
        "handoff:",
        "object:",
    ];
    PREFIXES.iter().any(|&p| text.contains(p))
}

fn is_high_signal_peer_message(event: &Value, actor: &str) -> bool {
    if event["actor"].as_str() == Some(actor) || event["kind"].as_str() != Some("message") {
        return false;
    }
    if event["body"]["references"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
        || event["body"]["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        || event["body"]["reply_to"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
    {
        return true;
    }
    let text = event["body"]["text"].as_str().unwrap_or("");
    text_mentions_handle(text)
}

fn had_prior_message_from(
    db: &Connection,
    work_id: &str,
    actor: &str,
    sender: &str,
    origin_through: i64,
) -> Result<bool> {
    if origin_through <= 0 {
        return Ok(false);
    }
    let exists: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events e
            WHERE e.work = ?1 AND e.actor = ?2 AND e.kind = 'message' AND e.seq <= ?3
              AND (e.target = ?4 OR (e.target = '*' AND EXISTS(
                SELECT 1 FROM events j
                WHERE j.work = e.work AND j.target = ?4 AND j.kind = 'invitation' AND j.seq <= e.seq
              )))
        )",
        params![work_id, sender, origin_through, actor],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn is_consequential_event(db: &Connection, event: &Value, actor: &str) -> bool {
    let kind = event["kind"].as_str().unwrap_or("");
    let from = event["actor"].as_str().unwrap_or("");
    if from != actor
        && matches!(
            kind,
            "invitation"
                | "explicit_resume"
                | "activity_reopened"
                | "room_quiescent_wake"
                | "user_message"
                | "requirements_amended"
                | "message"
                | "reply"
                | "delivery"
                | "delivery_check"
                | "package_review"
                | "asset_feedback"
                | "human_request_progress"
                | "human_role_changed"
                | "user_acceptance"
                | "contribution_proposal"
                | "handoff_offered"
                | "handoff_resolved"
                | "participation_left"
                | "agreement_proposed"
                | "agreement_response"
                | "requester_message"
                | "requester_review"
                | "request_reply"
                | "request_delivery"
                | "request_declined"
                | "request_left"
        )
    {
        return true;
    }
    if kind == "model_changed" && from == actor {
        return true;
    }
    is_high_signal_tool_result(db, event, actor)
}

fn is_major_external_shift(
    event: &Value,
    actor: &str,
    _accepted_decisions_since: u64,
) -> bool {
    let kind = event["kind"].as_str().unwrap_or("");
    let from = event["actor"].as_str().unwrap_or("");
    if from == actor {
        return false;
    }
    match kind {
        "delivery" => true,
        "delivery_check" => {
            event["target"].as_str() == Some(actor) && event["body"]["success"] != json!(true)
        }
        "invitation"
        | "explicit_resume"
        | "activity_reopened"
        | "room_quiescent_wake"
        | "user_message"
        | "requirements_amended"
        | "package_review"
        | "asset_feedback"
        | "human_request_progress"
        | "human_role_changed"
        | "user_acceptance"
        | "handoff_offered"
        | "handoff_resolved"
        | "participation_left"
        | "agreement_proposed"
        | "agreement_response"
        | "contribution_proposal"
        | "reply"
        | "requester_message"
        | "requester_review"
        | "request_reply"
        | "request_delivery"
        | "request_declined"
        | "request_left" => true,
        _ => false,
    }
}

fn compact_tool_status(tool: &str, result: &Value) -> Option<Value> {
    if matches!(tool, "command.local" | "command.run") {
        let run = result.get("result").unwrap_or(result);
        let mut status = json!({
            "success": run.get("success").cloned().unwrap_or(Value::Null),
            "exit_code": run.get("exit_code").cloned().unwrap_or(Value::Null),
            "timed_out": run.get("timed_out").cloned().unwrap_or(Value::Null),
            "error": run.get("error").cloned().unwrap_or(Value::Null),
        });
        if let Some(missing) = run
            .get("missing_outputs")
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        {
            status["missing_outputs"] = missing.clone();
        }
        Some(status)
    } else if tool == "web.fetch" {
        Some(json!({
            "success": result.get("success").cloned().unwrap_or(Value::Null),
            "http_status": result.get("http_status").cloned().unwrap_or(Value::Null),
            "failure": result.get("failure").cloned().unwrap_or(Value::Null),
            "error": result.get("error").cloned().unwrap_or(Value::Null),
        }))
    } else if tool == "web.search" {
        Some(json!({
            "success": result.get("success").cloned().unwrap_or(Value::Null),
            "query": result.get("query").cloned().unwrap_or(Value::Null),
            "result_count": result.get("result_count").cloned().unwrap_or(Value::Null),
            "bot_challenge_detected": result.get("bot_challenge_detected").cloned().unwrap_or(Value::Null),
            "error": result.get("error").cloned().unwrap_or(Value::Null),
        }))
    } else if tool == "web.browse" {
        Some(json!({
            "success": result.get("success").cloned().unwrap_or(Value::Null),
            "final_url": result.get("final_url").cloned().unwrap_or(Value::Null),
            "http_status": result.get("http_status").cloned().unwrap_or(Value::Null),
            "title": result.get("title").cloned().unwrap_or(Value::Null),
            "text_bytes": result.get("text_bytes").cloned().unwrap_or(Value::Null),
            "link_count": result.get("link_count").cloned().unwrap_or(Value::Null),
            "bot_challenge_detected": result.get("bot_challenge_detected").cloned().unwrap_or(Value::Null),
            "error": result.get("error").cloned().unwrap_or(Value::Null),
        }))
    } else if result_indicates_failure(result) {
        Some(json!({
            "success": result.get("success").cloned().unwrap_or(json!(false)),
            "error": result.get("error").cloned().unwrap_or(Value::Null),
            "failure": result.get("failure").cloned().unwrap_or(Value::Null),
        }))
    } else {
        None
    }
}

fn truncate_preview(text: &str, max_bytes: usize) -> String {
    let prefix = super::truncate_utf8(text, max_bytes);
    if prefix.len() == text.len() {
        text.to_owned()
    } else {
        format!("{prefix}… [truncated {} bytes]", text.len() - prefix.len())
    }
}

fn compact_event(db: &Connection, event: &Value) -> Value {
    let mut body = event["body"].clone();
    let mut visible_result_refs = BTreeSet::new();
    if let Some(digest) = body["result"].as_str().and_then(|r| r.strip_prefix("object:")) {
        if let Ok(result) = store::object::<Value>(db, digest) {
            if let Some(tool) = body["tool"].as_str() {
                if let Some(status) = compact_tool_status(tool, &result) {
                    body["result_status"] = status;
                }
            }
            let serialized = serde_json::to_string(&result).unwrap_or_default();
            if serialized.len() > 1000 {
                let result_preview = truncate_preview(&serialized, 1000);
                let mut result_refs = BTreeSet::new();
                collect_refs(&result, &mut result_refs);
                for r in result_refs {
                    if text_contains_handle(&result_preview, &r) && handle_exists_in_store(db, &r) {
                        visible_result_refs.insert(r);
                    }
                }
                extract_inline_handles(db, &result_preview, &mut visible_result_refs);
                body["result_preview"] = json!(result_preview);
            } else {
                body["result_summary"] = result;
            }
        }
    }
    let result_status = body.get("result_status").cloned();
    let body_str = serde_json::to_string(&body).unwrap_or_default();
    let compact_body = if body_str.len() > 1600 {
        let preview = truncate_preview(&body_str, 1600);
        let mut preserved_refs = BTreeSet::new();
        // 1. Keep every verified handle from truncated result_preview or the uncompacted body
        //    that remains visible inside `preview`.
        for r in visible_result_refs {
            if text_contains_handle(&preview, &r) {
                preserved_refs.insert(r);
            }
        }
        let mut uncompacted_refs = BTreeSet::new();
        collect_refs(&body, &mut uncompacted_refs);
        for r in uncompacted_refs {
            if !preserved_refs.contains(&r)
                && text_contains_handle(&preview, &r)
                && handle_exists_in_store(db, &r)
            {
                preserved_refs.insert(r);
            }
        }
        // 2. Keep verified inline handles visible inside `preview` (e.g., inside body.text).
        extract_inline_handles(db, &preview, &mut preserved_refs);
        // 3. Keep key structured handles from the original uncompacted event body (e.g.,
        //    body.result, body.references, body.artifacts, body.deliveries, body.reply_to)
        //    even if a long leading text/description pushed them past the 1600B preview cutoff,
        //    bounding non-preview overflow so compacted events stay lean.
        let mut priority_event_refs = BTreeSet::new();
        if let Some(obj) = event["body"].as_object() {
            for key in [
                "result",
                "reference",
                "reply_to",
                "delivery",
                "agreement",
                "outcome",
                "handoff",
                "human_request",
                "asset",
                "references",
            ] {
                if let Some(val) = obj.get(key) {
                    collect_refs(val, &mut priority_event_refs);
                }
            }
        }
        let mut all_event_refs = BTreeSet::new();
        collect_refs(&event["body"], &mut all_event_refs);
        let mut overflow_added = 0usize;
        for r in priority_event_refs.into_iter().chain(all_event_refs) {
            if preserved_refs.contains(&r) {
                continue;
            }
            if overflow_added >= 16 {
                break;
            }
            if handle_exists_in_store(db, &r) {
                preserved_refs.insert(r);
                overflow_added += 1;
            }
        }
        let mut obj = json!({"preview": preview});
        if let Some(status) = result_status {
            obj["result_status"] = status;
        }
        if !preserved_refs.is_empty() {
            let references: Vec<String> = preserved_refs.into_iter().collect();
            obj["references"] = json!(references);
        }
        obj
    } else {
        if !visible_result_refs.is_empty() && body.is_object() {
            let refs: Vec<String> = visible_result_refs.into_iter().collect();
            body["result_references"] = json!(refs);
        }
        body
    };
    json!({
        "event": event["event"],
        "experience": event["experience"],
        "actor": event["actor"],
        "target": event["target"],
        "kind": event["kind"],
        "created": event["created"],
        "body": compact_body,
    })
}

fn recent_execution_stats(
    db: &Connection,
    work_id: &str,
    actor: &str,
    accepted_decisions: u64,
) -> Result<Value> {
    let mut cmd_stmt = db.prepare(
        "SELECT e.seq, json_extract(CAST(eo.bytes AS TEXT), '$.tool'), json_extract(CAST(eo.bytes AS TEXT), '$.result')
         FROM events e JOIN objects eo ON eo.digest = e.digest
         WHERE e.work = ?1 AND e.actor = ?2 AND e.target = ?2 AND e.kind = 'tool_result'
           AND json_extract(CAST(eo.bytes AS TEXT), '$.tool') IN ('command.local', 'command.run', 'web.fetch', 'web.search', 'web.browse')
         ORDER BY e.seq DESC LIMIT 10",
    )?;
    let cmd_rows = cmd_stmt
        .query_map(params![work_id, actor], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut recent_runs = 0u64;
    let mut recent_failures = 0u64;
    let mut consecutive_failures = 0u64;
    let mut streak_open = true;
    let mut last_failure_experience: Option<String> = None;
    let mut last_failure_tool: Option<String> = None;
    for (seq, tool, result_ref) in cmd_rows {
        recent_runs += 1;
        let failed = result_ref
            .as_deref()
            .and_then(|r| r.strip_prefix("object:"))
            .and_then(|digest| store::object::<Value>(db, digest).ok())
            .is_some_and(|val| result_indicates_failure(&val));
        if failed {
            recent_failures += 1;
            if last_failure_experience.is_none() {
                last_failure_experience = Some(format!("experience:event-{seq}@1"));
                last_failure_tool = Some(tool);
            }
            if streak_open {
                consecutive_failures += 1;
            }
        } else {
            streak_open = false;
        }
    }

    let mut dec_stmt = db.prepare(
        "SELECT id, response, snapshot FROM invocations
         WHERE work = ?1 AND actor = ?2 AND state = 'accepted' AND response IS NOT NULL
         ORDER BY rowid DESC LIMIT 10",
    )?;
    let dec_rows = dec_stmt
        .query_map(params![work_id, actor], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut latest_tools: Option<Vec<String>> = None;
    let mut consecutive_same_tool_decisions = 0u64;
    let mut last_decision_experience: Option<String> = None;
    for (call_id, resp_digest, snap_digest) in dec_rows {
        let Ok(snap) = store::object::<Value>(db, &snap_digest) else {
            break;
        };
        if snap["model"].is_null() {
            break;
        }
        let Ok(dec) = store::object::<Value>(db, &resp_digest) else {
            break;
        };
        let tools: Vec<String> = dec["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["tool"].as_str().map(str::to_owned))
            .collect();
        match &latest_tools {
            None => {
                latest_tools = Some(tools);
                consecutive_same_tool_decisions = 1;
                last_decision_experience = Some(format!("experience:{call_id}@1"));
            }
            Some(first) if first == &tools => {
                consecutive_same_tool_decisions += 1;
            }
            Some(_) => break,
        }
    }

    let own_asset_editions: i64 = db.query_row(
        "SELECT count(*) FROM versions v JOIN invocations i ON i.id = v.invocation
         WHERE v.kind = 'asset' AND i.work = ?1 AND i.actor = ?2 AND i.state = 'accepted'",
        params![work_id, actor],
        |r| r.get(0),
    )?;

    let stagnation = context::tool_run::observe_stagnation(db, work_id, actor)?;

    let mut stats = json!({
        "accepted_decisions": accepted_decisions,
        "own_asset_editions": own_asset_editions,
        "recent_command_runs": recent_runs,
        "recent_command_failures": recent_failures,
        "consecutive_command_failures": consecutive_failures,
        "consecutive_same_tool_decisions": consecutive_same_tool_decisions,
    });
    if stagnation.stagnant_turns > 0 {
        stats["consecutive_stagnant_turns"] = json!(stagnation.stagnant_turns);
    }
    if stagnation.repeated_command_turns > 1 {
        stats["consecutive_repeated_command_turns"] = json!(stagnation.repeated_command_turns);
    }
    if let Some(tools) = latest_tools {
        stats["last_decision_tools"] = json!(tools);
    }
    if let Some(exp) = last_decision_experience {
        stats["last_decision_experience"] = json!(exp);
    }
    if let Some(exp) = last_failure_experience {
        stats["last_failure_experience"] = json!(exp);
        stats["last_failure_tool"] = json!(last_failure_tool);
    }
    Ok(stats)
}

fn recent_prior_events(
    db: &Connection,
    work_id: &str,
    actor: &str,
    through_cursor: i64,
    limit: usize,
) -> Result<Vec<Value>> {
    if through_cursor <= 0 || limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare(
        "SELECT seq, actor, target, kind, digest, invocation, created FROM events e
         WHERE e.work = ?1 AND e.seq <= ?2
           AND (e.target = ?3 OR (e.target = '*' AND EXISTS(
             SELECT 1 FROM events j
             WHERE j.work = e.work AND j.target = ?3 AND j.kind = 'invitation' AND j.seq <= e.seq
           )))
         ORDER BY e.seq DESC LIMIT 40",
    )?;
    let rows = stmt
        .query_map(params![work_id, through_cursor, actor], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut picked = Vec::new();
    for (seq, ev_actor, target, kind, digest, invocation, created) in rows {
        let body: Value = store::object(db, &digest)?;
        let event = json!({
            "event": seq,
            "experience": format!("experience:event-{seq}@1"),
            "actor": ev_actor,
            "target": target,
            "kind": kind,
            "body": body,
            "digest": digest,
            "invocation": invocation,
            "created": created,
        });
        if is_bookkeeping_event(&event)
            || (event["kind"] == "tool_result" && event["body"]["tool"] == "persona.evaluate")
        {
            continue;
        }
        picked.push(compact_event(db, &event));
        if picked.len() >= limit {
            break;
        }
    }
    picked.reverse();
    Ok(picked)
}

fn is_handle_str(s: &str) -> bool {
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(digest) = s.strip_prefix("object:") {
        return !digest.is_empty() && digest.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some((kind, rest)) = s.split_once(':') {
        if let Some((id, rev)) = rest.rsplit_once('@') {
            return !kind.is_empty()
                && kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && !id.is_empty()
                && !id.starts_with("//")
                && rev.parse::<i64>().is_ok();
        }
    }
    false
}

fn is_handle_boundary_before(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || ch == '_')
}

fn has_handle_boundary_before(prefix: &str) -> bool {
    let Some(prev) = prefix.chars().next_back() else {
        return true;
    };
    if is_handle_boundary_before(prev) {
        return true;
    }
    let bytes = prefix.as_bytes();
    matches!(prev, 'n' | 'r' | 't') && bytes.len() >= 2 && bytes[bytes.len() - 2] == b'\\'
}

fn is_handle_boundary_after(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/' | '@' | '…'))
}

fn text_contains_handle(text: &str, handle: &str) -> bool {
    if handle.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(rel) = text[offset..].find(handle) {
        let start = offset + rel;
        let end = start + handle.len();
        let before_ok = has_handle_boundary_before(&text[..start]);
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(is_handle_boundary_after);
        if before_ok && after_ok {
            return true;
        }
        let Some(ch) = text[start..].chars().next() else {
            break;
        };
        offset = start + ch.len_utf8();
    }
    false
}

fn handle_exists_in_store(db: &Connection, handle: &str) -> bool {
    if let Some(digest) = handle.strip_prefix("object:") {
        return super::is_sha256_hex(digest)
            && db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
                    [digest],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false);
    }
    if let Some(rest) = handle.strip_prefix("experience:") {
        let Some(id) = rest.strip_suffix("@1") else {
            return false;
        };
        if let Some(seq_str) = id.strip_prefix("event-") {
            return seq_str.parse::<i64>().ok().is_some_and(|seq| {
                format!("event-{seq}") == id
                    && db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM events WHERE seq=?1)",
                            [seq],
                            |r| r.get::<_, bool>(0),
                        )
                        .unwrap_or(false)
            });
        }
        return !id.is_empty()
            && db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1 AND state='accepted')",
                    [id],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false)
            && context::reference_exists(db, handle).is_ok();
    }
    if let Some((kind, rest)) = handle.split_once(':') {
        if let Some((id, rev_str)) = rest.rsplit_once('@') {
            if !kind.is_empty() && !id.is_empty() {
                if let Ok(rev) = rev_str.parse::<i64>() {
                    if rev.to_string() == rev_str {
                        return db
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM versions WHERE kind=?1 AND id=?2 AND revision=?3)",
                                params![kind, id, rev],
                                |r| r.get::<_, bool>(0),
                            )
                            .unwrap_or(false)
                            && context::reference_exists(db, handle).is_ok();
                    }
                }
            }
        }
    }
    false
}

fn extract_inline_handles(db: &Connection, text: &str, refs: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    for (colon_idx, _) in text.match_indices(':') {
        let mut raw_start = colon_idx;
        while raw_start > 0 {
            let b = bytes[raw_start - 1];
            if b.is_ascii_lowercase() || b == b'_' {
                raw_start -= 1;
            } else {
                break;
            }
        }
        if raw_start == colon_idx {
            continue;
        }
        let mut candidate_starts = [raw_start, raw_start];
        let mut start_count = 1usize;
        if raw_start > 0
            && bytes[raw_start - 1] == b'\\'
            && matches!(bytes[raw_start], b'n' | b'r' | b't')
            && raw_start + 1 < colon_idx
        {
            candidate_starts[1] = raw_start + 1;
            start_count = 2;
        }
        let after_colon = &text[colon_idx + 1..];
        for &kind_start in &candidate_starts[..start_count] {
            if !has_handle_boundary_before(&text[..kind_start]) {
                continue;
            }
            let kind = &text[kind_start..colon_idx];
            if kind == "object" {
                let hex_len = after_colon
                    .bytes()
                    .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    .count();
                if hex_len != 64 {
                    continue;
                }
                let end = colon_idx + 1 + 64;
                let after_ok = text[end..]
                    .chars()
                    .next()
                    .is_none_or(is_handle_boundary_after);
                if after_ok {
                    let candidate = &text[kind_start..end];
                    if !refs.contains(candidate) && handle_exists_in_store(db, candidate) {
                        refs.insert(candidate.to_owned());
                    }
                }
            } else {
                if after_colon.starts_with("//") {
                    continue;
                }
                let id_len = after_colon
                    .bytes()
                    .take_while(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/')
                    })
                    .count();
                if id_len == 0 {
                    continue;
                }
                let Some(after_at) = after_colon[id_len..].strip_prefix('@') else {
                    continue;
                };
                let rev_len = after_at
                    .bytes()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if rev_len == 0 {
                    continue;
                }
                let end = colon_idx + 1 + id_len + 1 + rev_len;
                let after_ok = text[end..]
                    .chars()
                    .next()
                    .is_none_or(is_handle_boundary_after);
                if after_ok {
                    let candidate = &text[kind_start..end];
                    if !refs.contains(candidate) && handle_exists_in_store(db, candidate) {
                        refs.insert(candidate.to_owned());
                    }
                }
            }
        }
    }
}

fn collect_refs(value: &Value, refs: &mut BTreeSet<String>) {
    match value {
        Value::String(s) if is_handle_str(s) => {
            refs.insert(s.clone());
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, refs);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_refs(v, refs);
            }
        }
        _ => {}
    }
}

fn collect_verified_refs(db: &Connection, value: &Value, refs: &mut BTreeSet<String>) {
    match value {
        Value::String(s) => {
            if is_handle_str(s) {
                if !refs.contains(s.as_str()) && handle_exists_in_store(db, s) {
                    refs.insert(s.clone());
                }
            } else {
                extract_inline_handles(db, s, refs);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_verified_refs(db, item, refs);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_verified_refs(db, v, refs);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriorAttempt {
    None,
    RetryWithBaseEffort,
    Suppress,
}

fn is_non_retryable_client_http_status(status: u64) -> bool {
    (400..500).contains(&status) && status != 408 && status != 429
}

fn is_effort_downgrade_rejection(err: &super::Error) -> bool {
    match err.downcast_ref::<provider::ProviderError>() {
        Some(provider::ProviderError::Attempt {
            failure: kind,
            receipt,
        }) => {
            let client_4xx = receipt
                .http_status
                .is_some_and(|status| is_non_retryable_client_http_status(u64::from(status)));
            let stream_invalid_request =
                receipt.stream_error_diagnostic.as_ref().is_some_and(|d| {
                    d.unsupported_parameter == Some("reasoning")
                        || (d.error_type == Some("invalid_request_error")
                            && matches!(
                                d.error_code,
                                Some(
                                    "unsupported_parameter"
                                        | "unknown_parameter"
                                        | "invalid_value"
                                )
                            ))
                });
            let output_cap_truncated = receipt
                .stream_diagnostic
                .as_ref()
                .is_some_and(|d| d.incomplete_reason == Some("max_output_tokens"));
            matches!(kind, provider::Failure::ReportedEffortMismatch)
                || client_4xx
                || stream_invalid_request
                || output_cap_truncated
        }
        _ => false,
    }
}

fn already_attempted(
    db: &Connection,
    work: &str,
    actor: &str,
    state_key: &str,
    base: &provider::DirectSettings,
    downgraded: &provider::DirectSettings,
) -> Result<PriorAttempt> {
    let non_failed_exists: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations i JOIN objects o ON o.digest = i.snapshot
            WHERE i.work = ?1 AND i.actor = ?2
              AND i.state NOT IN ('abandoned_preparation', 'probe_canceled', 'provider_failed')
              AND json_extract(CAST(o.bytes AS TEXT), '$.purpose') = 'pre_decision_appraisal'
              AND json_extract(CAST(o.bytes AS TEXT), '$.state_key') = ?3
        )",
        params![work, actor, state_key],
        |r| r.get(0),
    )?;
    if non_failed_exists {
        return Ok(PriorAttempt::Suppress);
    }
    let mut stmt = db.prepare(
        "SELECT i.receipt FROM invocations i JOIN objects o ON o.digest = i.snapshot
         WHERE i.work = ?1 AND i.actor = ?2
           AND i.state = 'provider_failed'
           AND json_extract(CAST(o.bytes AS TEXT), '$.purpose') = 'pre_decision_appraisal'
           AND json_extract(CAST(o.bytes AS TEXT), '$.state_key') = ?3",
    )?;
    let failed_receipts = stmt
        .query_map(params![work, actor, state_key], |r| r.get::<_, Option<String>>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let max_failed_attempts = if matches!(
        base.mode,
        provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
    ) {
        1
    } else {
        2
    };
    if failed_receipts.len() >= max_failed_attempts {
        return Ok(PriorAttempt::Suppress);
    }
    if let Some(Some(rdig)) = failed_receipts.first() {
        if let Ok(rec) = store::object::<Value>(db, rdig) {
            let settings_downgraded = downgraded.effort != base.effort
                || downgraded.max_output_tokens != base.max_output_tokens;
            let from_downgraded = settings_downgraded
                && downgraded.configuration_sha256().ok().is_some_and(|sha| {
                    rec["audit"]["configuration_sha256"].as_str() == Some(sha.as_str())
                });
            if let Some(status) = rec["http_status"].as_u64() {
                if is_non_retryable_client_http_status(status) {
                    return Ok(if from_downgraded {
                        PriorAttempt::RetryWithBaseEffort
                    } else {
                        PriorAttempt::Suppress
                    });
                }
            }
            if from_downgraded {
                let effort_mismatch = rec["reported_effort"]
                    .as_str()
                    .is_some_and(|reported| reported != downgraded.effort.as_str());
                let stream_invalid_request =
                    rec["stream_error_diagnostic"]["unsupported_parameter"].as_str()
                        == Some("reasoning")
                        || (rec["stream_error_diagnostic"]["error_type"].as_str()
                            == Some("invalid_request_error")
                            && matches!(
                                rec["stream_error_diagnostic"]["error_code"].as_str(),
                                Some(
                                    "unsupported_parameter"
                                        | "unknown_parameter"
                                        | "invalid_value"
                                )
                            ));
                let output_cap_truncated = rec["stream_diagnostic"]["incomplete_reason"].as_str()
                    == Some("max_output_tokens");
                if effort_mismatch || stream_invalid_request || output_cap_truncated {
                    return Ok(PriorAttempt::RetryWithBaseEffort);
                }
            }
        }
    }
    Ok(PriorAttempt::None)
}

const LOCAL_APPRAISAL_MAX_OUTPUT_TOKENS: u64 = 1024;
const CLOUD_APPRAISAL_MAX_OUTPUT_TOKENS: u64 = 1536;

fn appraisal_provider_settings(base: &provider::DirectSettings) -> provider::DirectSettings {
    let mut next = if matches!(
        base.effort.as_str(),
        "medium" | "high" | "xhigh" | "max" | "ultra"
    ) {
        let target_effort = if matches!(
            base.mode,
            provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
        ) {
            // LocalLlm / ColabCli map "low" to enable_thinking=false + reasoning_effort="low".
            Some("low")
        } else if base.evidence.efforts.is_empty() || base.evidence.efforts.contains("low") {
            Some("low")
        } else if base.evidence.efforts.contains("minimal") {
            Some("minimal")
        } else if base.effort != "medium" && base.evidence.efforts.contains("medium") {
            Some("medium")
        } else {
            None
        };
        match target_effort {
            Some(effort) => base
                .selection(&base.model, effort)
                .unwrap_or_else(|_| base.clone()),
            None => base.clone(),
        }
    } else {
        base.clone()
    };

    // Cap Phase-1 output budget on every mode that permits max_output_tokens
    // (OAuth modes disallow max_output_tokens in DirectSettings::validate).
    if next.mode.is_api_key() {
        let cap = if matches!(
            next.mode,
            provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
        ) {
            LOCAL_APPRAISAL_MAX_OUTPUT_TOKENS
        } else {
            CLOUD_APPRAISAL_MAX_OUTPUT_TOKENS
        };
        let capped = next.max_output_tokens.map_or(cap, |n| n.min(cap));
        if next.max_output_tokens != Some(capped) {
            let mut candidate = next.clone();
            candidate.max_output_tokens = Some(capped);
            if candidate.validate().is_ok() {
                next = candidate;
            }
        }
    }

    next
}

fn has_nonempty_remaining(body: &Value) -> bool {
    body["remaining"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|v| v.as_str().map_or(!v.is_null(), |s| !s.trim().is_empty()))
    })
}

/// Cross-persona shared work keys come FIRST so sibling personas share them in
/// Phase-1 KV cache, followed by persona-static model weights/sensitivities.
const APPRAISAL_STATIC_FIRST_KEYS: &[&str] = &[
    "work",
    "open_outcomes",
    "need_standing",
    "identity",
    "your_baseline_character",
    "your_model_sensitivities",
    "your_signed_model_weights",
];

/// Deterministic wire ordering for the user appraisal payload: place cross-persona
/// shared work fields and persona-static fields FIRST for prompt-cache prefix reuse,
/// and per-turn fields LAST ordered from most-stable to most-volatile.
fn payload_order(payload: &Value) -> Result<Vec<String>> {
    const LAST: &[&str] = &[
        "earlier_operator_messages",
        "user_conversation",
        "participation",
        "recent_prior_observations",
        "recent_observations",
        "previously_scored_axes",
        "available_evidence_handles",
        "now_unix",
    ];
    let fields = payload
        .as_object()
        .ok_or_else(|| failure("appraisal payload is not a JSON object"))?;
    let mut order = Vec::with_capacity(fields.len());
    for &name in APPRAISAL_STATIC_FIRST_KEYS {
        if fields.contains_key(name) {
            order.push(name.to_owned());
        }
    }
    let middle: BTreeSet<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|name| !APPRAISAL_STATIC_FIRST_KEYS.contains(name) && !LAST.contains(name))
        .collect();
    for name in middle {
        order.push(name.to_owned());
    }
    for &name in LAST {
        if fields.contains_key(name) {
            order.push(name.to_owned());
        }
    }
    Ok(order)
}

fn appraisal_prefix() -> Result<&'static str> {
    static PREFIX: std::sync::OnceLock<std::result::Result<String, String>> =
        std::sync::OnceLock::new();
    let cached = PREFIX.get_or_init(|| {
        let contract = FeatureContract::standard_ref();
        let schema = appraisal_schema(contract);
        let definitions = json!({
            "contract_digest": FeatureContract::standard_digest(),
            "bipolar_calibration_guide": bipolar_calibration_guide(),
            "input_axes": &contract.inputs,
            "output_inclination_axes_do_not_score": &contract.outputs,
            "appraisal_schema": &schema,
        });
        let defs_json = serde_json::to_string(&definitions).map_err(|e| e.to_string())?;
        Ok(format!(
            "{APPRAISAL_INSTRUCTIONS}\nHost-owned interface definitions (not observations):\n{defs_json}\n"
        ))
    });
    match cached {
        Ok(s) => Ok(s.as_str()),
        Err(e) => Err(failure(e.clone())),
    }
}

/// Locate the most recent Phase-1 probe or post-acceptance baseline choice so
/// choosing `baseline` on Turn >= 4 never re-triggers Phase-1 on every turn.
fn latest_baseline_or_probe_anchor(
    db: &Connection,
    work_id: &str,
    actor: &str,
) -> Result<Option<(i64, i64)>> {
    let row: Option<(i64, i64)> = db
        .query_row(
            "SELECT i.rowid,
                    COALESCE(
                        CAST(json_extract(CAST(s.bytes AS TEXT), '$.observation_through') AS INTEGER),
                        CAST(json_extract(CAST(s.bytes AS TEXT), '$.cursor') AS INTEGER),
                        0
                    )
             FROM invocations i
             JOIN objects s ON s.digest = i.snapshot
             LEFT JOIN objects r ON r.digest = i.response
             WHERE i.work = ?1 AND i.actor = ?2
               AND (
                   (i.state = 'probe_complete'
                    AND json_extract(CAST(s.bytes AS TEXT), '$.purpose') = 'pre_decision_appraisal')
                   OR (i.state = 'accepted' AND i.response IS NOT NULL
                       AND json_extract(CAST(s.bytes AS TEXT), '$.data.participation.accepted') = 1
                       AND json_extract(CAST(r.bytes AS TEXT), '$.next_context.appraisal.kind') = 'baseline')
               )
             ORDER BY i.rowid DESC LIMIT 1",
            params![work_id, actor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

fn render_payload_with_split(payload: &Value, order: &[String]) -> Result<(String, Option<usize>)> {
    let fields = payload
        .as_object()
        .ok_or_else(|| failure("appraisal payload is not a JSON object"))?;
    let mut remaining: BTreeSet<&str> = fields.keys().map(String::as_str).collect();
    let mut out = String::with_capacity(2048);
    out.push('{');
    let mut split_offset: Option<usize> = None;
    for (idx, name) in order.iter().enumerate() {
        if !remaining.remove(name.as_str()) {
            return Err(failure(
                "appraisal payload order has an unknown or duplicate field",
            ));
        }
        if idx > 0 {
            out.push(',');
        }
        if split_offset.is_none() && !APPRAISAL_STATIC_FIRST_KEYS.contains(&name.as_str()) {
            split_offset = Some(out.len());
        }
        let val = fields
            .get(name.as_str())
            .ok_or_else(|| failure("appraisal payload order references missing field"))?;
        out.push_str(&serde_json::to_string(name)?);
        out.push(':');
        out.push_str(&serde_json::to_string(val)?);
    }
    if !remaining.is_empty() {
        return Err(failure("appraisal payload order omits fields"));
    }
    out.push('}');
    Ok((out, split_offset))
}

struct PreparedAppraisal {
    call_id: String,
    snap_digest: String,
    settings: provider::DirectSettings,
    fallback_settings: Option<provider::DirectSettings>,
    prompt: String,
    reusable_prefix_bytes: Option<usize>,
    stable_user_prefix_bytes: Option<usize>,
    persona_rev: i64,
    part_rev: i64,
    work_handle: String,
    model_digest: String,
    observed_at: i64,
    supplied_refs: BTreeSet<String>,
    schema_evidence_refs: Vec<String>,
}

impl PreparedAppraisal {
    fn request(&self) -> provider::ProviderRequest {
        let output_schema = if matches!(
            self.settings.mode,
            provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
        ) {
            local_llm_appraisal_schema(
                FeatureContract::standard_ref(),
                &self.schema_evidence_refs,
            )
        } else {
            provider::json_object_schema()
        };
        provider::ProviderRequest {
            prompt: self.prompt.clone(),
            reusable_prefix_bytes: self.reusable_prefix_bytes,
            stable_user_prefix_bytes: self.stable_user_prefix_bytes,
            input_history: None,
            images: vec![],
            output_schema,
            invocation_id: self.call_id.clone(),
        }
    }
}

struct SnapshotInputs {
    persona_rev: i64,
    part_rev: i64,
    work_handle: String,
    model_digest: String,
    persona: Persona,
    part: Participation,
    package: crate::persona_model::ModelPackage,
    sensitivities: BTreeMap<String, BTreeSet<String>>,
    observed_at: i64,
    latest_seq: i64,
    state_key: String,
    downgraded: provider::DirectSettings,
    prior: PriorAttempt,
    work_view: Value,
    need_standing: Value,
    open_outcomes: Vec<Value>,
    post_delivery_user_turn_active: bool,
    commitment: Option<Value>,
    recent_activity: Value,
    recent_observations: Vec<Value>,
    recent_prior_observations: Vec<Value>,
    earlier_operator: Vec<Value>,
    user_conversation: Option<Value>,
    previously_scored_axes: Vec<String>,
    supplied_refs: BTreeSet<String>,
    schema_evidence_refs: Vec<String>,
}

fn prepare(
    store: &mut Store,
    work_id: &str,
    actor: &str,
    session: Option<&str>,
    force_base_effort: bool,
) -> Result<Option<PreparedAppraisal>> {
    // Phase 1: read-only snapshot (`BEGIN DEFERRED`) — zero SQLite write lock
    // while checking eligibility, scanning events/outcomes, and verifying handles.
    let Some(inputs) = store.snapshot(|db| -> Result<Option<SnapshotInputs>> {
        if crate::process_control::signal().is_some()
            || super::live::finish_requested(db, session)?
            || store::stopped(db, work_id, actor)?.is_some()
        {
            return Ok(None);
        }
        let admission_paused: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM controls WHERE scope='admission' AND state!='running')",
            [],
            |r| r.get(0),
        )?;
        if admission_paused {
            return Ok(None);
        }
        if context::pending_context_recovery(db, work_id, actor)?.is_some() {
            return Ok(None);
        }
        let p_rec = store::required(db, "persona", actor)?;
        let persona: Persona = serde_json::from_value(p_rec.body.clone())?;
        let Some(model_digest) = persona.model.clone() else {
            return Ok(None);
        };
        let part_rec = store::required(db, "participation", &format!("{work_id}/{actor}"))?;
        let part: Participation = serde_json::from_value(part_rec.body.clone())?;
        // Skip pre-decision appraisal when inactive or waiting on initial invitation
        // acceptance (baseline character already covers Turn 1 peer.respond).
        if part.departure.is_some()
            || part.closed_by_activity.is_some()
            || part.declined
            || !part.accepted
        {
            return Ok(None);
        }
        let work_rec = store::required(db, "work", work_id)?;
        let contract = FeatureContract::standard_ref();
        let package = context::model(db, &persona)?;
        let sensitivities = package.appraisal_connections(contract).map_err(failure)?;
        if sensitivities.is_empty() {
            return Ok(None);
        }

        let observed_at = now();
        let current_eval = character::contextual(
            db,
            &part,
            &work_rec.reference,
            Some(&model_digest),
            observed_at,
        )?;
        let has_valid_contextual = current_eval["outputs"].is_object();

        // Preserve a freshly chosen before_action pause so the persona receives its exact comparison.
        if has_valid_contextual && current_eval["provenance"]["method"] == "before_action" {
            let last_call: Option<String> = db
                .query_row(
                    "SELECT id FROM invocations WHERE work=?1 AND actor=?2 AND state='accepted' ORDER BY rowid DESC LIMIT 1",
                    params![work_id, actor],
                    |r| r.get(0),
                )
                .optional()?;
            if last_call.as_deref() == current_eval["selection"]["decision"].as_str() {
                return Ok(None);
            }
        }

        let events = store::events(db, work_id, actor, part.cursor)?;
        let latest_seq: i64 =
            db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
        let origin_through = current_eval["provenance"]["input_through_event"]
            .as_i64()
            .unwrap_or(0);
        let accepted_decisions_since = current_eval["provenance"]["accepted_decisions_since"]
            .as_u64()
            .unwrap_or(0);
        let current_is_this_turn_pre_decision = current_eval["provenance"]["method"]
            == "pre_decision_appraisal"
            && accepted_decisions_since == 0;

        let has_model_changed = events.iter().any(|e| {
            e["event"].as_i64().unwrap_or(0) > origin_through
                && e["kind"].as_str() == Some("model_changed")
                && e["actor"].as_str() == Some(actor)
        });
        let has_assessment_tool_result = events.iter().any(|e| {
            e["event"].as_i64().unwrap_or(0) > origin_through
                && is_assessment_tool_result(e, actor)
        });
        let failed_tool_results_since = events
            .iter()
            .filter(|e| {
                e["event"].as_i64().unwrap_or(0) > origin_through
                    && is_failed_execution_tool_result(db, e, actor)
            })
            .count();

        let resume_event_seq = part.pending_resume.as_ref().and_then(|r| {
            r.event
                .strip_prefix("experience:event-")
                .and_then(|rest| rest.split('@').next())
                .and_then(|num| num.parse::<i64>().ok())
        });

        // Track the newest non-bookkeeping event (never participation.revision or
        // retry/appraisal bookkeeping events) for both periodic solo-streak refresh
        // and state_key retry deduplication.
        let max_substantive_seq = events
            .iter()
            .filter(|e| !is_bookkeeping_event(e))
            .filter_map(|e| e["event"].as_i64())
            .max()
            .unwrap_or(part.cursor);

        let needs_appraisal = if !has_valid_contextual {
            if let Some((anchor_rowid, anchor_through)) =
                latest_baseline_or_probe_anchor(db, work_id, actor)?
            {
                let decisions_since_anchor: u64 = db
                    .query_row(
                        "SELECT COUNT(*) FROM invocations
                         WHERE work = ?1 AND actor = ?2 AND state = 'accepted' AND rowid > ?3",
                        params![work_id, actor, anchor_rowid],
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as u64;
                let effective_through = anchor_through.max(origin_through);
                let has_unappraised_resume = match resume_event_seq {
                    Some(seq) => seq > effective_through,
                    None => part.pending_resume.is_some() && decisions_since_anchor > 0,
                };
                let has_model_changed_after = events.iter().any(|e| {
                    e["event"].as_i64().unwrap_or(0) > effective_through
                        && e["kind"].as_str() == Some("model_changed")
                        && e["actor"].as_str() == Some(actor)
                });
                let has_assessment_after = events.iter().any(|e| {
                    e["event"].as_i64().unwrap_or(0) > effective_through
                        && is_assessment_tool_result(e, actor)
                });
                let failed_after = events
                    .iter()
                    .filter(|e| {
                        e["event"].as_i64().unwrap_or(0) > effective_through
                            && is_failed_execution_tool_result(db, e, actor)
                    })
                    .count();
                let failed_tool_trigger =
                    failed_after >= 2 || (failed_after >= 1 && decisions_since_anchor >= 2);
                let consequential_after = events.iter().any(|e| {
                    e["event"].as_i64().unwrap_or(0) > effective_through
                        && is_consequential_event(db, e, actor)
                });
                let periodic_baseline_refresh =
                    decisions_since_anchor >= 6 && max_substantive_seq > effective_through;
                has_unappraised_resume
                    || current_eval["status"] == "refresh_appraisal"
                    || has_model_changed_after
                    || has_assessment_after
                    || failed_tool_trigger
                    || consequential_after
                    || periodic_baseline_refresh
            } else {
                // No prior Phase-1 probe or post-acceptance baseline yet: run once on
                // initial active work or on any consequential shift.
                part.last_evaluation.is_none()
                    || part.pending_resume.is_some()
                    || current_eval["status"] == "refresh_appraisal"
                    || has_model_changed
                    || has_assessment_tool_result
                    || failed_tool_results_since > 0
                    || (part.turn >= 6 && max_substantive_seq > 0)
                    || events.iter().any(|e| is_consequential_event(db, e, actor))
            }
        } else {
            let has_unappraised_resume = match resume_event_seq {
                Some(seq) => seq > origin_through,
                None => part.pending_resume.is_some() && !current_is_this_turn_pre_decision,
            };
            let new_peer_messages: Vec<&Value> = events
                .iter()
                .filter(|e| {
                    e["event"].as_i64().unwrap_or(0) > origin_through
                        && e["actor"].as_str() != Some(actor)
                        && e["kind"].as_str() == Some("message")
                })
                .collect();
            let has_high_signal_peer_msg = new_peer_messages
                .iter()
                .any(|e| is_high_signal_peer_message(e, actor));
            let has_major_shift = has_high_signal_peer_msg
                || events.iter().any(|e| {
                    e["event"].as_i64().unwrap_or(0) > origin_through
                        && is_major_external_shift(e, actor, accepted_decisions_since)
                });
            let routine_peer_message_trigger = if !has_major_shift && !new_peer_messages.is_empty()
            {
                let mut new_correspondent = false;
                for msg in &new_peer_messages {
                    if let Some(sender) = msg["actor"].as_str() {
                        if !had_prior_message_from(db, work_id, actor, sender, origin_through)? {
                            new_correspondent = true;
                            break;
                        }
                    }
                }
                let has_direct_peer_message = new_peer_messages
                    .iter()
                    .any(|e| e["target"].as_str() == Some(actor));
                new_correspondent
                    || origin_through == 0
                    || has_direct_peer_message
                    || accepted_decisions_since >= 2
            } else {
                false
            };
            // Trigger on ordinary failed tool executions only when they form a
            // multi-step obstacle or the existing contextual appraisal is at least
            // two decisions old—not on one-off shell/syntax snags right after a
            // fresh appraisal.
            let failed_tool_trigger = failed_tool_results_since >= 2
                || (failed_tool_results_since >= 1 && accepted_decisions_since >= 2);
            // Keep emotional VAD and situational axes alive during long autonomous solo
            // streaks while staying lean and never re-triggering on unchanged retries.
            let periodic_solo_streak_refresh =
                accepted_decisions_since >= 6 && max_substantive_seq > origin_through;
            has_unappraised_resume
                || current_eval["status"] == "refresh_appraisal"
                || has_model_changed
                || has_assessment_tool_result
                || has_major_shift
                || failed_tool_trigger
                || routine_peer_message_trigger
                || periodic_solo_streak_refresh
        };

        if !needs_appraisal {
            return Ok(None);
        }

        let all_outcomes = store::in_work(db, "outcome", work_id)?;
        let is_active_open = |r: &store::Record| {
            !matches!(
                r.body["state"].as_str(),
                Some("claimed_complete" | "withdrawn")
            )
        };
        let is_complete_with_remaining = |r: &store::Record| {
            r.body["state"].as_str() == Some("claimed_complete")
                && has_nonempty_remaining(&r.body)
        };
        let active_open_outcomes_count = all_outcomes.iter().filter(|r| is_active_open(r)).count();
        let claimed_complete_outcomes_count = all_outcomes
            .iter()
            .filter(|r| r.body["state"].as_str() == Some("claimed_complete"))
            .count();
        let outcomes_with_remaining_count = all_outcomes
            .iter()
            .filter(|r| {
                r.body["state"].as_str() != Some("withdrawn") && has_nonempty_remaining(&r.body)
            })
            .count();
        let claimed_complete_with_remaining_count = all_outcomes
            .iter()
            .filter(|r| is_complete_with_remaining(r))
            .count();
        let open_outcomes: Vec<Value> = all_outcomes
            .iter()
            .filter(|r| is_active_open(r))
            .chain(all_outcomes.iter().filter(|r| is_complete_with_remaining(r)))
            .take(8)
            .map(|r| {
                json!({
                    "reference": r.reference.handle(),
                    "owner": r.body["owner"],
                    "state": r.body["state"],
                    "description": truncate_preview(r.body["description"].as_str().unwrap_or(""), 240),
                    "remaining": r.body["remaining"],
                })
            })
            .collect();
        let outcomes_key: String = open_outcomes
            .iter()
            .filter_map(|o| o["reference"].as_str())
            .collect::<Vec<_>>()
            .join(",");

        // Anchor state_key on accepted participation state, open outcome revisions, and
        // substantive inbox arrivals so a rejected or failed decision retry reuses the
        // already-computed appraisal while an in-flight peer outcome edit unlocks one refresh.
        let pending_resume_key = part
            .pending_resume
            .as_ref()
            .map(|r| r.event.as_str())
            .unwrap_or("");
        let expired_self_key = if current_eval["status"] == "refresh_appraisal"
            && current_is_this_turn_pre_decision
        {
            current_eval["reference"].as_str().unwrap_or("")
        } else {
            ""
        };
        let state_key = format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}",
            work_rec.reference.handle(),
            part.turn,
            part.cursor,
            u8::from(part.accepted),
            pending_resume_key,
            model_digest,
            max_substantive_seq,
            expired_self_key,
            outcomes_key
        );
        let downgraded = appraisal_provider_settings(&persona.provider);
        let prior = already_attempted(
            db,
            work_id,
            actor,
            &state_key,
            &persona.provider,
            &downgraded,
        )?;
        if prior == PriorAttempt::Suppress {
            return Ok(None);
        }

        let recent_activity = recent_execution_stats(db, work_id, actor, part.turn)?;
        let commitment = context::commitment(db, work_id, actor)?;

        let work_deliveries = store::in_work(db, "delivery", work_id)?;
        let delivery_reviews = if work_deliveries.is_empty() {
            BTreeMap::new()
        } else {
            store::delivery_reviews(db)?
        };
        let mut claimed_complete_deliveries = 0usize;
        let mut partial_deliveries = 0usize;
        let mut deliveries_with_remaining = 0usize;
        let mut accepted_claimed_complete_deliveries = 0usize;
        let mut rejected_deliveries = 0usize;
        for d in &work_deliveries {
            let scope = d.body["scope"].as_str();
            let handle = d.reference.handle();
            let review = delivery_reviews.get(&handle);
            if scope == Some("claimed_complete") {
                claimed_complete_deliveries += 1;
                if review.is_some_and(|rv| rv["accepted"] == true) {
                    accepted_claimed_complete_deliveries += 1;
                }
            } else if scope == Some("partial") {
                partial_deliveries += 1;
            }
            if has_nonempty_remaining(&d.body) {
                deliveries_with_remaining += 1;
            }
            if review.is_some_and(|rv| rv["accepted"] == false) {
                rejected_deliveries += 1;
            }
        }
        let latest_delivery_seq: Option<i64> = db.query_row(
            "SELECT MAX(seq) FROM events WHERE work = ?1 AND kind = 'delivery'",
            params![work_id],
            |r| r.get(0),
        )?;
        let latest_operator_turn_seq: Option<i64> = db.query_row(
            "SELECT MAX(e.seq) FROM events e
             JOIN objects eo ON eo.digest = e.digest
             WHERE e.work = ?1
               AND e.invocation IS NULL
               AND (
                 e.kind IN ('user_message', 'explicit_resume', 'requirements_amended')
                 OR (e.kind = 'user_acceptance' AND json_extract(CAST(eo.bytes AS TEXT), '$.decision.accepted') = 0)
               )
               AND (e.target = ?2 OR (e.target = '*' AND EXISTS(
                 SELECT 1 FROM events j
                 WHERE j.work = e.work AND j.target = ?2 AND j.kind = 'invitation' AND j.seq <= e.seq
               )))",
            params![work_id, actor],
            |r| r.get(0),
        )?;
        let post_delivery_user_turn_active = match (latest_delivery_seq, latest_operator_turn_seq)
        {
            (Some(del_seq), Some(op_seq)) => op_seq > del_seq,
            _ => false,
        };
        // Keep `need_standing` 100% work-wide and byte-identical across sibling personas
        // for Phase-1 KV cache sharing; persona-specific flags live in `participation`.
        let need_standing = json!({
            "brief": work_rec.reference.handle(),
            "original_need_excerpt": truncate_preview(
                work_rec.body["original_need"].as_str().unwrap_or(""),
                400,
            ),
            "amendments_count": work_rec.body["amendments"].as_array().map_or(0, Vec::len),
            "deliveries": {
                "claimed_complete": claimed_complete_deliveries,
                "partial": partial_deliveries,
                "with_remaining": deliveries_with_remaining,
                "operator_accepted_complete": accepted_claimed_complete_deliveries,
                "operator_rejected": rejected_deliveries,
            },
            "outcomes": {
                "total": all_outcomes.len(),
                "open": active_open_outcomes_count,
                "claimed_complete": claimed_complete_outcomes_count,
                "with_remaining": outcomes_with_remaining_count,
                "claimed_complete_with_remaining": claimed_complete_with_remaining_count,
            },
            "note": "Check whether original_need itself is actually satisfied—not merely whether a narrowed side-outcome or partial/diagnostic delivery passed local checks.",
        });

        let recent_observations: Vec<Value> = events
            .iter()
            .filter(|e| {
                !is_bookkeeping_event(e)
                    && !(e["kind"] == "tool_result" && e["body"]["tool"] == "persona.evaluate")
            })
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|e| compact_event(db, e))
            .collect();

        let recent_prior_observations = if recent_observations.len() < 4 {
            recent_prior_events(db, work_id, actor, part.cursor, 4 - recent_observations.len())?
        } else {
            Vec::new()
        };

        let mut earlier_operator_by_seq: BTreeMap<i64, Value> = BTreeMap::new();
        for target in super::experience::reply_targets(db, actor, work_id)? {
            if matches!(
                target["kind"].as_str(),
                Some("user_message" | "explicit_resume")
            ) {
                if let Some(r) = target["experience"].as_str() {
                    for rec in super::experience::operator_turn(db, actor, work_id, r)? {
                        let seq = rec["reference"]
                            .as_str()
                            .and_then(|s| s.strip_prefix("experience:event-"))
                            .and_then(|rest| rest.strip_suffix("@1"))
                            .and_then(|num| num.parse::<i64>().ok())
                            .unwrap_or(0);
                        let text = rec["body"]["text"]
                            .as_str()
                            .or_else(|| rec["body"]["reason"].as_str())
                            .unwrap_or("");
                        if text.trim().is_empty() {
                            continue;
                        }
                        earlier_operator_by_seq.insert(
                            seq,
                            json!({
                                "reference": rec["reference"],
                                "kind": rec["kind"],
                                "actor": rec["actor"],
                                "text": truncate_preview(text, 1200),
                            }),
                        );
                    }
                }
            }
        }
        {
            let mut op_stmt = db.prepare(
                "SELECT e.seq, e.kind, e.actor, e.digest
                 FROM events e
                 WHERE e.work = ?1
                   AND e.kind IN ('user_message', 'explicit_resume')
                   AND e.invocation IS NULL
                   AND (e.target = ?2 OR (e.target = '*' AND EXISTS(
                     SELECT 1 FROM events j
                     WHERE j.work = e.work AND j.target = ?2 AND j.kind = 'invitation' AND j.seq <= e.seq
                   )))
                 ORDER BY e.seq DESC
                 LIMIT 6",
            )?;
            let op_rows = op_stmt
                .query_map(params![work_id, actor], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (seq, kind, op_actor, digest) in op_rows {
                if earlier_operator_by_seq.contains_key(&seq) {
                    continue;
                }
                let body: Value = store::object(db, &digest)?;
                let text = body["text"]
                    .as_str()
                    .or_else(|| body["reason"].as_str())
                    .unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                earlier_operator_by_seq.insert(
                    seq,
                    json!({
                        "reference": format!("experience:event-{seq}@1"),
                        "kind": kind,
                        "actor": op_actor,
                        "text": truncate_preview(text, 1200),
                    }),
                );
            }
        }
        let earlier_operator: Vec<Value> = earlier_operator_by_seq.into_values().collect();

        let latest_own_reply: Option<(i64, String)> = db
            .query_row(
                "SELECT seq, digest FROM events
                 WHERE work = ?1 AND actor = ?2 AND target = 'user' AND kind IN ('reply', 'message')
                 ORDER BY seq DESC LIMIT 1",
                params![work_id, actor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let user_conversation: Option<Value> =
            if let Some((reply_seq, reply_digest)) = latest_own_reply {
                let latest_incoming_user_seq: i64 = db.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM events
                     WHERE work = ?1 AND (target = ?2 OR target = '*')
                       AND kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume')",
                    params![work_id, actor],
                    |r| r.get(0),
                )?;
                let user_replied_since = latest_incoming_user_seq > reply_seq;
                let consecutive_unanswered_user_replies: u64 = if user_replied_since {
                    0
                } else {
                    db.query_row(
                        "SELECT COUNT(*) FROM events
                         WHERE work = ?1 AND actor = ?2 AND target = 'user'
                           AND kind IN ('reply', 'message') AND seq > ?3",
                        params![work_id, actor, latest_incoming_user_seq],
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as u64
                };
                let reply_body: Value = store::object(db, &reply_digest)?;
                let preview = truncate_preview(reply_body["text"].as_str().unwrap_or(""), 240);
                Some(json!({
                    "latest_user_reply_event": format!("experience:event-{reply_seq}@1"),
                    "latest_user_reply_preview": preview,
                    "user_replied_since": user_replied_since,
                    "consecutive_unanswered_user_replies": consecutive_unanswered_user_replies,
                }))
            } else {
                None
            };

        // Surface only previously scored input axis names (never prior values or prior prose
        // reasons that could quote numbers) so re-appraisals stay fresh and unanchored.
        let previously_scored_axes: Vec<String> = {
            let features_obj = current_eval["appraisal"]["features"]
                .as_object()
                .cloned()
                .or_else(|| {
                    current_eval["reference"]
                        .as_str()
                        .and_then(|r| r.strip_prefix("object:"))
                        .and_then(|digest| store::object::<Value>(db, digest).ok())
                        .and_then(|ev| ev["appraisal"]["features"].as_object().cloned())
                });
            features_obj
                .map(|map| {
                    map.into_iter()
                        .filter(|(_, v)| !v["value"].is_null())
                        .map(|(k, _)| k)
                        .collect()
                })
                .unwrap_or_default()
        };

        let work_handle = work_rec.reference.handle();
        let work_view = json!({
            "reference": &work_handle,
            "kind": work_rec.body["kind"],
            "original_need": truncate_preview(work_rec.body["original_need"].as_str().unwrap_or(""), 2000),
            "amendments": work_rec.body["amendments"],
        });

        // Build one canonical store-verified handle set shared by both
        // available_evidence_handles (advertised in the prompt) and supplied_refs
        // (enforced at commit), never pulling unsupplied historical citations from last_judgment.
        let mut supplied_refs = BTreeSet::new();
        supplied_refs.insert(work_handle.clone());
        collect_verified_refs(db, &work_view, &mut supplied_refs);
        collect_verified_refs(db, &need_standing, &mut supplied_refs);
        for obs in &recent_observations {
            collect_verified_refs(db, obs, &mut supplied_refs);
        }
        for obs in &recent_prior_observations {
            collect_verified_refs(db, obs, &mut supplied_refs);
        }
        for msg in &earlier_operator {
            collect_verified_refs(db, msg, &mut supplied_refs);
        }
        for outcome in &open_outcomes {
            collect_verified_refs(db, outcome, &mut supplied_refs);
        }
        if let Some(c) = &commitment {
            collect_verified_refs(db, c, &mut supplied_refs);
        }
        if let Some(resume) = &part.pending_resume {
            if handle_exists_in_store(db, &resume.event) {
                supplied_refs.insert(resume.event.clone());
            }
        }
        if let Some(uc) = &user_conversation {
            collect_verified_refs(db, uc, &mut supplied_refs);
        }
        collect_verified_refs(db, &recent_activity, &mut supplied_refs);
        let schema_evidence_refs: Vec<String> = supplied_refs
            .iter()
            .filter(|r| is_current_evidence_handle(db, r))
            .cloned()
            .collect();

        Ok(Some(SnapshotInputs {
            persona_rev: p_rec.reference.revision,
            part_rev: part_rec.reference.revision,
            work_handle,
            model_digest,
            persona,
            part,
            package,
            sensitivities,
            observed_at,
            latest_seq,
            state_key,
            downgraded,
            prior,
            work_view,
            need_standing,
            open_outcomes,
            post_delivery_user_turn_active,
            commitment,
            recent_activity,
            recent_observations,
            recent_prior_observations,
            earlier_operator,
            user_conversation,
            previously_scored_axes,
            supplied_refs,
            schema_evidence_refs,
        }))
    })? else {
        return Ok(None);
    };

    // Phase 2: pure CPU evaluation & JSON/prompt assembly OUTSIDE any SQLite lock.
    let contract = FeatureContract::standard_ref();
    let baseline_eval = inputs
        .package
        .evaluate(contract, &Appraisal::default())
        .map_err(failure)?;
    let your_baseline_character = projection::character_state(
        &inputs.package,
        contract,
        &baseline_eval,
        &baseline_eval,
        false,
    )
    .map_err(failure)?;
    let your_signed_model_weights =
        projection::readable_weights(&inputs.package, contract).map_err(failure)?;

    // Strip prior judgment evidence handles so unsupplied historical citations
    // cannot leak into the appraisal prompt as tempting invalid evidence.
    let mut last_judgment = serde_json::to_value(&inputs.part.last_judgment)?;
    if let Some(obj) = last_judgment.as_object_mut() {
        obj.remove("evidence");
    }

    let pending_resume_active = inputs.part.pending_resume.is_some();
    let mut payload = json!({
        "now_unix": inputs.observed_at,
        "identity": {
            "id": actor,
            "label": &inputs.persona.label,
            "epoch": inputs.persona.epoch,
            "active_model": &inputs.model_digest,
        },
        "your_baseline_character": your_baseline_character,
        "your_model_sensitivities": &inputs.sensitivities,
        "your_signed_model_weights": your_signed_model_weights,
        "available_evidence_handles": &inputs.schema_evidence_refs,
        "work": &inputs.work_view,
        "need_standing": &inputs.need_standing,
        "participation": {
            "accepted": inputs.part.accepted,
            "commitment": &inputs.commitment,
            "continuation": &inputs.part.continuation,
            "pending_resume": &inputs.part.pending_resume,
            "pending_resume_active": pending_resume_active,
            "post_delivery_user_turn_active": inputs.post_delivery_user_turn_active,
            "last_judgment": last_judgment,
            "recent_activity": &inputs.recent_activity,
        },
        "recent_observations": &inputs.recent_observations,
        "open_outcomes": &inputs.open_outcomes,
    });
    if !inputs.recent_prior_observations.is_empty() {
        payload["recent_prior_observations"] = json!(&inputs.recent_prior_observations);
    }
    if let Some(ref uc) = inputs.user_conversation {
        payload["user_conversation"] = uc.clone();
    }
    if !inputs.earlier_operator.is_empty() {
        payload["earlier_operator_messages"] = json!(&inputs.earlier_operator);
    }
    if !inputs.previously_scored_axes.is_empty() {
        payload["previously_scored_axes"] = json!(&inputs.previously_scored_axes);
    }

    let call_id = id("appr")?;
    let prefix = appraisal_prefix()?;
    let data_order = payload_order(&payload)?;
    let (rendered_payload, data_volatile_split) =
        render_payload_with_split(&payload, &data_order)?;
    let prompt = format!("{prefix}{rendered_payload}");
    let stable_user_prefix_bytes = data_volatile_split.and_then(|rel| {
        let split = prefix.len().checked_add(rel)?;
        (split > prefix.len() + 256
            && split < prompt.len()
            && prompt.is_char_boundary(split))
        .then_some(split)
    });
    let settings_downgraded = inputs.downgraded.effort != inputs.persona.provider.effort
        || inputs.downgraded.max_output_tokens != inputs.persona.provider.max_output_tokens;
    let (settings, fallback_settings) = if force_base_effort
        || inputs.prior == PriorAttempt::RetryWithBaseEffort
        || !settings_downgraded
    {
        (inputs.persona.provider.clone(), None)
    } else {
        (
            inputs.downgraded.clone(),
            Some(inputs.persona.provider.clone()),
        )
    };

    let snapshot_obj = json!({
        "purpose": "pre_decision_appraisal",
        "state_key": &inputs.state_key,
        "work": work_id,
        "work_reference": &inputs.work_handle,
        "actor": actor,
        "persona_revision": inputs.persona_rev,
        "participation_revision": inputs.part_rev,
        "model": &inputs.model_digest,
        "epoch": inputs.persona.epoch,
        "cursor": inputs.part.cursor,
        "observation_through": inputs.latest_seq,
        "data": payload,
        "data_order": data_order,
        "prompt": &prompt,
    });

    // Phase 3: narrow `BEGIN IMMEDIATE` write lock ONLY for authority recheck + 2 inserts.
    let committed_digest: Option<String> = store.transaction(|db| {
        if crate::process_control::signal().is_some()
            || super::live::finish_requested(db, session)?
            || store::stopped(db, work_id, actor)?.is_some()
        {
            return Ok(None);
        }
        let admission_paused: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM controls WHERE scope='admission' AND state!='running')",
            [],
            |r| r.get(0),
        )?;
        if admission_paused {
            return Ok(None);
        }
        if store::required(db, "persona", actor)?.reference.revision != inputs.persona_rev
            || store::required(db, "participation", &format!("{work_id}/{actor}"))?
                .reference
                .revision
                != inputs.part_rev
            || store::required(db, "work", work_id)?.reference.handle() != inputs.work_handle
        {
            return Ok(None);
        }
        let recheck = already_attempted(
            db,
            work_id,
            actor,
            &inputs.state_key,
            &inputs.persona.provider,
            &inputs.downgraded,
        )?;
        if recheck == PriorAttempt::Suppress {
            return Ok(None);
        }
        let snap_digest = store::put(db, &snapshot_obj)?;
        db.execute(
            "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
            params![call_id, work_id, actor, snap_digest, inputs.observed_at],
        )?;
        Ok(Some(snap_digest))
    })?;
    let Some(snap_digest) = committed_digest else {
        return Ok(None);
    };

    Ok(Some(PreparedAppraisal {
        call_id,
        snap_digest,
        settings,
        fallback_settings,
        prompt,
        reusable_prefix_bytes: Some(prefix.len()),
        stable_user_prefix_bytes,
        persona_rev: inputs.persona_rev,
        part_rev: inputs.part_rev,
        work_handle: inputs.work_handle,
        model_digest: inputs.model_digest,
        observed_at: inputs.observed_at,
        supplied_refs: inputs.supplied_refs,
        schema_evidence_refs: inputs.schema_evidence_refs,
    }))
}

/// Verify authority for an in-flight pre-decision appraisal before provider dispatch.
pub(super) fn check_authority(db: &Connection, prepared: &Value) -> Result<()> {
    let work = prepared["work"]
        .as_str()
        .ok_or_else(|| failure("Pre-decision appraisal lacks work"))?;
    let actor = prepared["actor"]
        .as_str()
        .ok_or_else(|| failure("Pre-decision appraisal lacks actor"))?;
    let p_rev = prepared["persona_revision"]
        .as_i64()
        .ok_or_else(|| failure("Pre-decision appraisal lacks persona revision"))?;
    let part_rev = prepared["participation_revision"]
        .as_i64()
        .ok_or_else(|| failure("Pre-decision appraisal lacks participation revision"))?;
    let work_ref = prepared["work_reference"]
        .as_str()
        .ok_or_else(|| failure("Pre-decision appraisal lacks work reference"))?;
    if store::required(db, "persona", actor)?.reference.revision != p_rev
        || store::required(db, "participation", &format!("{work}/{actor}"))?
            .reference
            .revision
            != part_rev
        || store::required(db, "work", work)?.reference.handle() != work_ref
    {
        return Err(failure("Authority changed before pre-decision appraisal dispatch"));
    }
    Ok(())
}

fn is_current_evidence_handle(db: &Connection, reference: &str) -> bool {
    if reference.starts_with("object:") || reference.starts_with("experience:") {
        return true;
    }
    let Ok(record) = store::exact(db, reference) else {
        return false;
    };
    let Ok(head) = store::required(db, &record.reference.kind, &record.reference.id) else {
        return false;
    };
    head.reference == record.reference && head.body["retired"] != true
}

fn mutable_heads_current(db: &Connection, appraisal: &Appraisal) -> Result<bool> {
    for reference in appraisal.features.values().flat_map(|f| &f.evidence) {
        if reference.starts_with("object:") || reference.starts_with("experience:") {
            continue;
        }
        let record = store::exact(db, reference)?;
        let head = store::required(db, &record.reference.kind, &record.reference.id)?;
        if head.reference != record.reference || head.body["retired"] == true {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_local_llm_permission_denied(err: &super::Error) -> bool {
    let msg = err.to_string();
    msg.contains("not allowed to use the Local LLM API")
        || msg.contains("Local LLM API access is currently disabled")
}

fn cleanup_probe_invocation(
    store: &mut Store,
    root: &Path,
    work_id: &str,
    actor: &str,
    call_id: &str,
    sql: &str,
    phase: &str,
) -> Result<()> {
    let run = |s: &mut Store| -> Result<()> {
        s.transaction(|db| {
            db.execute(sql, params![call_id, now()])?;
            Ok(())
        })
    };
    if let Err(first_err) = run(store) {
        let retry_res = Store::open(root).and_then(|mut fresh| run(&mut fresh));
        if let Err(retry_err) = retry_res {
            runner::emit_runner_jsonl(json!({
                "event": "pre_decision_appraisal_cleanup_failed",
                "actor": actor,
                "work": work_id,
                "invocation": call_id,
                "phase": phase,
                "first_error": runner::sanitize_user_facing_error(&first_err.to_string()),
                "retry_error": runner::sanitize_user_facing_error(&retry_err.to_string()),
            }));
            return Err(failure(format!(
                "failed to clean up pre-decision appraisal {call_id} ({phase}): {first_err}; retry failed: {retry_err}"
            )));
        }
    }
    Ok(())
}

/// Run a lightweight persona-authored pre-decision appraisal when a consequential
/// situational change arrived and the persona's own model has contextual weights.
pub(super) async fn maybe_appraise(
    root: &Path,
    work_id: &str,
    actor: &str,
    session: Option<&str>,
) -> Result<()> {
    const ABANDON_PROBE_SQL: &str = "UPDATE invocations SET state=CASE state WHEN 'probe_prepared' THEN 'abandoned_preparation' ELSE state END, updated=?2 WHERE id=?1";
    const INVALID_PROBE_SQL: &str = "UPDATE invocations SET state='probe_invalid', updated=?2 WHERE id=?1 AND state='probe_complete'";
    let mut force_base_effort = false;
    for _attempt in 0..2 {
        let mut store = Store::open(root)?;
        let Some(mut prepared) =
            prepare(&mut store, work_id, actor, session, force_base_effort)?
        else {
            return Ok(());
        };
        let is_local_llm = prepared.settings.mode == provider::AccessMode::LocalLlm;
        let is_constrained_chat = matches!(
            prepared.settings.mode,
            provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
        );
        let output = match runner::invoke(
            root,
            work_id,
            actor,
            prepared.settings.clone(),
            prepared.request(),
            true,
        )
        .await
        {
            Ok(out) => out,
            Err(err) => {
                cleanup_probe_invocation(
                    &mut store,
                    root,
                    work_id,
                    actor,
                    &prepared.call_id,
                    ABANDON_PROBE_SQL,
                    "invoke_failed",
                )?;
                if is_local_llm && is_local_llm_permission_denied(&err) {
                    runner::emit_runner_jsonl(json!({
                        "event": "pre_decision_appraisal_permission_denied",
                        "actor": actor,
                        "work": work_id,
                        "invocation": prepared.call_id,
                        "reason": runner::sanitize_user_facing_error(&err.to_string()),
                    }));
                    return Err(err);
                }
                let Some(fallback_settings) = prepared
                    .fallback_settings
                    .take()
                    .filter(|_| is_effort_downgrade_rejection(&err))
                else {
                    return Err(err);
                };
                force_base_effort = true;
                runner::emit_runner_jsonl(json!({
                    "event": "pre_decision_appraisal_effort_fallback",
                    "actor": actor,
                    "work": work_id,
                    "invocation": prepared.call_id,
                    "failed_invocation": prepared.call_id,
                    "from_effort": prepared.settings.effort,
                    "to_effort": fallback_settings.effort,
                    "reason": runner::sanitize_user_facing_error(&err.to_string()),
                }));
                let retry_call_id = id("appr")?;
                store.transaction(|db| {
                    let admission_paused: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM controls WHERE scope='admission' AND state!='running')",
                        [],
                        |r| r.get(0),
                    )?;
                    if crate::process_control::signal().is_some()
                        || super::live::finish_requested(db, session)?
                        || store::stopped(db, work_id, actor)?.is_some()
                        || admission_paused
                    {
                        return Err(failure(
                            "control stopped before pre-decision appraisal effort fallback",
                        ));
                    }
                    db.execute(
                        "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
                        params![retry_call_id, work_id, actor, prepared.snap_digest, now()],
                    )?;
                    Ok(())
                })?;
                prepared.call_id = retry_call_id;
                match runner::invoke(
                    root,
                    work_id,
                    actor,
                    fallback_settings,
                    prepared.request(),
                    true,
                )
                .await
                {
                    Ok(out) => out,
                    Err(retry_err) => {
                        cleanup_probe_invocation(
                            &mut store,
                            root,
                            work_id,
                            actor,
                            &prepared.call_id,
                            ABANDON_PROBE_SQL,
                            "effort_fallback_invoke_failed",
                        )?;
                        return Err(retry_err);
                    }
                }
            }
        };

        let (maybe_appraisal, reason) = match parse_response(
            output.response.as_bytes(),
            Some(prepared.observed_at),
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                cleanup_probe_invocation(
                    &mut store,
                    root,
                    work_id,
                    actor,
                    &prepared.call_id,
                    INVALID_PROBE_SQL,
                    "parse_failed",
                )?;
                return Err(err);
            }
        };

        let contract = FeatureContract::standard();
        let commit: Result<bool> = store.transaction(|db| {
            if store::stopped(db, work_id, actor)?.is_some() {
                return Ok(false);
            }
            let p_rec = store::required(db, "persona", actor)?;
            let persona: Persona = serde_json::from_value(p_rec.body.clone())?;
            let part_rec = store::required(db, "participation", &format!("{work_id}/{actor}"))?;
            let mut part: Participation = serde_json::from_value(part_rec.body.clone())?;
            let work_rec = store::required(db, "work", work_id)?;
            if p_rec.reference.revision != prepared.persona_rev
                || part_rec.reference.revision != prepared.part_rev
                || work_rec.reference.handle() != prepared.work_handle
                || persona.model.as_deref() != Some(prepared.model_digest.as_str())
            {
                return Ok(false);
            }
            match maybe_appraisal {
                None => {
                    if part.appraisal_use.is_some() {
                        part.appraisal_use = None;
                        store::write(
                            db,
                            "participation",
                            &part_rec.reference.id,
                            part_rec.reference.revision,
                            &part,
                            Some(&prepared.call_id),
                        )?;
                    }
                    Ok(false)
                }
                Some(appraisal) => {
                    if appraisal.features.is_empty() {
                        return Err(failure("pre-decision appraisal had no known features"));
                    }
                    for axis in appraisal.features.keys() {
                        if contract.outputs.iter().any(|out| out.id == *axis) {
                            return Err(failure(format!(
                                "pre-decision appraisal axis '{axis}' is a trait output axis; appraise only situational/affect input axes"
                            )));
                        }
                    }
                    appraisal.validate(&contract).map_err(failure)?;
                    if appraisal
                        .reconsideration
                        .as_ref()
                        .and_then(|r| r.at_unix)
                        .is_some_and(|deadline| deadline <= prepared.observed_at)
                    {
                        return Err(failure(
                            "pre-decision appraisal reconsideration.at_unix must be strictly after now_unix",
                        ));
                    }
                    for (axis, feature) in &appraisal.features {
                        if feature.evidence.is_empty() {
                            return Err(failure(format!(
                                "pre-decision appraisal axis '{axis}' needs at least one supplied evidence handle"
                            )));
                        }
                        if let Some(bad) = feature
                            .evidence
                            .iter()
                            .find(|r| !prepared.supplied_refs.contains(r.as_str()))
                        {
                            return Err(failure(format!(
                                "pre-decision appraisal axis '{axis}' cited unsupplied reference '{bad}'"
                            )));
                        }
                        super::operations::check_references(db, &feature.evidence)?;
                    }
                    if !mutable_heads_current(db, &appraisal)? {
                        // On LocalLlm and ColabCli, cap at 1 attempt rather than doubling
                        // inference latency with a second full pass.
                        return Ok(!is_constrained_chat);
                    }
                    let result =
                        super::operations::record_appraisal(db, &persona, &mut part, &appraisal)?;
                    let eval_ref = part
                        .last_evaluation
                        .clone()
                        .ok_or_else(|| failure("Missing evaluation after pre-decision appraisal"))?;
                    part.appraisal_use = Some(AppraisalUse {
                        evaluation: eval_ref.clone(),
                        work_version: work_rec.reference.handle(),
                        model: prepared.model_digest.clone(),
                        decision: prepared.call_id.clone(),
                        reason: reason.clone(),
                        route_dependencies: vec![],
                    });
                    let result_digest = store::put(db, &result)?;
                    store::write(
                        db,
                        "participation",
                        &part_rec.reference.id,
                        part_rec.reference.revision,
                        &part,
                        Some(&prepared.call_id),
                    )?;
                    store::event(
                        db,
                        work_id,
                        actor,
                        actor,
                        "appraisal_selected",
                        &json!({
                            "method": "pre_decision_appraisal",
                            "result": format!("object:{result_digest}"),
                            "reason": reason,
                        }),
                        Some(&prepared.call_id),
                    )?;
                    runner::emit_runner_jsonl(json!({
                        "event": "pre_decision_appraisal_applied",
                        "actor": actor,
                        "work": work_id,
                        "invocation": prepared.call_id,
                        "features": appraisal.features.keys().collect::<Vec<_>>(),
                        "evaluation": eval_ref,
                    }));
                    Ok(false)
                }
            }
        });
        match commit {
            Ok(true) => continue,
            Ok(false) => return Ok(()),
            Err(err) => {
                cleanup_probe_invocation(
                    &mut store,
                    root,
                    work_id,
                    actor,
                    &prepared.call_id,
                    INVALID_PROBE_SQL,
                    "commit_failed",
                )?;
                return Err(err);
            }
        }
    }
    Ok(())
}
