//! Bind the numerical state and the actual character projection to one decision.
use super::{
    context::{self, Snapshot},
    failure,
    protocol::{AppraisalChoice, AppraisalUse, DecisionV4, NextModel, Participation, Persona},
    store::{self, Reference},
    Result,
};
use crate::persona_model::{Appraisal, AppraisalReconsideration, Evaluation, FeatureContract};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn saw_record(snapshot: &Snapshot, reference: &str, kind: &str) -> bool {
    let data = &snapshot.data;
    if !data["context_recovery"].is_null() {
        return false;
    }
    let whole = |body: &Value| body["reference"] == reference && body["record"].is_object();
    data["selected_resources"]
        .as_array()
        .into_iter()
        .flatten()
        .any(whole)
        || data["new_events"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|event| {
                if event["kind"] == "personal_trial_proposed" {
                    let result = &event["supplied_result"];
                    if event["actor"] != snapshot.actor || event["target"] != snapshot.actor {
                        return false;
                    }
                    if kind == "candidate" {
                        return result["candidate"] == reference
                            && result["model_object"].is_string()
                            && result["probes"]["trigger"].is_object();
                    }
                    if kind == "development" {
                        let rec = &result["development_record"];
                        return result["development"] == reference
                            && rec.get("reference").and_then(|v| v.as_str()) == Some(reference)
                            && rec.get("record").is_some_and(|v| v.is_object());
                    }
                    return false;
                }
                if event["kind"] == "personal_practice" {
                    if snapshot.development_version < 9
                        || snapshot.model.is_none()
                        || event["actor"] != snapshot.actor
                        || event["target"] != snapshot.actor
                    {
                        return false;
                    }
                    let rec = match kind {
                        "development" => &event["supplied_result"]["question"],
                        "question_use" => &event["supplied_result"]["application"],
                        _ => return false,
                    };
                    return whole(rec) && rec["record"]["owner"] == snapshot.actor;
                }
                if event["kind"] != "tool_result" || event["actor"] != snapshot.actor {
                    return false;
                }
                let body = &event["supplied_result"];
                match event["body"]["tool"].as_str() {
                    Some("asset.read" | "persona.read") => whole(body),
                    Some("development.update" | "development.close") if kind == "development" => {
                        whole(body)
                    }
                    Some("persona.initialize" | "persona.patch") if kind == "candidate" => {
                        body["candidate"] == reference
                            && body["model_object"].is_string()
                            && !body["probes"].is_null()
                    }
                    Some("persona.assess") if kind == "assessment" => {
                        body["assessment"] == reference
                            && body["result"]["completed"] == true
                            && body["result"]["observations"]
                                .as_array()
                                .is_some_and(|v| !v.is_empty())
                    }
                    _ => false,
                }
            })
}

