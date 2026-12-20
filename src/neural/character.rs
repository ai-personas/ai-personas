//! Bind the numerical state and canonical Tray 1 compass projection to one decision.
use super::{
    context::{self, Snapshot},
    failure,
    protocol::{
        AppraisalChoice, AppraisalUse, Continuation, DecisionV4, NextModel, Participation, Persona,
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
    decision: &DecisionV4,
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

            if !stale_weather && supplied_contextual {
                if let Some(existing) = &part.appraisal_use {
                    if existing.model == active_model
                        && existing.work_version == work_version
                        && part.last_evaluation.as_deref() == Some(existing.evaluation.as_str())
                        && supplied_ref == Some(existing.evaluation.as_str())
                    {
                        return Ok(Some(AppraisalUse {
                            evaluation: existing.evaluation.clone(),
                            model: existing.model.clone(),
                            work_version,
                            decision: snapshot.invocation.clone(),
                            reason: existing.reason.clone(),
                            route_dependencies: Vec::new(),
                        }));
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

fn reconsideration(
    db: &Connection,
    part: &Participation,
    choice: &AppraisalReconsideration,
    origin: &Value,
    observed_at: i64,
) -> Result<Value> {
    let decision = origin["invocation"]
        .as_str()
        .ok_or_else(|| failure("Missing appraisal origin"))?;
    let mut report = serde_json::to_value(choice)?;
    report["origin_decision"] = json!(format!("experience:{decision}@1"));
    let mut due = false;
    if let Some(deadline) = choice.at_unix {
        due = observed_at >= deadline;
        report["time_reached"] = json!(due);
    }
    if let Some(kind) = &choice.event_kind {
        // The fresh appraisal's input is the boundary. Keeping that appraisal
        // or adopting an in-flight response after an arrival cannot move it.
        let after = origin["input_through_event"]
            .as_i64()
            .ok_or_else(|| failure("Missing appraisal input boundary"))?;
        let event = db
            .query_row(
                "SELECT e.seq,e.actor,e.target FROM events e
             WHERE e.work=?1 AND e.actor<>?2 AND e.kind=?3 AND e.seq>?4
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
             ORDER BY e.seq LIMIT 1",
                params![part.work, part.persona, kind, after],
                |row| {
                    let seq: i64 = row.get(0)?;
                    let author: String = row.get(1)?;
                    let target: String = row.get(2)?;
                    Ok(json!({
                        "seq": seq,
                        "experience": format!("experience:event-{seq}@1"),
                        "kind": kind,
                        "author": author,
                        "target": target
                    }))
                },
            )
            .optional()?;
        if let Some(event) = event {
            due = true;
            report["matched_event"] = event;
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
    let review = appraisal
        .reconsideration
        .as_ref()
        .map(|choice| reconsideration(db, part, choice, &origin, observed_at))
        .transpose()?;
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
    if appraisal.features.is_empty() && view["outputs"].is_object() {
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

fn values_close_json(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => f64_close(x, y, 1e-9),
            _ => a == b,
        },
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
            let retained: Evaluation = store::object(db, digest)?;
            if retained.model != model || retained.contract != package.contract {
                return Err(failure(
                    "Contextual Tray 1 compass evaluation differs from the active character package",
                ));
            }
            let expected_known: Vec<(&String, f64, &Vec<String>)> = retained
                .appraisal
                .features
                .iter()
                .filter_map(|(k, f)| f.value.map(|v| (k, v, &f.evidence)))
                .collect();
            if weather_features.len() != expected_known.len() {
                return Err(failure(
                    "Supplied Tray 1 compass weather features differ from the retained contextual appraisal",
                ));
            }
            for (axis_id, raw_val, evidence) in expected_known {
                let Some(entry) = weather_features.get(axis_id) else {
                    return Err(failure(
                        "Supplied Tray 1 compass weather is missing a known appraised feature",
                    ));
                };
                let ok_val = entry["value"]
                    .as_f64()
                    .is_some_and(|v| f64_close(v, round3(raw_val), 1e-9));
                if !ok_val || entry["known"] != json!(true) || entry["evidence"] != json!(evidence)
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
        let expected_delta = round3(now_val - base_val);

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

    // 1. Verify deterministic steering_profile matches evaluated inclinations.
    let is_contextual = contextual_eval.is_some();
    let expected_profile = crate::persona_model::projection::steering_profile(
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
        Some(store::object::<Evaluation>(db, digest)?)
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
    let character_state = crate::persona_model::projection::character_state_with_history(
        &package,
        contract,
        active_eval,
        &baseline_eval,
        contextual_eval.is_some(),
        None,
        None,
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

/// A use is written once, on provider return. Its library head is not the
/// authority for an older input. Only link the original first edition if the
/// writer, identity, projection and all claims it contains match that call.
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
    if writer.as_deref() != Some(call) || body.as_object() != Some(expected) {
        return Err(failure(
            "The original character-use record differs from the completed input or its writer",
        ));
    }
    Ok(Some(format!("character_use:{call}@1")))
}
