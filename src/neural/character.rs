//! Bind the numerical state and canonical Tray 1 compass projection to one decision.
use super::{
    context::{self, Snapshot},
    failure,
    protocol::{
        AppraisalChoice, AppraisalUse, Continuation, DecisionV5, NextModel, Participation, Persona,
    },
    store::{self, Reference},
    tray, Result,
};
use crate::persona_model::{
    clean_zero, round3, Appraisal, AppraisalReconsideration, Evaluation, FeatureContract,
    ModelPackage,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn saw_record(snapshot: &Snapshot, reference: &str, kind: &str) -> bool {
    let data = &snapshot.data;
    if tray::has_context_recovery(data) {
        return false;
    }
    let whole = |body: &Value| body["reference"] == reference && body["record"].is_object();
    tray::selected_resources(data).iter().any(whole)
        || tray::new_events(data).iter().any(|event| {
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
    let mut statement = db.prepare(
        "SELECT i.id,i.snapshot,i.receipt FROM invocations i JOIN objects o ON o.digest=i.snapshot
        WHERE i.actor=?1 AND (i.state='accepted' OR (i.id=?2 AND i.state='responded')) AND i.receipt IS NOT NULL
        AND instr(CAST(o.bytes AS TEXT),?3)>0 ORDER BY i.rowid DESC",
    )?;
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
            return Ok(Some(json!({
                "reference": reference,
                "invocation": call,
                "snapshot": format!("object:{source}"),
                "provider_receipt": format!("object:{receipt}"),
                "evidence": "fully_supplied"
            })));
        }
    }
    Ok(None)
}

fn snapshot_work_version(db: &Connection, snapshot: &Snapshot) -> Result<String> {
    if let Some(work_ref) = snapshot.data["work"]["reference"].as_str() {
        return Ok(work_ref.to_owned());
    }
    Ok(store::required(db, "work", &snapshot.work)?
        .reference
        .handle())
}

#[allow(clippy::too_many_arguments)]
fn record_appraisal_choice(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &Persona,
    part: &mut Participation,
    appraisal: &Appraisal,
    reason: &str,
    method: &str,
    choice: &str,
) -> Result<Option<AppraisalUse>> {
    let result = super::operations::evaluate_appraisal(db, snapshot, persona, part, appraisal)?;
    let digest = store::put(db, &result)?;
    store::event(
        db,
        &snapshot.work,
        &snapshot.actor,
        &snapshot.actor,
        "appraisal_selected",
        &json!({
            "method": method,
            "choice": choice,
            "result": format!("object:{digest}"),
            "reason": reason
        }),
        Some(&snapshot.invocation),
    )?;
    Ok(Some(AppraisalUse {
        evaluation: part
            .last_evaluation
            .clone()
            .ok_or_else(|| failure("Missing evaluation"))?,
        work_version: snapshot_work_version(db, snapshot)?,
        model: snapshot
            .model
            .clone()
            .ok_or_else(|| failure("Appraisal requires an active model"))?,
        decision: snapshot.invocation.clone(),
        reason: reason.to_owned(),
        route_dependencies: Vec::new(),
    }))
}

pub(super) fn select_appraisal(
    db: &Connection,
    snapshot: &Snapshot,
    persona: &Persona,
    part: &mut Participation,
    decision: &DecisionV5,
) -> Result<Option<AppraisalUse>> {
    match &decision.next_context.appraisal {
        AppraisalChoice::Keep => {
            if snapshot.model.is_none() || !matches!(decision.next_model, NextModel::Preserve) {
                part.last_evaluation = None;
                return Ok(None);
            }
            let active_model = snapshot
                .model
                .as_deref()
                .ok_or_else(|| failure("Appraisal requires an active model"))?;
            let work_version = snapshot_work_version(db, snapshot)?;
            let compass = tray::compass(&snapshot.data);
            let stale_weather = compass
                .and_then(|c| c["weather"]["status"].as_str())
                .is_some_and(|s| matches!(s, "refresh_appraisal" | "reconsideration_due"));
            let supplied_contextual = tray::is_contextual_basis(&snapshot.data);
            let supplied_ref = compass.and_then(|c| c["weather"]["reference"].as_str());

            if let Some(existing) = &part.appraisal_use {
                let matches_existing = existing.model == active_model
                    && existing.work_version == work_version
                    && part.last_evaluation.as_deref() == Some(existing.evaluation.as_str())
                    && supplied_ref == Some(existing.evaluation.as_str());
                if matches_existing && !stale_weather && supplied_contextual {
                    return Ok(Some(AppraisalUse {
                        evaluation: existing.evaluation.clone(),
                        model: existing.model.clone(),
                        work_version,
                        decision: snapshot.invocation.clone(),
                        reason: existing.reason.clone(),
                        route_dependencies: Vec::new(),
                    }));
                }
                let pending_refresh_in_recovery = matches_existing
                    && tray::has_context_recovery(&snapshot.data)
                    && compass.and_then(|c| c["weather"]["status"].as_str())
                        == Some("refresh_appraisal")
                    && compass
                        .and_then(|c| c["weather"]["changed_dependencies"].as_array())
                        .is_none_or(Vec::is_empty)
                    && compass
                        .and_then(|c| c["weather"]["reconsideration"]["due"].as_bool())
                        != Some(true);
                if pending_refresh_in_recovery {
                    let is_unconsumed_refresh = context::appraisal_provenance(
                        db,
                        &part.work,
                        &part.persona,
                        &existing.evaluation,
                        part.turn,
                    )?
                    .is_some_and(|origin| {
                        origin["choice"].as_str() == Some("refresh")
                            && origin["invocation"].as_str() == Some(existing.decision.as_str())
                    });
                    if is_unconsumed_refresh {
                        return Ok(Some(existing.clone()));
                    }
                }
            }
            part.last_evaluation = None;
            Ok(None)
        }
        AppraisalChoice::Baseline { reason } => {
            if snapshot.model.is_some() && reason.trim().is_empty() {
                return Err(failure(
                    "Give your reason for using baseline instead of a situational appraisal",
                ));
            }
            let was_contextual = part.last_evaluation.is_some() || part.appraisal_use.is_some();
            part.last_evaluation = None;
            if snapshot.model.is_some() && was_contextual {
                store::event(
                    db,
                    &snapshot.work,
                    &snapshot.actor,
                    &snapshot.actor,
                    "appraisal_selected",
                    &json!({"method": "baseline", "reason": reason}),
                    Some(&snapshot.invocation),
                )?;
            }
            Ok(None)
        }
        AppraisalChoice::Evaluate { appraisal, reason } => {
            if tray::has_context_recovery(&snapshot.data) {
                return Err(failure(
                    "Cannot evaluate a new situational appraisal during context recovery (bodies are withheld). Use next_context.appraisal {\"kind\":\"keep\"} or {\"kind\":\"baseline\",\"reason\":\"...\"}, then appraise on the next ordinary turn.",
                ));
            }
            if reason.trim().is_empty()
                || snapshot.model.is_none()
                || !matches!(decision.next_model, NextModel::Preserve)
            {
                return Err(failure(
                    "Evaluate needs an active, preserved model and a reason. Select baseline or keep on a model switch, then appraise on the fresh call.",
                ));
            }
            record_appraisal_choice(
                db,
                snapshot,
                persona,
                part,
                appraisal,
                reason,
                "next_context.appraisal",
                "evaluate",
            )
        }
        AppraisalChoice::Refresh { appraisal, reason } => {
            if snapshot.model.is_none()
                || tray::has_context_recovery(&snapshot.data)
                || reason.trim().is_empty()
                || !decision.operations.is_empty()
                || decision.reply.is_some()
                || !matches!(decision.next_model, NextModel::Preserve)
                || !matches!(decision.continuation, Continuation::Ready { .. })
            {
                return Err(failure(
                    "Refresh (two-turn breaking-news weather refresh) requires an active preserved model, ordinary input, a nonblank reason, continuation kind='ready', empty operations ([]), and reply=null so the fresh turn acts under the newly evaluated compass needles.",
                ));
            }
            record_appraisal_choice(
                db,
                snapshot,
                persona,
                part,
                appraisal,
                reason,
                "refresh",
                "refresh",
            )
        }
    }
}

fn package_review_targets_actor(db: &Connection, digest: &str, actor: &str) -> bool {
    let Ok(notice) = store::object::<Value>(db, digest) else {
        return false;
    };
    let Some(reference) = notice["reference"].as_str() else {
        return false;
    };
    let Ok(review) = store::exact(db, reference) else {
        return false;
    };
    if review.reference.kind != "package_review" {
        return false;
    }
    let subject = &review.body["subject"];
    if subject["delivery"]
        .as_str()
        .and_then(|delivery_ref| store::exact(db, delivery_ref).ok())
        .is_some_and(|delivery| {
            delivery.reference.kind == "delivery"
                && delivery.body["owner"].as_str() == Some(actor)
        })
    {
        return true;
    }
    subject["members"].as_object().is_some_and(|members| {
        members
            .values()
            .any(|member| member["content_author"].as_str() == Some(actor))
    })
}

fn reconsideration(
    db: &Connection,
    part: &Participation,
    choice: &AppraisalReconsideration,
    origin: &Value,
    observed_at: i64,
) -> Result<Value> {
    let mut report = serde_json::to_value(choice)?;
    if let Some(decision) = origin["invocation"].as_str() {
        report["origin_decision"] = json!(format!("experience:{decision}@1"));
    } else {
        report["origin_missing"] = json!(true);
    }
    let mut due = false;
    if let Some(deadline) = choice.at_unix {
        due = observed_at >= deadline;
        report["time_reached"] = json!(due);
    }
    if let Some(requested_kind) = &choice.event_kind {
        // The fresh appraisal's input is the boundary. Keeping that appraisal
        // or adopting an in-flight response after an arrival cannot move it.
        if let Some(after) = origin["input_through_event"].as_i64() {
            let mut stmt = db.prepare(
                "SELECT e.seq,e.kind,e.actor,e.target,e.digest FROM events e
             WHERE e.work=?1 AND e.actor<>?2 AND e.seq>?3
               AND (e.target=?2 OR (e.target='*'
                 AND EXISTS (
                   SELECT 1 FROM events invitation
                   WHERE invitation.work=e.work AND invitation.target=?2
                     AND invitation.kind='invitation' AND invitation.seq<=e.seq)
                 AND (e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                   OR EXISTS (
                     SELECT 1 FROM events accepted
                     JOIN objects accept_body ON accept_body.digest=accepted.digest
                     WHERE accepted.work=e.work AND accepted.actor=?2
                       AND accepted.kind='invitation_response'
                       AND accepted.seq<=e.seq
                       AND json_valid(CAST(accept_body.bytes AS TEXT))
                       AND json_type(CAST(accept_body.bytes AS TEXT),'$.accept')='true'
                       AND NOT EXISTS (
                         SELECT 1 FROM events ended
                         WHERE ended.work=e.work
                           AND ended.seq>accepted.seq AND ended.seq<=e.seq
                           AND ((ended.actor=?2 AND ended.kind IN ('participation_left','invitation_response'))
                             OR (ended.target=?2 AND ended.kind IN ('invitation','persona_retired'))
                             OR ended.kind='activity_dissolved')
                       )
                   ))))
             ORDER BY e.seq ASC",
            )?;
            let mut rows = stmt.query(params![part.work, part.persona, after])?;
            while let Some(row) = rows.next()? {
                let seq: i64 = row.get(0)?;
                let ev_kind: String = row.get(1)?;
                let author: String = row.get(2)?;
                let target: String = row.get(3)?;
                let digest: String = row.get(4)?;
                let targeted_package_review = ev_kind == "package_review"
                    && (target == part.persona
                        || (target == "*"
                            && matches!(
                                requested_kind.as_str(),
                                "peer_message" | "result_review"
                            )
                            && package_review_targets_actor(db, &digest, &part.persona)));
                let incoming_peer_message = (target == part.persona || targeted_package_review)
                    && store::is_direct_peer_message_kind(ev_kind.as_str());
                let incoming_room_update = (target == part.persona || target == "*")
                    && store::is_room_coordination_kind(ev_kind.as_str());
                if store::wait_event_matches(
                    requested_kind.as_str(),
                    ev_kind.as_str(),
                    incoming_peer_message,
                    incoming_room_update,
                    targeted_package_review,
                ) {
                    due = true;
                    report["matched_event"] = json!({
                        "seq": seq,
                        "experience": format!("experience:event-{seq}@1"),
                        "kind": ev_kind,
                        "author": author,
                        "target": target
                    });
                    break;
                }
            }
        } else {
            // Provenance boundary unavailable: mark due instead of aborting snapshot generation.
            report["origin_missing"] = json!(true);
            due = true;
        }
    }
    report["due"] = json!(due);
    Ok(report)
}

/// Non-blocking freshness audit for `asset:<id>@<rev>` handles cited in
/// `appraisal.features[*].evidence`. Flags newer asset revisions or unresolved
/// active warnings without invalidating the retained appraisal.
fn evidence_freshness_warnings(db: &Connection, appraisal: &Appraisal) -> Result<Vec<Value>> {
    let mut cited_assets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (axis, feature) in &appraisal.features {
        for handle in &feature.evidence {
            if handle.starts_with("asset:") {
                let axes = cited_assets.entry(handle.clone()).or_default();
                if axes.last().map(String::as_str) != Some(axis.as_str()) {
                    axes.push(axis.clone());
                }
            }
        }
    }
    let mut warnings = Vec::new();
    for (handle, axes) in cited_assets {
        let Some(tail) = handle.strip_prefix("asset:") else {
            continue;
        };
        let Some((asset_id, rev_str)) = tail.rsplit_once('@') else {
            continue;
        };
        let Ok(cited_rev) = rev_str.parse::<i64>() else {
            continue;
        };
        if asset_id.is_empty() || handle != format!("asset:{asset_id}@{cited_rev}") {
            continue;
        }
        let head_rev: Option<i64> = {
            let mut stmt =
                db.prepare_cached("SELECT revision FROM heads WHERE kind='asset' AND id=?1")?;
            stmt.query_row([asset_id], |r| r.get(0)).optional()?
        };
        let newer_revision = head_rev.filter(|&rev| rev > cited_rev);
        let active_warnings = super::asset_feedback::active_warnings(db, &handle)?;
        if newer_revision.is_none() && active_warnings.is_empty() {
            continue;
        }
        let mut entry = json!({
            "cited": &handle,
            "asset_id": asset_id,
            "cited_revision": cited_rev,
            "axes": axes,
        });
        if let Some(latest) = newer_revision {
            entry["current_revision"] = json!(format!("asset:{asset_id}@{latest}"));
            entry["latest_revision"] = json!(latest);
        }
        if !active_warnings.is_empty() {
            entry["active_warning_count"] = json!(active_warnings.len());
            entry["active_warnings"] = json!(active_warnings);
        }
        warnings.push(entry);
    }
    Ok(warnings)
}

/// Evaluate contextual weather validity. Decoupled from mutable `outcome:` and
/// `asset:` handle bumps: invalidates ONLY on `work_version` change,
/// `active_model` change, or explicit persona `reconsideration` trigger
/// (`at_unix` / `event_kind`). Newer revisions or active warnings on cited
/// `asset:` evidence are surfaced as non-blocking `evidence_freshness_warnings`.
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
    let appraisal: Appraisal = serde_json::from_value(view["appraisal"].clone())?;
    let freshness_warnings = evidence_freshness_warnings(db, &appraisal)?;
    let origin = serde_json::to_value(context::appraisal_provenance(
        db,
        &part.work,
        &part.persona,
        &selected.evaluation,
        part.turn,
    )?)?;
    let review = if stale.is_empty() {
        appraisal
            .reconsideration
            .as_ref()
            .map(|choice| reconsideration(db, part, choice, &origin, observed_at))
            .transpose()?
    } else {
        None
    };
    if !stale.is_empty() || review.as_ref().is_some_and(|rule| rule["due"] == true) {
        stale.sort();
        stale.dedup();
        view = json!({
            "reference": selected.evaluation,
            "changed_dependencies": stale,
            "status": "refresh_appraisal",
            "outputs_supplied": false
        });
    }
    if !freshness_warnings.is_empty() {
        view["evidence_freshness_warnings"] = json!(freshness_warnings);
    }
    if !appraisal.features.values().any(|f| f.value.is_some()) && view["outputs"].is_object() {
        view["shared_input"] = json!("all_unknown");
    }
    if let Some(report) = review {
        view["reconsideration"] = report;
    }
    view["selection"] = serde_json::to_value(selected)?;
    view["correspondence"] =
        context::appraisal_correspondence(db, &part.work, &part.persona, selected)?;
    view["provenance"] = origin;
    Ok(view)
}