/// An immutable candidate or comparison can have been supplied on an earlier
/// accepted decision under the same active generation. Recover the real input
/// and receipt. A reference in a note or index does not satisfy saw_record.
pub(super) fn observed_input(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
    kind: &str,
) -> Result<Option<Value>> {
    let mut statement=db.prepare("SELECT i.id,i.snapshot,i.receipt FROM invocations i JOIN objects o ON o.digest=i.snapshot
        WHERE i.actor=?1 AND (i.state='accepted' OR (i.id=?2 AND i.state='responded')) AND i.receipt IS NOT NULL
        AND instr(CAST(o.bytes AS TEXT),?3)>0 ORDER BY i.rowid DESC")?;
    let mut rows = statement.query(rusqlite::params![
        current.actor,
        current.invocation,
        reference
    ])?;
    while let Some(row) = rows.next()? {
        let call: String = row.get(0)?;
        let source: String = row.get(1)?;
        let stored: Snapshot;
        let input = if call == current.invocation {
            current
        } else {
            stored = store::object(db, &source)?;
            &stored
        };
        if input.actor == current.actor
            && input.epoch == current.epoch
            && input.model == current.model
            && saw_record(input, reference, kind)
        {
            let receipt: String = row.get(2)?;
            let attempt: Value = store::object(db, &receipt)?;
            if attempt["response_completed"] != true || attempt["audit"]["invocation_id"] != call {
                continue;
            }
            let prompt = context::prompt(db, input)?;
            if attempt["audit"]["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes()) {
                continue;
            }
            return Ok(Some(
                json!({"reference":reference,"invocation":call,"snapshot":format!("object:{source}"),
                "provider_receipt":format!("object:{receipt}"),"evidence":"fully_supplied"}),
            ));
        }
    }
    Ok(None)
}

pub(super) fn select_appraisal(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &Persona,
    part: &mut Participation,
    decision: &DecisionV4,
) -> Result<Option<AppraisalUse>> {
    let evaluated = decision
        .operations
        .iter()
        .any(|op| op.tool == "persona.evaluate");
    let mut route_dependencies = Vec::new();
    let reason = match &decision.next_context.appraisal {
        Some(AppraisalChoice::Baseline { reason }) => {
            if snapshot.development_version >= 6 && snapshot.model.is_some() && reason.trim().is_empty() {
                return Err(failure("Give your reason for using baseline instead of a situational appraisal"));
            }
            if evaluated && snapshot.development_version >= 6 {
                return Err(failure("Choose baseline or a fresh persona.evaluate result, not both"));
            }
            return Ok(None);
        }
        Some(AppraisalChoice::BeforeAction { appraisal, reason, alternatives }) => {
            if snapshot.development_version<8 || snapshot.model.is_none() || !snapshot.data["context_recovery"].is_null() || !decision.operations.is_empty() || !decision.examining.is_empty() || decision.reply.is_some()
                || !matches!(decision.next_model,NextModel::Preserve) || !matches!(&decision.persona_maintenance, super::protocol::PersonalMaintenance::Ordinary(super::protocol::Maintenance::NoChange{..}))
                || !matches!(&decision.continuation,super::protocol::Continuation::Ready{..}) || reason.trim().is_empty() {
                return Err(failure("To hold a choice for your appraisal, use an ordinary input, give a reason, keep the model, choose ready and leave operations and reply for the fresh decision. Use evaluate if acting independently now."));
            }
            // Ground the pause in the actual completed input, not just the prepared desk.
            let receipt: String = db.query_row("SELECT receipt FROM invocations WHERE id=?1", [&snapshot.invocation], |r| r.get(0))?;
            verify_input(db, snapshot, &snapshot.invocation, &store::object(db, &receipt)?)?;
            let options = super::development::deliberation::comparison(db, snapshot, appraisal, alternatives, &decision.next_context.references)?;
            let mut result=super::operations::record_appraisal(db,persona,part,appraisal)?;
            if !options.routes.is_empty() { result["route_responses"] = json!(options.routes); }
            route_dependencies = options.dependencies;
            let digest=store::put(db,&result)?;
            store::event(db,&snapshot.work,&snapshot.actor,&snapshot.actor,"appraisal_selected",&json!({"method":"before_action","result":format!("object:{digest}"),"reason":reason}),Some(&snapshot.invocation))?;
            reason.clone()
        }
        Some(AppraisalChoice::Evaluate { appraisal, reason }) => {
            if reason.trim().is_empty() || snapshot.model.is_none()
                || !matches!(decision.next_model, NextModel::Preserve) {
                return Err(failure("Evaluate needs an active, preserved model and a reason. Select baseline on a model switch, then appraise on the fresh call."));
            }
            if evaluated {
                return Err(failure("Choose one source for a fresh appraisal: next_context.appraisal or persona.evaluate"));
            }
            let result = super::operations::evaluate_appraisal(db, snapshot, persona, part, appraisal)?;
            let digest = store::put(db, &result)?;
            store::event(db, &snapshot.work, &snapshot.actor, &snapshot.actor, "appraisal_selected",
                &json!({"method":"next_context.appraisal","result":format!("object:{digest}"),"reason":reason}),
                Some(&snapshot.invocation))?;
            reason.clone()
        }
        Some(AppraisalChoice::Reuse { evaluation, reason }) => {
            if snapshot.data["last_contextual_evaluation"]["shared_input"] == "all_unknown" {
                return Err(failure("Route responses apply to one choice. Use baseline or appraise current facts rather than reusing an all-unknown common input."));
            }
            if !matches!(decision.next_model, NextModel::Preserve) {
                if snapshot.model.is_none() || reason.trim().is_empty() || evaluated {
                    return Err(failure("Reuse needs an active model and a nonblank reason without a competing persona.evaluate operation"));
                }
                return Ok(None);
            }
            let supplied_ref = snapshot.data["last_contextual_evaluation"]["reference"].as_str();
            let resolved = match evaluation
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "current")
            {
                Some(explicit) => Some(explicit),
                None => supplied_ref,
            };
            if reason.trim().is_empty()
                || evaluated
                || resolved.is_none()
                || part.last_evaluation.as_deref() != resolved
                || supplied_ref != resolved
                || !snapshot.data["last_contextual_evaluation"]["outputs"].is_object()
            {
                let hint = match (
                    snapshot.data["last_contextual_evaluation"]["status"].as_str(),
                    supplied_ref,
                    evaluation.as_deref(),
                ) {
                    (Some("refresh_appraisal"), _, _) => {
                        "Reuse is unavailable because last_contextual_evaluation requires refresh_appraisal (outputs_supplied=false); choose baseline or evaluate a fresh appraisal"
                            .to_owned()
                    }
                    (_, Some(exp), Some(got)) if got.trim() != exp => format!(
                        "Reuse evaluation digest '{got}' did not match supplied last_contextual_evaluation.reference '{exp}' (omit evaluation to reuse the supplied current evaluation automatically)"
                    ),
                    _ => {
                        "Reuse needs the supplied current evaluation and your reason for its continuing applicability"
                            .to_owned()
                    }
                };
                return Err(failure(hint));
            }
            reason.clone()
        }
        None if evaluated => "New appraisal for the following decision".into(),
        None if snapshot.model.is_some() && snapshot.development_version >= 4 => {
            return Err(failure("Choose next_context.appraisal explicitly: baseline, evaluate, before_action or reuse, using the form in this decision's schema"));
        }
        None => return Ok(None),
    };
    Ok(Some(AppraisalUse {
        evaluation: part
            .last_evaluation
            .clone()
            .ok_or_else(|| failure("Missing evaluation"))?,
        work_version: snapshot.data["work"]["reference"]
            .as_str()
            .ok_or_else(|| failure("Missing work version"))?
            .into(),
        model: snapshot
            .model
            .clone()
            .ok_or_else(|| failure("Appraisal requires an active model"))?,
        decision: snapshot.invocation.clone(),
        reason,
        route_dependencies,
    }))
}