fn f64_close(a: f64, b: f64, tol: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= tol
}

pub(super) fn values_close_json(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                x == y
            } else if let (Some(x), Some(y)) = (a.as_u64(), b.as_u64()) {
                x == y
            } else if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
                f64_close(x, y, 1e-9)
            } else {
                a == b
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| values_close_json(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| values_close_json(v, bv)))
        }
        _ => false,
    }
}

fn evaluation_numerics_close(actual: &Evaluation, expected: &Evaluation) -> bool {
    actual.hidden.len() == expected.hidden.len()
        && actual
            .hidden
            .iter()
            .zip(&expected.hidden)
            .all(|(&a, &b)| f64_close(a, b, 1e-9))
        && actual.outputs.len() == expected.outputs.len()
        && expected.outputs.iter().all(|(axis, exp)| {
            actual.outputs.get(axis).is_some_and(|got| {
                f64_close(got.value, exp.value, 1e-9)
                    && f64_close(got.bias, exp.bias, 1e-9)
                    && f64_close(got.direct, exp.direct, 1e-9)
                    && f64_close(got.interaction, exp.interaction, 1e-9)
            })
        })
}

fn load_verified_contextual_evaluation(
    db: &Connection,
    model: &str,
    package: &ModelPackage,
    contract: &FeatureContract,
    digest: &str,
) -> Result<Evaluation> {
    let retained: Evaluation = store::object(db, digest)?;
    if retained.model != model || retained.contract != package.contract {
        return Err(failure(
            "Contextual Tray 1 compass evaluation differs from the active character package",
        ));
    }
    retained.appraisal.validate(contract).map_err(failure)?;
    let expected = package
        .evaluate(contract, &retained.appraisal)
        .map_err(failure)?;
    let expected_digest = crate::persona_model::digest(&expected).map_err(failure)?;
    if !evaluation_numerics_close(&retained, &expected) || expected_digest != digest {
        return Err(failure(
            "Contextual Tray 1 compass evaluation differs from the deterministic forward pass",
        ));
    }
    Ok(retained)
}

fn verify_tray_1_compass(
    db: &Connection,
    snapshot: &Snapshot,
    model: &str,
    package: &ModelPackage,
    contract: &FeatureContract,
    expected_numerical: &str,
    compass: &Value,
) -> Result<(Evaluation, Option<Evaluation>)> {
    if compass["package"].as_str() != Some(model)
        || compass["weight_digest"].as_str() != Some(expected_numerical)
        || compass["epoch"] != json!(snapshot.epoch)
        || !compass["weather"].is_object()
        || !compass["inclinations"].is_object()
    {
        return Err(failure(
            "Supplied Tray 1 compass identity metadata differs from the active owned character package",
        ));
    }

    let expected_wired = package.appraisal_connections(contract).map_err(failure)?;
    if compass["wired_inputs"] != json!(expected_wired) {
        return Err(failure(
            "Supplied Tray 1 compass wired_inputs differs from the active character package",
        ));
    }

    let baseline_eval = package
        .evaluate(contract, &Appraisal::default())
        .map_err(failure)?;
    let weather = &compass["weather"];
    let weather_features = weather["features"]
        .as_object()
        .ok_or_else(|| failure("Supplied Tray 1 compass weather is missing features object"))?;

    let contextual_eval: Option<Evaluation> = match compass["basis"].as_str() {
        Some("contextual") => {
            let digest = weather["reference"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
                .ok_or_else(|| {
                    failure("Contextual Tray 1 compass is missing its retained evaluation reference")
                })?;
            let retained =
                load_verified_contextual_evaluation(db, model, package, contract, digest)?;
            let expected_known: Vec<(&String, f64, &Vec<String>, String)> = retained
                .appraisal
                .features
                .iter()
                .filter_map(|(k, f)| {
                    f.value.map(|v| {
                        (
                            k,
                            v,
                            &f.evidence,
                            crate::persona_model::projection::compact_interpretation(
                                &f.interpretation,
                            ),
                        )
                    })
                })
                .collect();
            if weather_features.len() != expected_known.len() {
                return Err(failure(
                    "Supplied Tray 1 compass weather features differ from the retained contextual appraisal",
                ));
            }
            for (axis_id, raw_val, evidence, expected_interp) in expected_known {
                let Some(entry) = weather_features.get(axis_id) else {
                    return Err(failure(
                        "Supplied Tray 1 compass weather is missing a known appraised feature",
                    ));
                };
                let ok_val = entry["value"]
                    .as_f64()
                    .is_some_and(|v| f64_close(v, round3(raw_val), 1e-9));
                let ok_interp = entry
                    .get("interpretation")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == expected_interp);
                if !ok_val
                    || entry["known"] != json!(true)
                    || entry["evidence"] != json!(evidence)
                    || !ok_interp
                {
                    return Err(failure(
                        "Supplied Tray 1 compass weather feature differs from its retained appraisal",
                    ));
                }
            }
            Some(retained)
        }
        Some("baseline_all_unknown") => {
            if !weather_features.is_empty() {
                return Err(failure(
                    "Baseline Tray 1 compass cannot supply scored contextual weather features",
                ));
            }
            None
        }
        _ => {
            return Err(failure(
                "Supplied Tray 1 compass basis must be 'contextual' or 'baseline_all_unknown'",
            ));
        }
    };
    let active_eval = contextual_eval.as_ref().unwrap_or(&baseline_eval);

    let actual_inclinations = compass["inclinations"]
        .as_object()
        .ok_or_else(|| failure("Supplied Tray 1 compass inclinations must be a JSON object"))?;
    if actual_inclinations.len() != contract.outputs.len() {
        return Err(failure(
            "Supplied Tray 1 compass inclinations axis count differs from the feature contract",
        ));
    }
    for axis in &contract.outputs {
        let Some(entry) = actual_inclinations
            .get(&axis.id)
            .and_then(Value::as_object)
        else {
            return Err(failure(
                "Supplied Tray 1 compass inclinations is missing a contract output axis",
            ));
        };
        let base_val = baseline_eval
            .outputs
            .get(&axis.id)
            .map(|o| clean_zero(o.value))
            .unwrap_or(0.0);
        let now_val = active_eval
            .outputs
            .get(&axis.id)
            .map(|o| clean_zero(o.value))
            .unwrap_or(base_val);
        let expected_now = round3(now_val);
        let expected_base = round3(base_val);
        let expected_delta = round3(expected_now - expected_base);

        let got_now = entry.get("value").and_then(Value::as_f64);
        let got_base = entry.get("baseline").and_then(Value::as_f64);
        let got_delta = entry.get("delta").and_then(Value::as_f64);

        if !got_now.is_some_and(|v| f64_close(v, expected_now, 1e-9))
            || !got_base.is_some_and(|v| f64_close(v, expected_base, 1e-9))
        {
            return Err(failure(
                "Supplied Tray 1 compass inclinations differ from the deterministic forward pass",
            ));
        }
        if expected_delta != 0.0 {
            if !got_delta.is_some_and(|v| f64_close(v, expected_delta, 1e-9)) {
                return Err(failure(
                    "Supplied Tray 1 compass inclination delta differs from the deterministic forward pass",
                ));
            }
        } else if entry.contains_key("delta") {
            return Err(failure(
                "Supplied Tray 1 compass inclination unexpectedly includes a zero delta",
            ));
        }
    }

    // 1. Verify deterministic steering_profile (including top driven_by on contextual shifts).
    let is_contextual = contextual_eval.is_some();
    let expected_profile = crate::persona_model::projection::tray_1_steering_profile(
        package,
        contract,
        &baseline_eval,
        active_eval,
        is_contextual,
    );
    let Some(actual_profile) = compass.get("steering_profile") else {
        return Err(failure(
            "Supplied Tray 1 compass is missing deterministic steering_profile",
        ));
    };
    if !values_close_json(actual_profile, &expected_profile) {
        return Err(failure(
            "Supplied Tray 1 compass steering_profile differs from the deterministic projection",
        ));
    }

    // 1b. Verify weather.appraisal_age_decisions (when supplied) against recorded provenance.
    if let Some(age_val) = weather
        .get("appraisal_age_decisions")
        .filter(|v| !v.is_null())
    {
        if !is_contextual {
            return Err(failure(
                "Baseline Tray 1 compass cannot supply appraisal_age_decisions",
            ));
        }
        let supplied_age = age_val.as_u64().ok_or_else(|| {
            failure("Tray 1 compass weather.appraisal_age_decisions must be a nonnegative integer")
        })?;
        let ctx_ref = weather["reference"]
            .as_str()
            .ok_or_else(|| failure("Contextual Tray 1 compass is missing weather reference"))?;
        let part_rec = store::exact(
            db,
            &format!(
                "participation:{}/{}@{}",
                snapshot.work, snapshot.actor, snapshot.participation_revision
            ),
        )?;
        let turn = part_rec.body["turn"].as_u64().unwrap_or(0);
        let origin = context::appraisal_provenance_through(
            db,
            &snapshot.work,
            &snapshot.actor,
            ctx_ref,
            turn,
            Some(snapshot.observation_through),
        )?
        .ok_or_else(|| {
            failure("Tray 1 compass weather.appraisal_age_decisions lacks matching appraisal provenance")
        })?;
        if origin["accepted_decisions_since"].as_u64() != Some(supplied_age) {
            return Err(failure(
                "Supplied Tray 1 compass weather.appraisal_age_decisions differs from recorded appraisal provenance",
            ));
        }
    }

    // 2. Time-invariant verification of weather.evidence_freshness_warnings (if present):
    // every cited asset handle and axis must genuinely belong to the immutable retained evaluation.
    if let Some(warnings_val) = weather
        .get("evidence_freshness_warnings")
        .filter(|v| !v.is_null())
    {
        let warnings = warnings_val
            .as_array()
            .filter(|arr| !arr.is_empty())
            .ok_or_else(|| {
                failure("Supplied Tray 1 compass weather.evidence_freshness_warnings must be a non-empty array")
            })?;
        let loaded_retained: Option<Evaluation> = if is_contextual {
            None
        } else {
            let digest = weather["reference"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
                .ok_or_else(|| {
                    failure("Tray 1 compass weather.evidence_freshness_warnings requires a retained evaluation reference")
                })?;
            Some(store::object(db, digest)?)
        };
        let retained_for_warnings: &Evaluation = loaded_retained.as_ref().unwrap_or(active_eval);
        if retained_for_warnings.contract != package.contract {
            return Err(failure(
                "Tray 1 compass weather.evidence_freshness_warnings evaluation differs from the active feature contract",
            ));
        }
        for entry in warnings {
            let cited = entry["cited"].as_str().unwrap_or_default();
            let asset_id = entry["asset_id"].as_str().unwrap_or_default();
            let cited_rev = entry["cited_revision"].as_i64().ok_or_else(|| {
                failure("Tray 1 compass evidence_freshness_warnings entry is missing cited_revision")
            })?;
            let axes = entry["axes"]
                .as_array()
                .filter(|arr| !arr.is_empty())
                .ok_or_else(|| {
                    failure("Tray 1 compass evidence_freshness_warnings entry must list non-empty axes")
                })?;
            if asset_id.is_empty() || cited != format!("asset:{asset_id}@{cited_rev}") {
                return Err(failure(
                    "Tray 1 compass evidence_freshness_warnings entry has malformed asset handle",
                ));
            }
            let latest_present = entry
                .get("latest_revision")
                .is_some_and(|v| !v.is_null())
                || entry
                    .get("current_revision")
                    .is_some_and(|v| !v.is_null());
            let has_newer_revision = if latest_present {
                let latest = entry
                    .get("latest_revision")
                    .and_then(Value::as_i64)
                    .filter(|&r| r > cited_rev)
                    .ok_or_else(|| {
                        failure("Tray 1 compass evidence_freshness_warnings entry has invalid latest_revision")
                    })?;
                let expected_current = format!("asset:{asset_id}@{latest}");
                if entry.get("current_revision").and_then(Value::as_str)
                    != Some(expected_current.as_str())
                {
                    return Err(failure(
                        "Tray 1 compass evidence_freshness_warnings entry has mismatched current_revision",
                    ));
                }
                true
            } else {
                false
            };
            let warnings_present = entry
                .get("active_warnings")
                .is_some_and(|v| !v.is_null())
                || entry
                    .get("active_warning_count")
                    .is_some_and(|v| !v.is_null());
            let has_active_warnings = if warnings_present {
                let arr = entry
                    .get("active_warnings")
                    .and_then(Value::as_array)
                    .filter(|arr| !arr.is_empty())
                    .ok_or_else(|| {
                        failure("Tray 1 compass evidence_freshness_warnings entry has invalid active_warnings")
                    })?;
                if entry.get("active_warning_count").and_then(Value::as_u64)
                    != Some(arr.len() as u64)
                {
                    return Err(failure(
                        "Tray 1 compass evidence_freshness_warnings entry has mismatched active_warning_count",
                    ));
                }
                true
            } else {
                false
            };
            if !has_newer_revision && !has_active_warnings {
                return Err(failure(
                    "Tray 1 compass evidence_freshness_warnings entry lacks a newer revision or active warning",
                ));
            }
            for axis_val in axes {
                let axis = axis_val.as_str().ok_or_else(|| {
                    failure("Tray 1 compass evidence_freshness_warnings axes must be strings")
                })?;
                let cited_on_axis = retained_for_warnings
                    .appraisal
                    .features
                    .get(axis)
                    .is_some_and(|f| f.evidence.iter().any(|h| h == cited));
                if !cited_on_axis {
                    return Err(failure(
                        "Tray 1 compass evidence_freshness_warnings cites an asset not present on that retained appraisal axis",
                    ));
                }
            }
        }
    }
    Ok((baseline_eval, contextual_eval))
}

struct VerifiedCharacter {
    package: ModelPackage,
    numerical: String,
    baseline_eval: Evaluation,
    contextual_eval: Option<Evaluation>,
}

fn verify_input_inner(
    db: &Connection,
    snapshot: &Snapshot,
    call: &str,
    attempt: &Value,
) -> Result<Option<VerifiedCharacter>> {
    let audit = &attempt["audit"];
    let prompt = context::prompt(db, snapshot)?;
    if snapshot.invocation != call
        || attempt["response_completed"] != true
        || audit["invocation_id"] != call
        || audit["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes())
    {
        return Err(failure(
            "Completed provider call does not match its retained input",
        ));
    }
    let data = &snapshot.data;
    let verified = if let Some(model) = &snapshot.model {
        let package = super::character_paths::package(db, model, &snapshot.actor)?;
        let contract = FeatureContract::standard_ref();
        let expected_numerical = package.numerical_digest(contract).map_err(failure)?;
        if !data["initial_seed"].is_null() {
            return Err(failure(
                "Active character input cannot supply retired initial_seed prose",
            ));
        }
        let compass = tray::compass(data).ok_or_else(|| {
            failure("Active character input is missing canonical Tray 1 compass")
        })?;
        let (baseline_eval, contextual_eval) = verify_tray_1_compass(
            db,
            snapshot,
            model,
            &package,
            contract,
            &expected_numerical,
            compass,
        )?;
        Some(VerifiedCharacter {
            package,
            numerical: expected_numerical,
            baseline_eval,
            contextual_eval,
        })
    } else if tray::compass(data).is_some() {
        return Err(failure(
            "Pending character input cannot supply canonical Tray 1 compass",
        ));
    } else {
        None
    };

    let images: Vec<_> = context::image_inputs(db, snapshot)?
        .iter()
        .map(crate::provider::ImageInput::audit)
        .collect();
    let supplied = audit
        .get("image_inputs")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if supplied != json!(images) {
        return Err(failure(
            "Completed provider image inputs differ from the retained ordered images",
        ));
    }
    Ok(verified)
}

pub(super) fn verify_input(
    db: &Connection,
    snapshot: &Snapshot,
    call: &str,
    attempt: &Value,
) -> Result<()> {
    verify_input_inner(db, snapshot, call, attempt).map(|_| ())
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
    let Some(verified) = verify_input_inner(db, &snapshot, call, &attempt)? else {
        return Ok(None);
    };
    Ok(Some(supply_body_from_verified(
        db, &snapshot, &source, receipt, response, &attempt, verified,
    )?))
}

/// Build the rich `character_use` receipt body from a verified snapshot, using
/// `projection::character_state_with_history` so Studio Character Lab / VAD /
/// Radar views remain 100% rich even when the live prompt uses lean Tray 1 compass.
pub(super) fn supply_body_with_db(
    db: &Connection,
    snapshot: &Snapshot,
    source: &str,
    receipt: &str,
    response: &str,
    attempt: &Value,
) -> Result<Value> {
    let compass = tray::compass(&snapshot.data).ok_or_else(|| {
        failure("Active character receipt requires canonical Tray 1 compass")
    })?;
    let model = snapshot
        .model
        .as_deref()
        .ok_or_else(|| failure("Active character receipt requires a model digest"))?;
    let package = super::character_paths::package(db, model, &snapshot.actor)?;
    let contract = FeatureContract::standard_ref();
    let numerical = package.numerical_digest(contract).map_err(failure)?;
    let baseline_eval = package
        .evaluate(contract, &Appraisal::default())
        .map_err(failure)?;
    let contextual_eval = if compass["basis"].as_str() == Some("contextual") {
        let weather_ref = compass["weather"]["reference"]
            .as_str()
            .ok_or_else(|| failure("Contextual compass missing weather reference"))?;
        let digest = weather_ref
            .strip_prefix("object:")
            .ok_or_else(|| failure("Invalid contextual weather reference"))?;
        Some(load_verified_contextual_evaluation(
            db, model, &package, contract, digest,
        )?)
    } else {
        None
    };
    supply_body_from_verified(
        db,
        snapshot,
        source,
        receipt,
        response,
        attempt,
        VerifiedCharacter {
            package,
            numerical,
            baseline_eval,
            contextual_eval,
        },
    )
}

fn supply_body_from_verified(
    db: &Connection,
    snapshot: &Snapshot,
    source: &str,
    receipt: &str,
    response: &str,
    attempt: &Value,
    verified: VerifiedCharacter,
) -> Result<Value> {
    let data = &snapshot.data;
    let compass = tray::compass(data).ok_or_else(|| {
        failure("Active character receipt requires canonical Tray 1 compass")
    })?;
    let model = snapshot
        .model
        .as_deref()
        .ok_or_else(|| failure("Active character receipt requires a model digest"))?;
    let VerifiedCharacter {
        package,
        numerical,
        baseline_eval,
        contextual_eval,
    } = verified;
    let contract = FeatureContract::standard_ref();
    let canonical_baseline_digest =
        crate::persona_model::digest(&baseline_eval).map_err(failure)?;
    let baseline_persisted: bool = {
        let mut stmt =
            db.prepare_cached("SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)")?;
        stmt.query_row([&canonical_baseline_digest], |r| r.get(0))?
    };
    let baseline_digest = if baseline_persisted {
        canonical_baseline_digest
    } else {
        let query_only: i64 = db
            .query_row("PRAGMA query_only", [], |r| r.get(0))
            .unwrap_or(0);
        if query_only != 0 {
            canonical_baseline_digest
        } else {
            match store::put(db, &baseline_eval) {
                Ok(stored) => {
                    if stored != canonical_baseline_digest {
                        return Err(failure(
                            "Persisted baseline evaluation digest differs from canonical evaluation digest",
                        ));
                    }
                    stored
                }
                Err(err)
                    if err.downcast_ref::<rusqlite::Error>().is_some_and(|sql_err| {
                        matches!(
                            sql_err,
                            rusqlite::Error::SqliteFailure(inner, _)
                                if inner.code == rusqlite::ErrorCode::ReadOnly
                        )
                    }) =>
                {
                    canonical_baseline_digest
                }
                Err(err) => return Err(err),
            }
        }
    };
    let baseline_ref = format!("object:{baseline_digest}");
    let baseline_view = json!({
        "reference": baseline_ref,
        "model": model,
        "contract": package.contract,
        "appraisal": baseline_eval.appraisal,
        "outputs": baseline_eval.inclinations(),
        "full_forward_trace": baseline_ref
    });

    let contextual_view = if let Some(eval) = contextual_eval.as_ref() {
        let weather_ref = compass["weather"]["reference"]
            .as_str()
            .ok_or_else(|| failure("Contextual compass missing weather reference"))?;
        json!({
            "reference": weather_ref,
            "model": eval.model,
            "contract": eval.contract,
            "appraisal": eval.appraisal,
            "outputs": eval.inclinations(),
            "full_forward_trace": weather_ref
        })
    } else if matches!(
        compass["weather"]["status"].as_str(),
        Some("refresh_appraisal" | "reconsideration_due")
    ) {
        json!({
            "reference": compass["weather"]["reference"],
            "changed_dependencies": compass["weather"]["changed_dependencies"],
            "status": compass["weather"]["status"],
            "outputs_supplied": false
        })
    } else {
        Value::Null
    };

    let active_eval = contextual_eval.as_ref().unwrap_or(&baseline_eval);
    let appraisal_age = compass["weather"]["appraisal_age_decisions"].as_u64();
    let character_state = crate::persona_model::projection::character_state_with_history(
        &package,
        contract,
        active_eval,
        &baseline_eval,
        contextual_eval.is_some(),
        None,
        appraisal_age,
    )
    .map_err(failure)?;

    let audit = &attempt["audit"];
    Ok(json!({
        "invocation": snapshot.invocation,
        "owner": snapshot.actor,
        "work": snapshot.work,
        "epoch": snapshot.epoch,
        "package": snapshot.model,
        "numerical": numerical,
        "contract": package.contract,
        "configuration": format!("persona:{}@{}", snapshot.actor, snapshot.persona_revision),
        "baseline": baseline_view,
        "contextual": contextual_view,
        "compass": compass,
        "character_state": character_state,
        "provider_model": attempt["reported_model"],
        "reasoning_effort": attempt["reported_effort"],
        "prompt_sha256": audit["prompt_sha256"],
        "wire_sha256": audit["request_sha256"],
        "image_inputs": snapshot.image_blobs,
        "provider_image_audit": audit.get("image_inputs").cloned().unwrap_or_else(|| json!([])),
        "snapshot": format!("object:{source}"),
        "provider_receipt": format!("object:{receipt}"),
        "response": format!("object:{response}"),
        "observation": "supplied"
    }))
}

fn baseline_views_match(actual: &Value, expected: &Value) -> bool {
    let (Some(a), Some(e)) = (actual.as_object(), expected.as_object()) else {
        return values_close_json(actual, expected);
    };
    if a.len() != e.len() || !a.keys().all(|k| e.contains_key(k)) {
        return false;
    }
    if a.get("model") != e.get("model") || a.get("contract") != e.get("contract") {
        return false;
    }
    let (Some(a_appraisal), Some(e_appraisal), Some(a_outputs), Some(e_outputs)) = (
        a.get("appraisal"),
        e.get("appraisal"),
        a.get("outputs"),
        e.get("outputs"),
    ) else {
        return false;
    };
    if !values_close_json(a_appraisal, e_appraisal) || !values_close_json(a_outputs, e_outputs) {
        return false;
    }
    let a_ref = a.get("reference").and_then(Value::as_str);
    let a_trace = a.get("full_forward_trace").and_then(Value::as_str);
    let e_ref = e.get("reference").and_then(Value::as_str);
    let e_trace = e.get("full_forward_trace").and_then(Value::as_str);
    if a_ref != a_trace || e_ref != e_trace {
        return false;
    }
    if a_ref == e_ref {
        return true;
    }
    // Permit a differing baseline object digest ONLY when outputs drifted within 1e-9
    // (e.g. cross-platform 1-ULP tanh drift) while still carrying an object: handle.
    a_outputs != e_outputs
        && a_ref.is_some_and(|r| r.strip_prefix("object:").is_some_and(|d| !d.is_empty()))
}

/// A use is written once, on provider return. Its library head is not the
/// authority for an older input. Only link the original first edition if the
/// writer, identity, and immutable causal/numerical claims match that call
/// (tolerating regenerated `character_state` UI prose and 1e-9 float drift).
pub(super) fn original_use(db: &Connection, call: &str, supplied: &Value) -> Result<Option<String>> {
    let original = db
        .query_row(
            "SELECT digest,invocation FROM versions WHERE kind='character_use' AND id=?1 AND revision=1",
            [call],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((digest, writer)) = original else {
        return Ok(None);
    };
    let body: Value = store::object(db, &digest)?;
    let expected = supplied
        .as_object()
        .ok_or_else(|| failure("Missing verified character input"))?;
    let matches = writer.as_deref() == Some(call)
        && body.as_object().is_some_and(|actual| {
            if !actual.keys().all(|k| expected.contains_key(k)) {
                return false;
            }
            if !actual.get("character_state").is_none_or(Value::is_object) {
                return false;
            }
            const EXACT_FIELDS: &[&str] = &[
                "invocation",
                "owner",
                "work",
                "epoch",
                "package",
                "numerical",
                "contract",
                "configuration",
                "provider_model",
                "reasoning_effort",
                "prompt_sha256",
                "wire_sha256",
                "image_inputs",
                "provider_image_audit",
                "snapshot",
                "provider_receipt",
                "response",
                "observation",
            ];
            for &key in EXACT_FIELDS {
                if actual.get(key) != expected.get(key) {
                    return false;
                }
            }
            let compass_ok = matches!(
                (actual.get("compass"), expected.get("compass")),
                (Some(a), Some(e)) if values_close_json(a, e)
            );
            let baseline_ok = matches!(
                (actual.get("baseline"), expected.get("baseline")),
                (Some(a), Some(e)) if baseline_views_match(a, e)
            );
            let contextual_ok = matches!(
                (actual.get("contextual"), expected.get("contextual")),
                (Some(a), Some(e)) if values_close_json(a, e)
            );
            compass_ok && baseline_ok && contextual_ok
        });
    if !matches {
        return Err(failure(
            "The original character-use record differs from the completed input or its writer",
        ));
    }
    Ok(Some(format!("character_use:{call}@1")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::{
        Judgment, MaintenanceSlot, NextContext, WorkJudgment,
    };
    use crate::persona_model::{FeatureValue, Parameter, Tensor};

    fn test_provider_json() -> Value {
        let mode = crate::provider::AccessMode::PlatformApiKey;
        json!({
            "mode": mode,
            "model": "gpt-5",
            "effort": "medium",
            "credentials": {
                "kind": "api_key",
                "key_env": {"env": "OPENAI_API_KEY"},
                "account_env": {"env": "OPENAI_API_KEY"},
            },
            "evidence": {
                "mode": mode,
                "model": "gpt-5",
                "efforts": ["medium"],
                "account_env": {"env": "OPENAI_API_KEY"},
                "account_sha256": "0".repeat(64),
                "transport_profile": mode.profile(),
            },
        })
    }

    fn test_persona(id: &str, model: Option<&str>) -> Persona {
        serde_json::from_value(json!({
            "id": id,
            "label": id,
            "seed": "Careful methodical persona",
            "seed_author": "operator",
            "origin": {"kind": "fresh_seed"},
            "model": model,
            "epoch": 1,
            "lifecycle": "active",
            "provider": test_provider_json(),
        }))
        .expect("valid test persona")
    }

    fn test_participation(persona: &str, work: &str, turn: u64) -> Participation {
        Participation {
            persona: persona.to_owned(),
            work: work.to_owned(),
            accepted: true,
            declined: false,
            departure: None,
            closed_by_activity: None,
            continuation: Continuation::Ready {
                purpose: "continue".to_owned(),
            },
            peer_request_cursors: BTreeMap::new(),
            peer_publication_bases: BTreeMap::new(),
            pending_resume: None,
            cursor: 0,
            turn,
            context: Vec::new(),
            tools: Vec::new(),
            last_judgment: None,
            last_evaluation: None,
            appraisal_use: None,
        }
    }

    fn test_snapshot(
        invocation: &str,
        actor: &str,
        work: &str,
        model: Option<String>,
        data: Value,
    ) -> Snapshot {
        Snapshot {
            contract_object: "0".repeat(64),
            invocation: invocation.to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: work.to_owned(),
            actor: actor.to_owned(),
            epoch: 1,
            model,
            cursor: 0,
            observation_through: 0,
            work_delivery_head: None,
            data,
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        }
    }

    fn sample_package(actor: &str) -> (FeatureContract, ModelPackage) {
        let contract = FeatureContract::standard();
        let uncertainty_col = contract
            .inputs
            .iter()
            .position(|a| a.id == "uncertainty")
            .unwrap()
            * 2;
        let verification_row = contract
            .outputs
            .iter()
            .position(|a| a.id == "verification")
            .unwrap();
        let mut pkg = ModelPackage {
            version: 1,
            persona: actor.to_owned(),
            contract: contract.digest().unwrap(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![
                Parameter {
                    tensor: Tensor::Bias,
                    row: verification_row,
                    column: 0,
                    value: 0.25,
                },
                Parameter {
                    tensor: Tensor::Direct,
                    row: verification_row,
                    column: uncertainty_col,
                    value: 0.8,
                },
            ],
            intent: "verification reacts to uncertainty".to_owned(),
            evidence: Vec::new(),
        };
        pkg.canonicalize();
        (contract, pkg)
    }

    fn sample_appraisal() -> Appraisal {
        let mut features = BTreeMap::new();
        features.insert(
            "uncertainty".to_owned(),
            FeatureValue {
                value: Some(0.75),
                evidence: vec!["experience:event-1@1".to_owned()],
                interpretation: "Unverified premise requires verification.".to_owned(),
            },
        );
        Appraisal {
            features,
            reconsideration: None,
        }
    }

    fn test_decision(invocation: &str, appraisal: AppraisalChoice) -> DecisionV5 {
        DecisionV5 {
            version: 5,
            invocation: invocation.to_owned(),
            work: WorkJudgment {
                status: Judgment::Ongoing,
                reason: "advancing".to_owned(),
                evidence: Vec::new(),
                remaining: vec!["finish".to_owned()],
            },
            operations: Vec::new(),
            maintenance: MaintenanceSlot::NoChange { reason: None },
            next_model: NextModel::Preserve,
            next_context: NextContext {
                appraisal,
                references: Vec::new(),
                tools: Vec::new(),
                working_note: String::new(),
                reason: None,
            },
            continuation: Continuation::Ready {
                purpose: "continue".to_owned(),
            },
            reply: None,
            reply_to: None,
        }
    }

    #[test]
    fn verify_tray_1_compass_detects_tampered_contextual_forward_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (contract, pkg) = sample_package("alice");
        let model_digest = pkg.digest().unwrap();
        let num_digest = pkg.numerical_digest(&contract).unwrap();
        let base_eval = pkg.evaluate(&contract, &Appraisal::default()).unwrap();
        let valid_ctx = pkg.evaluate(&contract, &sample_appraisal()).unwrap();

        let store = store::Store::create(dir.path(), |tx| {
            store::put(tx, &pkg)?;
            Ok(())
        })
        .expect("store");
        let valid_ctx_digest = store::put(&store.db, &valid_ctx).expect("put valid ctx");
        let valid_ref = format!("object:{valid_ctx_digest}");

        let valid_compass = crate::persona_model::projection::tray_1_compass(
            &pkg,
            &contract,
            1,
            &base_eval,
            Some(&valid_ctx),
            "current",
            &[],
            Some(&valid_ref),
            Some(1_700_000_000),
        );
        let snap = test_snapshot(
            "call-1",
            "alice",
            "w1",
            Some(model_digest.clone()),
            json!({"tray_1_compass": valid_compass.clone()}),
        );
        verify_tray_1_compass(
            &store.db,
            &snap,
            &model_digest,
            &pkg,
            &contract,
            &num_digest,
            &valid_compass,
        )
        .expect("legitimate contextual compass must verify");

        // Tamper with stored Evaluation outputs and store under its forged SHA-256 digest.
        let mut tampered_ctx = valid_ctx.clone();
        tampered_ctx
            .outputs
            .get_mut("verification")
            .unwrap()
            .value = -0.95;
        let forged_digest = store::put(&store.db, &tampered_ctx).expect("put forged ctx");
        let forged_ref = format!("object:{forged_digest}");
        let forged_compass = crate::persona_model::projection::tray_1_compass(
            &pkg,
            &contract,
            1,
            &base_eval,
            Some(&tampered_ctx),
            "current",
            &[],
            Some(&forged_ref),
            Some(1_700_000_000),
        );
        let forged_snap = test_snapshot(
            "call-2",
            "alice",
            "w1",
            Some(model_digest.clone()),
            json!({"tray_1_compass": forged_compass.clone()}),
        );
        let err = verify_tray_1_compass(
            &store.db,
            &forged_snap,
            &model_digest,
            &pkg,
            &contract,
            &num_digest,
            &forged_compass,
        )
        .expect_err("tampered contextual evaluation outputs must be rejected");
        assert!(
            err.to_string().contains("deterministic forward pass"),
            "unexpected error: {err}"
        );

        // Tamper with interpretation prose in tray_1_compass -> must also be rejected.
        let mut tampered_interp = valid_compass;
        tampered_interp["weather"]["features"]["uncertainty"]["interpretation"] =
            json!("fabricated interpretation");
        assert!(verify_tray_1_compass(
            &store.db,
            &snap,
            &model_digest,
            &pkg,
            &contract,
            &num_digest,
            &tampered_interp,
        )
        .is_err());

        // Baseline compass cannot carry fabricated appraisal_age_decisions.
        let mut baseline_compass = crate::persona_model::projection::tray_1_compass(
            &pkg,
            &contract,
            1,
            &base_eval,
            None,
            "baseline_all_unknown",
            &[],
            None,
            None,
        );
        baseline_compass["weather"]["appraisal_age_decisions"] = json!(1);
        let base_snap = test_snapshot(
            "call-3",
            "alice",
            "w1",
            Some(model_digest.clone()),
            json!({"tray_1_compass": baseline_compass.clone()}),
        );
        assert!(verify_tray_1_compass(
            &store.db,
            &base_snap,
            &model_digest,
            &pkg,
            &contract,
            &num_digest,
            &baseline_compass,
        )
        .is_err());
    }

    #[test]
    fn original_use_tolerates_regenerated_prose_and_one_ulp_float_drift_while_rejecting_tampering()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let (contract, pkg) = sample_package("alice");
        let model_digest = pkg.digest().unwrap();
        let num_digest = pkg.numerical_digest(&contract).unwrap();
        let base_eval = pkg.evaluate(&contract, &Appraisal::default()).unwrap();
        let ctx_eval = pkg.evaluate(&contract, &sample_appraisal()).unwrap();
        let base_digest = crate::persona_model::digest(&base_eval).unwrap();
        let ctx_digest = crate::persona_model::digest(&ctx_eval).unwrap();

        let expected = json!({
            "invocation": "call-42",
            "owner": "alice",
            "work": "w1",
            "epoch": 1,
            "package": model_digest,
            "numerical": num_digest,
            "contract": pkg.contract,
            "configuration": "persona:alice@1",
            "baseline": {
                "reference": format!("object:{base_digest}"),
                "model": model_digest,
                "contract": pkg.contract,
                "appraisal": base_eval.appraisal,
                "outputs": base_eval.inclinations(),
                "full_forward_trace": format!("object:{base_digest}"),
            },
            "contextual": {
                "reference": format!("object:{ctx_digest}"),
                "model": ctx_eval.model,
                "contract": ctx_eval.contract,
                "appraisal": ctx_eval.appraisal,
                "outputs": ctx_eval.inclinations(),
                "full_forward_trace": format!("object:{ctx_digest}"),
            },
            "compass": {"basis": "contextual", "epoch": 1},
            "character_state": {
                "basis": "contextual",
                "summary": "New summary wording after projection upgrade."
            },
            "provider_model": "gpt-5",
            "reasoning_effort": "medium",
            "prompt_sha256": "a".repeat(64),
            "wire_sha256": "b".repeat(64),
            "image_inputs": [],
            "provider_image_audit": [],
            "snapshot": format!("object:{}", "c".repeat(64)),
            "provider_receipt": format!("object:{}", "d".repeat(64)),
            "response": format!("object:{}", "e".repeat(64)),
            "observation": "supplied",
        });

        // Simulate a historical character_use@1 written with older UI prose and a 1-ULP float drift.
        let mut stored = expected.clone();
        stored["character_state"] = json!({
            "basis": "contextual",
            "summary": "Legacy summary prose from older binary.",
            "legacy_extra_ui_note": "ignored"
        });
        let base_verif = stored["baseline"]["outputs"]["verification"].as_f64().unwrap();
        stored["baseline"]["outputs"]["verification"] = json!(base_verif + 1e-12);
        stored["baseline"]["reference"] = json!(format!("object:{}", "f".repeat(64)));
        stored["baseline"]["full_forward_trace"] = json!(format!("object:{}", "f".repeat(64)));
        let ctx_verif = stored["contextual"]["outputs"]["verification"].as_f64().unwrap();
        stored["contextual"]["outputs"]["verification"] = json!(ctx_verif - 1e-12);

        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "character_use", "call-42", 0, &stored, Some("call-42"))?;
            Ok(())
        })
        .expect("store");

        let linked = original_use(&store.db, "call-42", &expected)
            .expect("prose and 1-ULP float drift must be tolerated");
        assert_eq!(linked.as_deref(), Some("character_use:call-42@1"));

        // Large numerical tampering (> 1e-9) MUST fail!
        let mut tampered_expected = expected.clone();
        tampered_expected["contextual"]["outputs"]["verification"] = json!(ctx_verif + 0.01);
        assert!(
            original_use(&store.db, "call-42", &tampered_expected).is_err(),
            "output drift > 1e-9 must be rejected"
        );

        // Tampered immutable package digest MUST fail!
        let mut tampered_pkg = expected;
        tampered_pkg["package"] = json!("9".repeat(64));
        assert!(
            original_use(&store.db, "call-42", &tampered_pkg).is_err(),
            "mismatched package digest must be rejected"
        );
    }

    #[test]
    fn keep_preserves_unconsumed_refresh_across_context_recovery_and_evaluate_rejected_in_recovery()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let (contract, pkg) = sample_package("alice");
        let model_digest = pkg.digest().unwrap();
        let refresh_eval = pkg.evaluate(&contract, &sample_appraisal()).unwrap();
        let refresh_eval_digest = crate::persona_model::digest(&refresh_eval).unwrap();
        let refresh_eval_ref = format!("object:{refresh_eval_digest}");

        let store = store::Store::create(dir.path(), |tx| {
            store::put(tx, &pkg)?;
            store::put(tx, &refresh_eval)?;
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "kind": "task", "original_need": "test", "requester": "operator", "phase": "open"}),
                None,
            )?;
            let snap_turn1 = test_snapshot("call-refresh", "alice", "w1", Some(model_digest.clone()), json!({}));
            let snap_digest = store::put(tx, &snap_turn1)?;
            let resp_digest = store::put(tx, &json!({"ok": true}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated) VALUES(?1,?2,?3,'accepted',?4,?5,NULL,100,100)",
                params!["call-refresh", "w1", "alice", snap_digest, resp_digest],
            )?;
            let mut part_after_refresh = test_participation("alice", "w1", 1);
            part_after_refresh.last_evaluation = Some(refresh_eval_ref.clone());
            part_after_refresh.appraisal_use = Some(AppraisalUse {
                evaluation: refresh_eval_ref.clone(),
                model: model_digest.clone(),
                work_version: "work:w1@1".to_owned(),
                decision: "call-refresh".to_owned(),
                reason: "breaking news refresh".to_owned(),
                route_dependencies: Vec::new(),
            });
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &part_after_refresh,
                Some("call-refresh"),
            )?;
            let result_digest = store::put(
                tx,
                &json!({"evaluation": refresh_eval_ref, "available_for_next_decision": true}),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "appraisal_selected",
                &json!({
                    "method": "refresh",
                    "choice": "refresh",
                    "result": format!("object:{result_digest}"),
                    "reason": "breaking news refresh",
                }),
                Some("call-refresh"),
            )?;
            Ok(())
        })
        .expect("store");

        let persona = test_persona("alice", Some(&model_digest));
        let mut part = test_participation("alice", "w1", 1);
        part.last_evaluation = Some(refresh_eval_ref.clone());
        part.appraisal_use = Some(AppraisalUse {
            evaluation: refresh_eval_ref.clone(),
            model: model_digest.clone(),
            work_version: "work:w1@1".to_owned(),
            decision: "call-refresh".to_owned(),
            reason: "breaking news refresh".to_owned(),
            route_dependencies: Vec::new(),
        });

        // Context recovery turn: context.rs withholds outputs and sets status="refresh_appraisal".
        let recovery_snap = test_snapshot(
            "call-recovery",
            "alice",
            "w1",
            Some(model_digest.clone()),
            json!({
                "work": {"reference": "work:w1@1"},
                "tray_1_compass": {
                    "basis": "baseline_all_unknown",
                    "weather": {
                        "status": "refresh_appraisal",
                        "reference": refresh_eval_ref,
                        "changed_dependencies": [],
                        "features": {}
                    }
                },
                "tray_4_receipt": {
                    "context_recovery": {"reason": "provider_input_capacity"}
                }
            }),
        );

        let keep_decision = test_decision("call-recovery", AppraisalChoice::Keep);
        let preserved = select_appraisal(&store.db, &recovery_snap, &persona, &mut part, &keep_decision)
            .expect("Keep during recovery must succeed")
            .expect("unconsumed Refresh appraisal must be preserved across recovery Keep");
        assert_eq!(preserved.evaluation, refresh_eval_ref);
        assert_eq!(preserved.decision, "call-refresh");
        assert_eq!(part.last_evaluation.as_deref(), Some(refresh_eval_ref.as_str()));

        // AppraisalChoice::Evaluate during context_recovery must be rejected (matching Refresh).
        let eval_decision = test_decision(
            "call-recovery",
            AppraisalChoice::Evaluate {
                appraisal: sample_appraisal(),
                reason: "trying to evaluate in recovery".to_owned(),
            },
        );
        let err = select_appraisal(&store.db, &recovery_snap, &persona, &mut part, &eval_decision)
            .expect_err("Evaluate during context_recovery must be rejected");
        assert!(
            err.to_string().contains("context recovery"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reconsideration_handles_aliases_missing_origin_and_skips_when_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (contract, pkg) = sample_package("alice");
        let model_digest = pkg.digest().unwrap();

        let mut appraisal_with_alias = sample_appraisal();
        appraisal_with_alias.reconsideration = Some(AppraisalReconsideration {
            condition: "reconsider when peer messages me".to_owned(),
            at_unix: None,
            event_kind: Some("peer_message".to_owned()),
        });
        let eval_alias = pkg.evaluate(&contract, &appraisal_with_alias).unwrap();
        let eval_alias_digest = crate::persona_model::digest(&eval_alias).unwrap();
        let eval_alias_ref = format!("object:{eval_alias_digest}");

        let store = store::Store::create(dir.path(), |tx| {
            store::put(tx, &pkg)?;
            store::put(tx, &eval_alias)?;
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "kind": "task", "original_need": "test", "requester": "operator", "phase": "open"}),
                None,
            )?;
            // Invitation + acceptance for alice so broadcast rules also work.
            store::event(tx, "w1", "operator", "alice", "invitation", &json!({}), None)?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                None,
            )?;
            // Peer message arrives as canonical kind "message" directed to alice.
            store::event(
                tx,
                "w1",
                "bob",
                "alice",
                "message",
                &json!({"text": "new evidence arrived"}),
                Some("call-bob-1"),
            )?;
            // Package review targeting alice's delivery arrives as broadcast "package_review".
            store::write(
                tx,
                "delivery",
                "d1",
                0,
                &json!({"owner": "alice", "work": "w1", "artifacts": []}),
                Some("call-alice-0"),
            )?;
            store::write(
                tx,
                "package_review",
                "r1",
                0,
                &json!({"subject": {"delivery": "delivery:d1@1", "members": {}}}),
                Some("call-bob-2"),
            )?;
            store::event(
                tx,
                "w1",
                "bob",
                "*",
                "package_review",
                &json!({"reference": "package_review:r1@1"}),
                Some("call-bob-2"),
            )?;
            Ok(())
        })
        .expect("store");

        let mut part = test_participation("alice", "w1", 2);
        part.last_evaluation = Some(eval_alias_ref.clone());
        part.appraisal_use = Some(AppraisalUse {
            evaluation: eval_alias_ref,
            model: model_digest.clone(),
            work_version: "work:w1@1".to_owned(),
            decision: "call-origin".to_owned(),
            reason: "initial appraisal".to_owned(),
            route_dependencies: Vec::new(),
        });

        let origin = json!({
            "invocation": "call-origin",
            "input_through_event": 2,
        });

        // 1. "peer_message" alias matches canonical "message" event.
        let peer_choice = AppraisalReconsideration {
            condition: "peer reply".to_owned(),
            at_unix: None,
            event_kind: Some("peer_message".to_owned()),
        };
        let report_peer =
            reconsideration(&store.db, &part, &peer_choice, &origin, 1_700_000_000).unwrap();
        assert_eq!(report_peer["due"], json!(true));
        assert_eq!(report_peer["matched_event"]["kind"], json!("message"));

        // 2. "result_review" alias matches broadcast "package_review" targeting alice's delivery.
        let review_choice = AppraisalReconsideration {
            condition: "review of my delivery".to_owned(),
            at_unix: None,
            event_kind: Some("result_review".to_owned()),
        };
        let report_review =
            reconsideration(&store.db, &part, &review_choice, &origin, 1_700_000_000).unwrap();
        assert_eq!(report_review["due"], json!(true));
        assert_eq!(report_review["matched_event"]["kind"], json!("package_review"));

        // 3. Missing origin (Value::Null) must NOT crash reconsideration().
        let report_null_origin =
            reconsideration(&store.db, &part, &peer_choice, &Value::Null, 1_700_000_000)
                .expect("origin.is_null() must not crash reconsideration");
        assert_eq!(report_null_origin["origin_missing"], json!(true));
        assert_eq!(report_null_origin["due"], json!(true));

        // 4. Stale model/work in contextual() skips reconsideration() cleanly even with no provenance.
        //    (Also requires an accepted invocation row for appraisal_correspondence.)
        let snap_origin = test_snapshot("call-origin", "alice", "w1", Some(model_digest.clone()), json!({}));
        let snap_digest = store::put(&store.db, &snap_origin).unwrap();
        store.db
            .execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated) VALUES('call-origin','w1','alice','accepted',?1,NULL,NULL,100,100)",
                params![snap_digest],
            )
            .unwrap();
        let work_ref = Reference {
            kind: "work".to_owned(),
            id: "w1".to_owned(),
            revision: 2, // newer than selected.work_version ("work:w1@1") -> stale!
            digest: "0".repeat(64),
        };
        let ctx_view = contextual(&store.db, &part, &work_ref, Some(&model_digest), 1_700_000_000)
            .expect("stale contextual appraisal must skip reconsideration without crashing");
        assert_eq!(ctx_view["status"], json!("refresh_appraisal"));
        assert!(ctx_view.get("reconsideration").is_none());
    }
}