fn reconsideration(
    db: &Connection,
    part: &Participation,
    choice: &AppraisalReconsideration,
    origin: &Value,
    observed_at: i64,
) -> Result<Value> {
    let decision = origin["invocation"].as_str().ok_or_else(|| failure("Missing appraisal origin"))?;
    let mut report = serde_json::to_value(choice)?;
    report["origin_decision"] = json!(format!("experience:{decision}@1"));
    let mut due = false;
    if let Some(deadline) = choice.at_unix {
        due = observed_at >= deadline;
        report["time_reached"] = json!(due);
    }
    if let Some(kind) = &choice.event_kind {
        // The fresh appraisal's input is the boundary. Reusing that appraisal
        // or adopting an in-flight response after an arrival cannot move it.
        let after = origin["input_through_event"].as_i64().ok_or_else(|| failure("Missing appraisal input boundary"))?;
        let event = db.query_row(
            "SELECT e.seq,e.actor,e.target FROM events e
             WHERE e.work=?1 AND e.actor<>?2 AND e.kind=?3 AND e.seq>?4
               AND (e.target=?2 OR (e.target='*' AND EXISTS (
                 SELECT 1 FROM events invitation WHERE invitation.work=e.work
                 AND invitation.target=?2 AND invitation.kind='invitation' AND invitation.seq<=e.seq)))
             ORDER BY e.seq LIMIT 1",
            params![part.work, part.persona, kind, after],
            |row| {
                let seq: i64 = row.get(0)?;
                let author: String = row.get(1)?;
                let target: String = row.get(2)?;
                Ok(json!({"seq":seq,"experience":format!("experience:event-{seq}@1"),"kind":kind,"author":author,"target":target}))
            },
        ).optional()?;
        if let Some(event) = event {
            due = true;
            report["matched_event"] = event;
        }
    }
    report["due"] = json!(due);
    Ok(report)
}

pub(super) fn contextual(
    db: &Connection,
    part: &Participation,
    work: &Reference,
    active: Option<&str>,
    observed_at: i64,
) -> Result<Value> {
    let Some(selected) = &part.appraisal_use else {
        return Ok(Value::Null);
    };
    let mut view = context::evaluation_view(db, &selected.evaluation)?;
    let mut stale = Vec::new();
    if selected.work_version != work.handle() {
        stale.push(selected.work_version.clone());
    }
    if Some(selected.model.as_str()) != active || view["model"] != selected.model {
        stale.push(format!("object:{}", selected.model));
    }
    let appraisal: crate::persona_model::Appraisal =
        serde_json::from_value(view["appraisal"].clone())?;
    for reference in appraisal.features.values().flat_map(|f| &f.evidence).chain(&selected.route_dependencies) {
        if reference.starts_with("object:") || reference.starts_with("experience:") {
            continue;
        }
        let record = store::exact(db, reference)?;
        let head = store::required(db, &record.reference.kind, &record.reference.id)?;
        if head.reference != record.reference || head.body["retired"] == true {
            stale.push(reference.clone());
        }
    }
    let origin = serde_json::to_value(context::appraisal_provenance(
        db, &part.work, &part.persona, &selected.evaluation, part.turn,
    )?)?;
    let review = appraisal.reconsideration.as_ref()
        .map(|choice| reconsideration(db, part, choice, &origin, observed_at))
        .transpose()?;
    if !stale.is_empty() || review.as_ref().is_some_and(|rule| rule["due"] == true) {
        stale.sort();
        stale.dedup();
        view = json!({"reference":selected.evaluation,"changed_dependencies":stale,
            "status":"refresh_appraisal","outputs_supplied":false});
    }
    if appraisal.features.is_empty() && view["outputs"].is_object() {
        view["shared_input"] = json!("all_unknown");
    }
    if let Some(report) = review {
        view["reconsideration"] = report;
    }
    view["selection"] = serde_json::to_value(selected)?;
    view["correspondence"]=context::appraisal_correspondence(db,&part.work,&part.persona,selected)?;
    view["provenance"] = origin;
    Ok(view)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn inclinations_match(expected: &BTreeMap<String, f64>, actual: &Value, rounded: bool) -> bool {
    let Some(map) = actual.as_object() else {
        return false;
    };
    if map.len() != expected.len() {
        return false;
    }
    let tol = if rounded { 1e-9 } else { 1e-12 };
    expected.iter().all(|(axis, val)| {
        let target = if rounded { round3(*val) } else { *val };
        map.get(axis)
            .and_then(Value::as_f64)
            .is_some_and(|v| v.is_finite() && (v - target).abs() <= tol)
    })
}

fn verify_character_state(data: &Value, source: &str) -> Result<()> {
    let raw_state = data.get("character_state");
    let raw_cue = data.get("active_character_cue");
    let has_state = raw_state.is_some_and(|v| !v.is_null());
    let has_cue = raw_cue.is_some_and(|v| !v.is_null());
    if !has_state {
        if has_cue {
            return Err(failure(
                "Supplied active_character_cue has no corresponding character_state",
            ));
        }
        return Ok(());
    }
    let Some(state) = raw_state.and_then(Value::as_object) else {
        return Err(failure("Supplied character_state must be a JSON object"));
    };
    let contextual = source == "last_contextual_evaluation";
    let expected_basis = if contextual { "contextual" } else { "baseline" };
    if state.get("basis").and_then(Value::as_str) != Some(expected_basis) {
        return Err(failure(
            "Supplied character_state basis differs from the active model evaluation",
        ));
    }
    let outputs_map = data[source]["outputs"]
        .as_object()
        .ok_or_else(|| failure("Active model evaluation is missing outputs"))?;
    let mut expected_outputs = BTreeMap::new();
    for (axis, val) in outputs_map {
        let Some(num) = val.as_f64().filter(|v| v.is_finite()) else {
            return Err(failure("Active model evaluation contains nonfinite output"));
        };
        expected_outputs.insert(axis.clone(), num);
    }
    let Some(state_inclinations) = state.get("inclinations") else {
        return Err(failure("Supplied character_state is missing inclinations"));
    };
    if !inclinations_match(&expected_outputs, state_inclinations, true) {
        return Err(failure(
            "Supplied character_state inclinations differ from the active model evaluation",
        ));
    }
    // Verify modeled_affect (VAD) agrees strictly with grounded contextual appraisal features.
    let mut expected_affect: Vec<(&str, f64, &Value)> = Vec::new();
    if contextual {
        if let Some(features) = data[source]["appraisal"]["features"].as_object() {
            for key in ["valence", "arousal", "dominance"] {
                if let Some(feat) = features.get(key) {
                    if let Some(val) = feat.get("value").and_then(Value::as_f64) {
                        if let Some(interp) = feat.get("interpretation") {
                            expected_affect.push((key, val, interp));
                        }
                    }
                }
            }
        }
    }
    match state.get("modeled_affect").filter(|v| !v.is_null()) {
        None => {
            if !expected_affect.is_empty() {
                return Err(failure(
                    "Supplied character_state omitted grounded modeled_affect from contextual appraisal",
                ));
            }
        }
        Some(actual_affect) => {
            let Some(affect_map) = actual_affect.as_object() else {
                return Err(failure(
                    "Supplied character_state modeled_affect must be a JSON object",
                ));
            };
            if expected_affect.is_empty() || affect_map.len() != expected_affect.len() {
                return Err(failure(
                    "Supplied character_state modeled_affect differs from the active appraisal",
                ));
            }
            for (key, raw_val, interp) in expected_affect {
                let Some(entry) = affect_map.get(key) else {
                    return Err(failure(
                        "Supplied character_state modeled_affect is missing an appraised affect axis",
                    ));
                };
                let ok_val = entry
                    .get("value")
                    .and_then(Value::as_f64)
                    .is_some_and(|v| v.is_finite() && (v - round3(raw_val)).abs() <= 1e-9);
                if !ok_val || entry.get("interpretation") != Some(interp) {
                    return Err(failure(
                        "Supplied character_state modeled_affect differs from the appraised VAD feature",
                    ));
                }
            }
        }
    }
    let state_value = raw_state.expect("checked has_state");
    if let Some(cue) = raw_cue.filter(|v| !v.is_null()) {
        let expected_cue = crate::persona_model::projection::recency_cue(state_value);
        if *cue != expected_cue {
            return Err(failure(
                "Supplied active_character_cue differs from character_state",
            ));
        }
    } else if state.contains_key("dominant_poles") {
        return Err(failure(
            "Supplied v1.0 character_state is missing active_character_cue",
        ));
    }
    Ok(())
}

pub(super) fn verify_input(db: &Connection, snapshot: &Snapshot, call: &str, attempt: &Value) -> Result<()> {
    let audit = &attempt["audit"];
    let prompt = context::prompt(db, snapshot)?;
    if snapshot.invocation != call || attempt["response_completed"] != true || audit["invocation_id"] != call
        || audit["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes()) {
        return Err(failure("Completed provider call does not match its retained input"));
    }
    if snapshot.development_version >= 13 {
        let data = &snapshot.data;
        if let Some(model) = &snapshot.model {
            let package = super::character_paths::package(db, model, &snapshot.actor)?;
            let contract = FeatureContract::standard();
            let expected_numerical = package.numerical_digest(&contract).map_err(failure)?;
            if data["identity"]["id"] != snapshot.actor
                || data["identity"]["active_model"] != model.as_str()
                || data["identity"]["numerical"] != expected_numerical.as_str()
                || !data["initial_seed"].is_null()
            {
                return Err(failure(
                    "Supplied identity metadata differs from the active owned character package",
                ));
            }
            let source = if data["last_contextual_evaluation"]["outputs"].is_object() {
                "last_contextual_evaluation"
            } else {
                "baseline_character"
            };
            if data["character_state"]["inclinations_from"] != source
                || data["baseline_character"]["model"] != model.as_str()
                || data["baseline_character"]["contract"] != package.contract.as_str()
                || !data["baseline_character"]["outputs"].is_object()
                || data[source]["model"] != model.as_str()
                || !data[source]["outputs"].is_object()
                || data[source]["contract"] != data["baseline_character"]["contract"]
            {
                return Err(failure(
                    "Current inclination source differs from the supplied model evaluation",
                ));
            }
            if let Some(digest) = data[source]["reference"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
            {
                let retained: Evaluation = store::object(db, digest)?;
                let supplied_appraisal: Appraisal =
                    serde_json::from_value(data[source]["appraisal"].clone())?;
                if retained.model != model.as_str()
                    || data[source]["contract"] != retained.contract.as_str()
                    || retained.appraisal != supplied_appraisal
                    || !inclinations_match(&retained.inclinations(), &data[source]["outputs"], false)
                {
                    return Err(failure(
                        "Supplied model evaluation differs from its retained forward trace",
                    ));
                }
            }
            verify_character_state(data, source)?;
        } else if data.get("character_state").is_some_and(|v| !v.is_null())
            || data.get("active_character_cue").is_some_and(|v| !v.is_null())
        {
            return Err(failure(
                "Pending character input cannot supply character_state or active_character_cue",
            ));
        }
    }
    let images: Vec<_> = context::image_inputs(db, snapshot)?.iter().map(crate::provider::ImageInput::audit).collect();
    let supplied = audit.get("image_inputs").cloned().unwrap_or_else(|| json!([]));
    if supplied != json!(images) {
        return Err(failure("Completed provider image inputs differ from the retained ordered images"));
    }
    Ok(())
}

/// Reconstruct the exact prompt before attributing its projection, both on
/// initial receipt and when inspecting an immutable historical choice.
pub(super) fn verified_supply(
    db: &Connection,
    call: &str,
    receipt: &str,
    response: &str,
) -> Result<Option<Value>> {
    let source: String = db.query_row(
        "SELECT snapshot FROM invocations WHERE id=?1",
        [call],
        |r| r.get(0),
    )?;
    let snapshot: Snapshot = store::object(db, &source)?;
    let attempt: Value = store::object(db, receipt)?;
    if snapshot.model.is_none() || attempt["response_completed"] != true {
        return Ok(None);
    }
    verify_input(db, &snapshot, call, &attempt)?;
    Ok(Some(supply_body(&snapshot, &source, receipt, response, &attempt)))
}

/// Describe a frozen, verified input, independently of the current identity or library heads.
pub(super) fn supply_body(snapshot: &Snapshot, source: &str, receipt: &str, response: &str, attempt: &Value) -> Value {
    let data = &snapshot.data;
    let contextual = &data["last_contextual_evaluation"];
    let audit = &attempt["audit"];
    let mut body = json!({
        "invocation":snapshot.invocation,"owner":snapshot.actor,"work":snapshot.work,"epoch":snapshot.epoch,
        "package":snapshot.model,"numerical":data["identity"]["numerical"],
        "contract":data["baseline_character"]["contract"],"configuration":format!("persona:{}@{}",snapshot.actor,snapshot.persona_revision),
        "baseline":data["baseline_character"],"contextual":contextual,
        "provider_model":attempt["reported_model"],"reasoning_effort":attempt["reported_effort"],
        "prompt_sha256":audit["prompt_sha256"],"wire_sha256":audit["request_sha256"],
        "image_inputs":snapshot.image_blobs,"provider_image_audit":audit.get("image_inputs").cloned().unwrap_or_else(||json!([])),
        "snapshot":format!("object:{source}"),"provider_receipt":format!("object:{receipt}"),
        "response":format!("object:{response}"),"observation":"supplied"
    });
    if let Some(routes) = data["decision_continuity"]["before_action"].get("route_responses") {
        body["route_responses"] = routes.clone();
    }
    if let Some(state) = data.get("character_state").filter(|v| v.is_object()) {
        body["character_state"] = state.clone();
    }
    if let Some(cue) = data.get("active_character_cue").filter(|v| v.is_object()) {
        body["active_character_cue"] = cue.clone();
    }
    body
}

/// A use is written once, on provider return. Its library head is not the
/// authority for an older input. Only link the original first edition if the
/// writer, identity, projection and all claims it contains match that call.
pub(super) fn original_use(db: &Connection, call: &str, supplied: &Value) -> Result<Option<String>> {
    let original = db.query_row(
        "SELECT digest,invocation FROM versions WHERE kind='character_use' AND id=?1 AND revision=1",
        [call], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    ).optional()?;
    let Some((digest, writer)) = original else { return Ok(None) };
    let body: Value = store::object(db, &digest)?;
    // A text-only receipt need not declare images. If either image field is
    // present, or the call actually had images, require both ordered lists.
    let image_fields = ["image_inputs", "provider_image_audit"];
    let no_images_declared = image_fields.iter().all(|&k| body.get(k).is_none()
        && supplied[k].as_array().is_some_and(Vec::is_empty));
    // Historical character_use editions may predate optional projection mirrors
    // (`character_state`, `active_character_cue`). If recorded, they must match
    // verbatim, and an edition cannot carry `active_character_cue` without `character_state`.
    let omitted_projection = |fields: &serde_json::Map<String, Value>, key: &str| -> bool {
        match key {
            "active_character_cue" => fields.get("active_character_cue").is_none(),
            "character_state" => {
                fields.get("character_state").is_none()
                    && fields.get("active_character_cue").is_none()
            }
            _ => false,
        }
    };
    let expected = supplied.as_object().ok_or_else(|| failure("Missing verified character input"))?;
    if writer.as_deref() != Some(call) || !body.as_object().is_some_and(|fields| {
        fields.keys().all(|k| expected.contains_key(k)) && expected.iter().all(|(k, value)| {
            fields.get(k) == Some(value)
                || (no_images_declared && image_fields.contains(&k.as_str()))
                || omitted_projection(fields, k.as_str())
        })
    }) {
        return Err(failure("The original character-use record differs from the completed input or its writer"));
    }
    Ok(Some(format!("character_use:{call}@1")))
}
