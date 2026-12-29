//! A persona's development questions outlive their originating task. Updates
//! preserve the prior version and keep observed experience apart from interpretation.
use super::{
    adoption::{self, AdoptionStatus},
    context::Snapshot,
    experience, failure, id,
    protocol::{DecisionV5, PersonalMaintenance},
    store, tray, Result,
};
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Close {
    /// Exact current FULL development record you have read.
    pub base: String,
    /// Why you choose to stop pursuing this question. Uncertainty is a valid outcome.
    pub reason: String,
    /// Optional exact experiences you actually observed for this choice.
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// Canonical development lifecycle states (`README.md:413`), plus `Uncertain`
/// for inconclusive follow-ups and retained historical records.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Unexamined,
    Interpreted,
    AwaitingEvidence,
    Proposed,
    Assessed,
    AdoptedAndUnderObservation,
    Supported,
    Regressed,
    Rejected,
    ClosedNoChange,
    Uncertain,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Revisit {
    /// Concrete observable situation, trigger, or recurrence that makes another look worthwhile (vague strings like "revisit later" are rejected).
    pub condition: String,
    #[serde(default)]
    pub at_unix: Option<i64>,
    /// Optional exact event kind to surface when it next arrives in the named work.
    #[serde(default)]
    pub event_kind: Option<String>,
    /// Optional exact event kinds to surface when any next arrives in the named work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_events: Vec<String>,
    /// Optional activity ID you participate in (accepts both `work-ID` and `work:ID@rev`).
    #[serde(default)]
    pub work: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Update {
    /// Exact current development revision to revise, or null/omitted to open a question.
    #[serde(default)]
    pub base: Option<String>,
    pub question: String,
    pub interpretation: String,
    /// Exact experience:event-N@1 or experience:call-ID@1 observations. Put candidate/assessment handles in candidate_review and character-use receipts in follow_up.character_use.
    pub evidence: Vec<String>,
    #[serde(default)]
    pub contrary_evidence: Vec<String>,
    /// Protected non-goals / strengths that any revision under this question must not degrade (Ch. IV).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_non_goals: Vec<String>,
    /// Expected change in behavior, including scope and possible adverse effects.
    pub prediction: String,
    /// Alternatives such as new knowledge, a different tool or transient affect.
    pub alternatives: String,
    /// One of the 10 canonical lifecycle states. `assessed`/`rejected` need `candidate_review`; `adopted_and_under_observation` needs an adoption and concrete `revisit`; `supported`/`regressed` need `follow_up`.
    pub disposition: Disposition,
    #[serde(default)]
    pub revisit: Option<Revisit>,
    /// A scoped judgment after a real decision using the adopted character.
    #[serde(default)]
    pub follow_up: Option<FollowUp>,
    /// Your judgment about an inactive candidate and its observed comparison.
    #[serde(default)]
    pub candidate_review: Option<CandidateReview>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CandidateReview {
    pub candidate: String,
    #[serde(default)]
    pub assessment: Option<String>,
    pub reason: String,
    pub scope: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    /// Exact character_use revision for a subsequent accepted decision.
    pub character_use: String,
    /// The later observed event, including a peer response or human feedback.
    pub outcome: String,
    pub observed_behavior: String,
    pub scope: String,
    /// What happened to earlier strengths or opportunities to exercise them.
    pub retained_strengths: String,
}

/// A cue with a reference, forecast, or proposed set of reads is not the record.
pub(in crate::neural) fn observed_record<'a>(
    snapshot: &'a Snapshot,
    reference: &str,
) -> Option<&'a Value> {
    if tray::has_context_recovery(&snapshot.data) {
        return None;
    }
    let selected = tray::selected_resources(&snapshot.data).iter();
    let returned = tray::new_events(&snapshot.data).iter().filter_map(|e| {
        if e["kind"] == "tool_result"
            && matches!(
                e["body"]["tool"].as_str(),
                Some("asset.read" | "persona.read" | "development.update" | "development.close")
            )
        {
            Some(&e["supplied_result"])
        } else {
            None
        }
    });
    selected
        .chain(returned)
        .find(|b| b["reference"] == reference && b["record"].is_object())
        .map(|b| &b["record"])
}

pub(super) fn observed(snapshot: &Snapshot, reference: &str) -> bool {
    observed_record(snapshot, reference).is_some()
        || experience_basis(snapshot, reference).is_some()
        || (!tray::has_context_recovery(&snapshot.data)
            && tray::new_events(&snapshot.data)
                .iter()
                .any(|e| e["experience"] == reference))
}

/// Verify that an exact immutable development revision reached the owner in this
/// input or in an earlier accepted decision under the same active model and epoch.
pub(super) fn observed_development_input(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
    expected_body: &Value,
) -> Result<bool> {
    if observed_record(current, reference) == Some(expected_body) {
        return Ok(true);
    }
    if tray::has_context_recovery(&current.data) {
        return Ok(false);
    }
    let mut statement = db.prepare(
        "SELECT i.id,i.snapshot,i.receipt FROM invocations i JOIN objects o ON o.digest=i.snapshot
         WHERE i.actor=?1 AND i.state='accepted' AND i.receipt IS NOT NULL
           AND i.rowid < (SELECT rowid FROM invocations WHERE id=?2)
           AND instr(CAST(o.bytes AS TEXT),?3)>0
         ORDER BY i.rowid DESC",
    )?;
    let mut rows = statement.query(params![current.actor, current.invocation, reference])?;
    while let Some(row) = rows.next()? {
        let call: String = row.get(0)?;
        let source: String = row.get(1)?;
        let stored: Snapshot = store::object(db, &source)?;
        if stored.actor == current.actor
            && stored.epoch == current.epoch
            && stored.model == current.model
            && super::character::saw_record(&stored, reference, "development")
            && observed_record(&stored, reference) == Some(expected_body)
        {
            let receipt: String = row.get(2)?;
            let attempt: Value = store::object(db, &receipt)?;
            if attempt["response_completed"] != true || attempt["audit"]["invocation_id"] != call {
                continue;
            }
            let prompt = super::context::prompt(db, &stored)?;
            if attempt["audit"]["prompt_sha256"] != crate::store::sha256_bytes(prompt.as_bytes()) {
                continue;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn retained_evidence(body: &Value, reference: &str) -> bool {
    ["evidence", "contrary_evidence"].iter().any(|field| {
        body["interpretation"][*field]
            .as_array()
            .is_some_and(|refs| refs.iter().any(|r| r == reference))
    }) || body["retained_contrary_evidence"]
        .as_array()
        .is_some_and(|refs| refs.iter().any(|r| r == reference))
        || body["origin_experiences"]
            .as_array()
            .is_some_and(|refs| refs.iter().any(|r| r == reference))
        || body["deferral"]["considered_experience"]
            .as_array()
            .is_some_and(|refs| refs.iter().any(|r| r == reference))
}

/// Normalize `revisit.work` accepting both bare `work-ID` and `work:ID@rev` handles.
pub(in crate::neural) fn normalize_revisit_work(raw: &str) -> &str {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("work:").unwrap_or(trimmed);
    without_prefix
        .split_once('@')
        .map(|(id, _)| id)
        .unwrap_or(without_prefix)
}

/// Reject vague revisit placeholders (`"revisit later"`, `"later"`, `"soon"`,
/// `"tbd"`, `"eventually"`, `"someday"`, etc.) or blank strings so parked
/// development items always carry a concrete observable revisit trigger.
fn is_vague_revisit_condition(raw: &str) -> bool {
    let normalized = raw
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "" | "revisit later"
            | "revisit"
            | "revisit soon"
            | "later"
            | "soon"
            | "tbd"
            | "todo"
            | "to be determined"
            | "eventually"
            | "someday"
            | "some day"
            | "next time"
            | "check later"
            | "follow up later"
            | "follow-up later"
            | "when relevant"
            | "as needed"
            | "when needed"
            | "in the future"
            | "future"
            | "none"
            | "n/a"
            | "na"
            | "unknown"
    )
}

fn normalize_revisit(db: &Connection, actor: &str, revisit: &Revisit) -> Result<Revisit> {
    if is_vague_revisit_condition(&revisit.condition) {
        return Err(failure(
            "Provide a concrete observable revisit trigger in revisit.condition (optionally paired with at_unix or on_events/event_kind); vague placeholders like 'revisit later', 'later', 'soon', 'tbd', 'eventually', or 'someday' are rejected",
        ));
    }
    if revisit
        .event_kind
        .as_ref()
        .is_some_and(|s| s.trim().is_empty() || s.trim() != s.as_str())
        || revisit
            .on_events
            .iter()
            .any(|s| s.trim().is_empty() || s.trim() != s.as_str())
    {
        return Err(failure(
            "revisit.event_kind and revisit.on_events entries must be exact nonblank event kind strings without surrounding whitespace",
        ));
    }
    if let Some(kind) = &revisit.event_kind {
        if !store::is_known_wait_event_filter(kind) {
            return Err(failure(format!(
                "Unknown revisit.event_kind filter {kind:?}; use a known event kind/alias such as \"user_message\", \"peer_message\", \"room_update\", \"delivery\", \"result_review\", \"agreement\", \"request_return\", \"request_status\", or \"delegated_task_completed\""
            )));
        }
    }
    for kind in &revisit.on_events {
        if !store::is_known_wait_event_filter(kind) {
            return Err(failure(format!(
                "Unknown revisit.on_events filter {kind:?}; use a known event kind/alias such as \"user_message\", \"peer_message\", \"room_update\", \"delivery\", \"result_review\", \"agreement\", \"request_return\", \"request_status\", or \"delegated_task_completed\""
            )));
        }
    }
    let mut normalized = revisit.clone();
    if let Some(work_raw) = &revisit.work {
        let work_id = normalize_revisit_work(work_raw);
        if work_id.is_empty() {
            return Err(failure(format!(
                "revisit.work must be an activity ID you participate in (e.g. work-... or work:work-...@rev), or null; received {work_raw}"
            )));
        }
        store::required(db, "participation", &format!("{work_id}/{actor}")).map_err(|_| {
            failure(format!(
                "revisit.work must be an activity ID you participate in (e.g. work-... or work:work-...@rev), or null; received {work_raw}"
            ))
        })?;
        normalized.work = Some(work_id.to_owned());
    }
    Ok(normalized)
}

fn reflection_signal_experience_supplied(snapshot: &Snapshot, reference: &str) -> bool {
    let signals = &tray::decision_continuity(&snapshot.data)["reflection_signals"];
    if !signals.is_object() {
        return false;
    }
    if signals["latest_rejection_event"].as_str() == Some(reference) {
        return true;
    }
    [
        "failed_workcells",
        "peer_review_concerns",
        "recent_failed_tool_results",
    ]
    .iter()
    .any(|field| {
        signals[*field].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item.as_str() == Some(reference)
                    || item["experience"].as_str() == Some(reference)
            })
        })
    })
}

/// Which observation, if any, accompanied this address in this input? This
/// describes supply, not authority to read the reference or truth of a claim.
/// A previous judgment supplies that choice, not all the sources it cited.
pub(in crate::neural) fn experience_basis(
    snapshot: &Snapshot,
    reference: &str,
) -> Option<&'static str> {
    if !reference.starts_with("experience:") || tray::has_context_recovery(&snapshot.data) {
        return None;
    }
    if observed_record(snapshot, reference).is_some() {
        Some("record")
    } else if tray::new_events(&snapshot.data)
        .iter()
        .any(|e| e["experience"] == reference)
    {
        Some("incoming_event")
    } else if super::context::reconsideration::operator_observation(snapshot, reference).is_some() {
        Some("reconsidered_message")
    } else if experience::recall::supplied(snapshot, reference) {
        Some("recalled_pair")
    } else if reflection_signal_experience_supplied(snapshot, reference) {
        Some("reflection_signal")
    } else {
        None
    }
}

pub(super) fn observed_experience(
    db: &Connection,
    snapshot: &Snapshot,
    reference: &str,
) -> Result<()> {
    if !reference.starts_with("experience:") {
        if reference.starts_with("candidate:") || reference.starts_with("assessment:") {
            return Err(failure(format!(
                "Expected an experience:event-N@1 or experience:call-ID@1 observation, received {reference}. Put candidate and assessment handles in candidate_review, and cite the observed assessment tool_result event (experience:event-N@1) or retained question evidence in evidence."
            )));
        }
        return Err(failure(format!(
            "Expected an experience:event-N@1 or experience:call-ID@1 observation, received {reference}. Cite candidate/assessment handles in candidate_review and character-use receipts in follow_up.character_use."
        )));
    }
    experience::metadata(db, Some(&snapshot.actor), reference)?;
    if experience_basis(snapshot, reference).is_none() {
        return Err(failure(format!(
            "Read the exact experience {reference} before interpreting it. To compare several records, select them together in next_context.references so their bodies reach the same decision."
        )));
    }
    Ok(())
}

/// How the exact question reached this decision. A reminder or cue is not a full read.
pub(in crate::neural) fn examination_source(
    snapshot: &Snapshot,
    question: &store::Record,
) -> Option<&'static str> {
    let handle = question.reference.handle();
    let agenda = tray::development_view(&snapshot.data);
    if observed_record(snapshot, &handle) == Some(&question.body) {
        Some("full_record")
    } else if agenda["items"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|r| r["reference"] == handle)
    {
        Some("development_index")
    } else {
        None
    }
}

pub(super) fn consider(db: &Connection, snapshot: &Snapshot, decision: &DecisionV5) -> Result<()> {
    if snapshot.model.is_none() {
        return Ok(());
    }
    let character_maint = decision.maintenance.character();
    let evidence = decision.maintenance.considered_experience();
    let base_ref = match &character_maint {
        PersonalMaintenance::Defer { base, .. } => base.as_deref(),
        _ => None,
    };
    let base_record = base_ref
        .and_then(|reference| store::exact(db, reference).ok())
        .filter(|rec| rec.reference.kind == "development" && rec.body["owner"] == snapshot.actor);
    for r in evidence {
        if let Err(err) = observed_experience(db, snapshot, r) {
            if base_record
                .as_ref()
                .is_some_and(|rec| retained_evidence(&rec.body, r))
            {
                continue;
            }
            return Err(err);
        }
    }
    let PersonalMaintenance::Defer {
        question,
        base,
        revisit,
        considered_experience,
        reason,
    } = character_maint
    else {
        return Ok(());
    };
    let normalized_revisit = normalize_revisit(db, &snapshot.actor, &revisit)?;
    let (key, revision, mut body) = match base.as_deref() {
        Some(reference) => {
            let current = owned(db, &snapshot.actor, reference)?;
            if let Some(disp @ ("adopted_and_under_observation" | "supported" | "regressed")) =
                current.body["interpretation"]["disposition"].as_str()
            {
                return Err(failure(format!(
                    "Cannot defer {reference} while its disposition is \"{disp}\"; use development.update to record follow_up observations or revise an adopted/evaluated question without clobbering its status."
                )));
            }
            if !observed_development_input(db, snapshot, reference, &current.body)?
                && examination_source(snapshot, &current).is_none()
            {
                return Err(failure(format!(
                    "The question already persists. Choose no_change to leave it pending, or read {reference} with asset.read before revising its deferral."
                )));
            }
            (
                current.reference.id,
                current.reference.revision,
                current.body,
            )
        }
        None => {
            if question.trim().is_empty() {
                return Err(failure(
                    "A character deferral requires a nonblank question describing what to revisit",
                ));
            }
            if considered_experience.is_empty() {
                return Err(failure(
                    "Opening a new deferred development question (base: null) requires at least one observed experience:event-N@1 or experience:call-ID@1 in considered_experience",
                ));
            }
            (
                id("question")?,
                0,
                json!({
                    "owner": snapshot.actor,
                    "origin_work": snapshot.work,
                    "origin_decision": snapshot.invocation,
                    "origin_experiences": considered_experience,
                    "adoptions": [],
                    "interpretation": {
                        "question": question,
                        "evidence": considered_experience
                    }
                }),
            )
        }
    };
    if let Some(fields) = body.as_object_mut() {
        fields.remove("closure");
    }
    if base.is_some() {
        let trimmed = question.trim();
        if !trimmed.is_empty() {
            body["interpretation"]["question"] = json!(trimmed);
        }
    }
    body["interpretation"]["disposition"] = json!("awaiting_evidence");
    body["interpretation"]["revisit"] = serde_json::to_value(&normalized_revisit)?;
    let prior_deferred: Vec<Value> = body["deferral"]["considered_experience"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !prior_deferred.is_empty() {
        if !body["origin_experiences"].is_array() {
            body["origin_experiences"] = json!([]);
        }
        if let Some(origins) = body["origin_experiences"].as_array_mut() {
            for exp in prior_deferred {
                if !origins.contains(&exp) {
                    origins.push(exp);
                }
            }
        }
    }
    let deferral_reason = reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(question.as_str());
    body["deferral"] = json!({
        "decision": snapshot.invocation,
        "reason": deferral_reason,
        "considered_experience": considered_experience
    });
    body["revisit_after_event"] = json!(snapshot.observation_through);
    store::write(
        db,
        "development",
        &key,
        revision,
        &body,
        Some(&snapshot.invocation),
    )?;
    Ok(())
}

pub(super) fn close(db: &Connection, snapshot: &Snapshot, choice: Close) -> Result<Value> {
    let current = owned(db, &snapshot.actor, &choice.base)?;
    if choice.reason.trim().is_empty() {
        return Err(failure(
            "Give your reason for closing this development question",
        ));
    }
    if !observed_development_input(db, snapshot, &choice.base, &current.body)? {
        return Err(failure(format!(
            "Read the current question {} with asset.read before closing it",
            choice.base
        )));
    }
    if current.body["interpretation"]["disposition"].as_str() == Some("closed_no_change") {
        return Err(failure("This question is already closed"));
    }
    for reference in &choice.evidence {
        if !retained_evidence(&current.body, reference) {
            observed_experience(db, snapshot, reference)?;
        }
    }
    let mut body = current.body;
    body["closure"] = json!({
        "previous": choice.base,
        "decision": snapshot.invocation,
        "work": snapshot.work,
        "reason": choice.reason,
        "evidence": choice.evidence
    });
    body["interpretation"]["disposition"] = json!("closed_no_change");
    body["revisit_after_event"] = json!(snapshot.observation_through);
    let saved = store::write(
        db,
        "development",
        &current.reference.id,
        current.reference.revision,
        &body,
        Some(&snapshot.invocation),
    )?;
    Ok(json!({"reference": saved.handle(), "record": body}))
}

fn append_json_array_item(body: &mut Value, field: &str, item: Value) -> Result<()> {
    let obj = body
        .as_object_mut()
        .ok_or_else(|| failure("Development record body must be a JSON object"))?;
    let entry = obj.entry(field.to_owned()).or_insert_with(|| json!([]));
    if !entry.is_array() {
        *entry = json!([]);
    }
    let arr = entry
        .as_array_mut()
        .ok_or_else(|| failure(format!("Development record field '{field}' must be a JSON array")))?;
    arr.push(item);
    Ok(())
}

pub(super) fn update(db: &Connection, snapshot: &Snapshot, mut update: Update) -> Result<Value> {
    let blank: Vec<&str> = [
        ("question", &update.question),
        ("interpretation", &update.interpretation),
        ("prediction", &update.prediction),
        ("alternatives", &update.alternatives),
    ]
    .into_iter()
    .filter(|(_, text)| text.trim().is_empty())
    .map(|(name, _)| name)
    .collect();
    if !blank.is_empty() {
        return Err(failure(format!(
            "A development question requires nonblank {}",
            blank.join(", ")
        )));
    }
    if update.evidence.is_empty() {
        return Err(failure(
            "A development question needs at least one exact experience:event-N@1 or experience:call-ID@1 observation in evidence",
        ));
    }
    if update
        .protected_non_goals
        .iter()
        .any(|item| item.trim().is_empty())
    {
        return Err(failure(
            "Every entry in protected_non_goals must be a nonblank string",
        ));
    }
    if matches!(update.disposition, Disposition::AwaitingEvidence) && update.revisit.is_none() {
        return Err(failure(
            "Retain the concrete condition for revisiting a deferred question in revisit: {condition: \"...\"}",
        ));
    }
    if matches!(update.disposition, Disposition::AdoptedAndUnderObservation)
        && update.revisit.is_none()
    {
        return Err(failure(
            "Disposition adopted_and_under_observation requires a concrete revisit trigger in revisit: {condition: \"...\", at_unix?, on_events?}",
        ));
    }
    if let Some(revisit) = &update.revisit {
        update.revisit = Some(normalize_revisit(db, &snapshot.actor, revisit)?);
    }
    let (key, revision, mut body) = if let Some(base) = &update.base {
        let prior = owned(db, &snapshot.actor, base)?;
        if matches!(update.disposition, Disposition::ClosedNoChange)
            && prior.body["interpretation"]["disposition"].as_str() == Some("closed_no_change")
        {
            return Err(failure("This development question is already closed"));
        }
        let base_seen = if update.follow_up.is_some() {
            observed_record(snapshot, base) == Some(&prior.body)
        } else if matches!(update.disposition, Disposition::ClosedNoChange) {
            observed_development_input(db, snapshot, base, &prior.body)?
        } else {
            observed_development_input(db, snapshot, base, &prior.body)?
                || examination_source(snapshot, &prior).is_some()
        };
        if !base_seen {
            return Err(failure(format!(
                "Read your current development question {base} with asset.read before revising it"
            )));
        }
        (prior.reference.id, prior.reference.revision, prior.body)
    } else {
        if matches!(update.disposition, Disposition::ClosedNoChange) {
            return Err(failure(
                "Cannot open a brand-new development question (base: null) directly with disposition closed_no_change; pass an existing development base handle or use development.close",
            ));
        }
        (
            id("question")?,
            0,
            json!({
                "owner": snapshot.actor,
                "origin_work": snapshot.work,
                "origin_decision": snapshot.invocation,
                "origin_experiences": update.evidence,
                "adoptions": []
            }),
        )
    };
    if matches!(update.disposition, Disposition::AdoptedAndUnderObservation) {
        let has_recorded_adoption = body["adoptions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty());
        let dev_prefix = format!("development:{key}@");
        let has_adoption = has_recorded_adoption || {
            let mut stmt = db.prepare(
                "SELECT json_extract(CAST(o.bytes AS TEXT), '$.development')
                 FROM heads h JOIN objects o ON o.digest = h.digest
                 WHERE h.kind = 'adoption'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?1",
            )?;
            let mut rows = stmt.query([&snapshot.actor])?;
            let mut matched = false;
            while let Some(row) = rows.next()? {
                if let Some(dev) = row.get::<_, Option<String>>(0)? {
                    if dev.starts_with(&dev_prefix) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        };
        if !has_adoption {
            return Err(failure(
                "Disposition adopted_and_under_observation requires a recorded model adoption on this development question",
            ));
        }
    }
    for reference in update.evidence.iter().chain(&update.contrary_evidence) {
        if !(update.base.is_some() && retained_evidence(&body, reference)) {
            observed_experience(db, snapshot, reference)?;
        }
    }
    if let Some(review) = &update.candidate_review {
        let candidate =
            super::revision_uses::issued_candidate(db, &snapshot.actor, &review.candidate)?;
        let origin = candidate.body["development"]
            .as_str()
            .ok_or_else(|| failure("Candidate has no development question"))?;
        let origin_record = store::exact(db, origin)?;
        if candidate.reference.kind != "candidate" || candidate.body["owner"] != snapshot.actor {
            return Err(failure(format!(
                "Candidate {} does not belong to you",
                review.candidate
            )));
        }
        if origin_record.reference.id != key {
            let current_origin = store::required(db, "development", &origin_record.reference.id)
                .map(|r| r.reference.handle())
                .unwrap_or_else(|_| origin.to_owned());
            return Err(failure(format!(
                "Candidate {} belongs to development question {}; pass {} as base when reviewing it",
                review.candidate, origin_record.reference.id, current_origin
            )));
        }
        if review.reason.trim().is_empty() || review.scope.trim().is_empty() {
            return Err(failure(
                "candidate_review requires nonblank reason and scope",
            ));
        }
        let candidate_input =
            super::character::observed_input(db, snapshot, &review.candidate, "candidate")?
                .ok_or_else(|| {
                    failure(format!(
                        "Read the exact candidate {} with persona.read before reviewing it; a search or an unseen pointer is not a candidate observation",
                        review.candidate
                    ))
                })?;
        let mut assessment_input = None;
        if let Some(reference) = &review.assessment {
            let assessment = store::exact(db, reference)?;
            if assessment.reference.kind != "assessment"
                || assessment.body["owner"] != snapshot.actor
                || assessment.body["candidate"] != review.candidate
                || assessment.body["completed"] != true
            {
                return Err(failure(format!(
                    "Assessment {reference} is not a completed comparison for candidate {}",
                    review.candidate
                )));
            }
            assessment_input =
                super::character::observed_input(db, snapshot, reference, "assessment")?;
            if assessment_input.is_none() {
                return Err(failure(format!(
                    "Read the completed assessment {reference} with persona.read before citing it in candidate_review"
                )));
            }
            super::assessment::verify(db, &assessment)?;
        }
        append_json_array_item(
            &mut body,
            "candidate_reviews",
            json!({
                "review": review,
                "decision": snapshot.invocation,
                "disposition": update.disposition,
                "scope_of_evidence": "candidate comparison",
                "candidate_input": candidate_input,
                "assessment_input": assessment_input
            }),
        )?;
    } else if matches!(
        update.disposition,
        Disposition::Rejected | Disposition::Assessed
    ) {
        return Err(failure(
            "Disposition assessed or rejected requires candidate_review: {candidate, assessment, reason, scope}",
        ));
    }
    let mut follow_up_epoch: Option<u64> = None;
    if let Some(follow_up) = &update.follow_up {
        let observation = follow_up_record(db, snapshot, &body, follow_up)?;
        follow_up_epoch = observation["numerical_comparison"]["epoch"].as_u64();
        append_json_array_item(
            &mut body,
            "follow_ups",
            json!({
                "observation": observation,
                "interpretation": follow_up,
                "disposition": update.disposition,
                "alternative_explanations": update.alternatives,
                "decision": snapshot.invocation,
                "work": snapshot.work
            }),
        )?;
    } else if matches!(
        update.disposition,
        Disposition::Supported | Disposition::Regressed
    ) {
        return Err(failure(
            "Disposition supported or regressed requires follow_up citing a later character_use and observed outcome under the adopted model",
        ));
    }
    if matches!(update.disposition, Disposition::ClosedNoChange) {
        if let Some(base_ref) = &update.base {
            body["closure"] = json!({
                "previous": base_ref,
                "decision": snapshot.invocation,
                "work": snapshot.work,
                "reason": update.interpretation,
                "evidence": update.evidence,
            });
        }
    } else if let Some(fields) = body.as_object_mut() {
        fields.remove("closure");
    }
    // Preserve prior contrary evidence across revisions so a later update never erases it.
    let mut retained_contrary: Vec<String> = Vec::new();
    for source in [
        body["retained_contrary_evidence"].as_array(),
        body["interpretation"]["contrary_evidence"].as_array(),
    ]
    .into_iter()
    .flatten()
    {
        for entry in source {
            if let Some(s) = entry.as_str() {
                if !retained_contrary.iter().any(|existing| existing == s) {
                    retained_contrary.push(s.to_owned());
                }
            }
        }
    }
    for reference in &update.contrary_evidence {
        if !retained_contrary.iter().any(|existing| existing == reference) {
            retained_contrary.push(reference.clone());
        }
    }
    if !retained_contrary.is_empty() {
        body["retained_contrary_evidence"] = json!(retained_contrary);
    }
    if !update.protected_non_goals.is_empty() {
        body["protected_non_goals"] = json!(update.protected_non_goals);
    }
    body["interpretation"] = serde_json::to_value(&update)?;
    body["revisit_after_event"] = json!(snapshot.observation_through);
    body["model_at_interpretation"] = json!(snapshot.model);
    let r = store::write(
        db,
        "development",
        &key,
        revision,
        &body,
        Some(&snapshot.invocation),
    )?;
    let adoption_status = match update.disposition {
        Disposition::Supported => Some(AdoptionStatus::Supported),
        Disposition::Regressed => Some(AdoptionStatus::Regressed),
        _ => None,
    };
    let mut adoption_updated = None;
    if let (Some(status), Some(epoch), Some(follow_up)) =
        (adoption_status, follow_up_epoch, update.follow_up.as_ref())
    {
        let mut status_evidence = vec![
            r.handle(),
            follow_up.character_use.clone(),
            follow_up.outcome.clone(),
        ];
        for ev in &update.evidence {
            if !status_evidence.contains(ev) {
                status_evidence.push(ev.clone());
            }
        }
        let status_reason = format!(
            "{} (scope: {}; retained strengths: {})",
            follow_up.observed_behavior.trim(),
            follow_up.scope.trim(),
            follow_up.retained_strengths.trim()
        );
        adoption_updated = adoption::update_follow_up_status(
            db,
            &snapshot.actor,
            epoch,
            &snapshot.invocation,
            status,
            &status_reason,
            status_evidence,
        )?
        .map(|reference| reference.handle());
    }
    let mut result = json!({"reference": r.handle(), "record": body});
    if let Some(adoption_ref) = adoption_updated {
        result["adoption_updated"] = json!(adoption_ref);
    }
    Ok(result)
}

pub(super) fn follow_up_record(
    db: &Connection,
    snapshot: &Snapshot,
    item: &Value,
    follow_up: &FollowUp,
) -> Result<Value> {
    if [
        &follow_up.observed_behavior,
        &follow_up.scope,
        &follow_up.retained_strengths,
    ]
    .iter()
    .any(|v| v.trim().is_empty())
    {
        return Err(failure(
            "Describe the observed behavior, its scope and what happened to earlier strengths",
        ));
    }
    if !follow_up.character_use.starts_with("character_use:") {
        return Err(failure(format!(
            "follow_up.character_use expects an exact character_use:call-ID@1 record (received {}); find it via persona.revision_uses or by reading the later decision with asset.read",
            follow_up.character_use
        )));
    }
    let usage = store::exact(db, &follow_up.character_use)?;
    if usage.reference.kind != "character_use"
        || usage.body["owner"] != snapshot.actor
        || !observed(snapshot, &follow_up.character_use)
    {
        return Err(failure(format!(
            "Read the exact character-use record {} (together with base and outcome — see follow_up_ready.read_together in development.items) with next_context.references or asset.read before filing a follow_up",
            follow_up.character_use
        )));
    }
    let adoption = item["adoptions"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|row| {
                row["model"] == usage.body["package"]
                    && row["epoch"].is_u64()
                    && row["epoch"] == usage.body["epoch"]
            })
        })
        .ok_or_else(|| {
            failure(
                "The later decision must use the model and generation adopted for this question",
            )
        })?;
    if item["follow_ups"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["observation"]["character_use"].as_str() == Some(follow_up.character_use.as_str())
                && row["observation"]["outcome"].as_str() == Some(follow_up.outcome.as_str())
        })
    }) {
        return Err(failure(format!(
            "Follow-up for ({}, {}) is already recorded on this development question; cite a distinct later character_use or new outcome event.",
            follow_up.character_use, follow_up.outcome
        )));
    }
    let call = &usage.reference.id;
    let (event, boundary) = subsequent_event(db, snapshot, call, &follow_up.outcome)?;
    let transition = adoption["decision"]
        .as_str()
        .ok_or_else(|| failure("Adoption has no decision"))?;
    let exposure = super::revision_uses::follow_up(db, &snapshot.actor, transition, call, &event)?;
    Ok(json!({
        "adoption": adoption["decision"],
        "character_use": usage.reference.handle(),
        "decision": call,
        "decision_work": usage.body["work"],
        "decision_effects": boundary,
        "outcome": follow_up.outcome,
        "outcome_work": event["work"],
        "outcome_author": event["actor"],
        "judgment_author": snapshot.actor,
        "numerical_comparison": exposure
    }))
}

fn is_disallowed_follow_up_event_kind(kind: &str) -> bool {
    store::is_runtime_bookkeeping_kind(kind)
        || matches!(
            kind,
            "homeostasis_friction" | "homeostasis_proposal" | "vault_export_failed" | "peer_paused"
        )
}

fn is_disallowed_follow_up_internal_tool(tool: &str) -> bool {
    super::operations::is_auto_ready_internal_query_tool(tool)
        || matches!(
            tool,
            "development.update"
                | "development.close"
                | "persona.initialize"
                | "persona.patch"
                | "relationship.record"
                | "relationship.retire"
        )
}

fn subsequent_event(
    db: &Connection,
    snapshot: &Snapshot,
    call: &str,
    outcome: &str,
) -> Result<(Value, String)> {
    let boundary = store::required(db, "decision_effects", call)?;
    let after = boundary.body["last_event"]
        .as_i64()
        .ok_or_else(|| failure("Missing accepted event boundary"))?;
    observed_experience(db, snapshot, outcome)?;
    let event = experience::metadata(db, Some(&snapshot.actor), outcome)?;
    let sequence = outcome
        .strip_prefix("experience:event-")
        .and_then(|v| v.strip_suffix("@1"))
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or_else(|| {
            failure(format!(
                "Expected an observed outcome event handle (experience:event-N@1), received {outcome}"
            ))
        })?;
    let event_kind = event["kind"].as_str().unwrap_or("");
    if is_disallowed_follow_up_event_kind(event_kind) {
        return Err(failure(format!(
            "Runtime bookkeeping event {outcome} ({event_kind}) cannot serve as a post-adoption follow_up outcome; cite a peer response, user feedback, review, delivery check, or external tool result."
        )));
    }
    if event_kind == "tool_result" {
        let ev_body: Value = event["source"]
            .as_str()
            .and_then(|s| s.strip_prefix("object:"))
            .map(|digest| store::object(db, digest))
            .transpose()?
            .unwrap_or(Value::Null);
        let is_external_outbox = ev_body["effect"].is_string();
        let tool_name = ev_body["tool"].as_str().unwrap_or("");
        if !is_external_outbox
            && (is_disallowed_follow_up_internal_tool(tool_name) || sequence <= after)
        {
            return Err(failure(format!(
                "Same-turn or read-only internal tool_result {outcome} ({tool_name}) cannot serve as a post-adoption follow_up outcome; cite a subsequent external tool result, peer response, user feedback, review, or delivery check."
            )));
        }
    }
    if sequence <= after && !(event["invocation"] == call && event["kind"] == "tool_result") {
        return Err(failure(
            "The cited outcome must be a result of the decision or arrive after that decision. Read the earlier choice and inspect its outcome_sources_now and linked_responses_now, not just the evidence it used before acting.",
        ));
    }
    Ok((event, boundary.reference.handle()))
}

pub(super) fn owned(db: &Connection, actor: &str, reference: &str) -> Result<store::Record> {
    let item = store::exact(db, reference)?;
    if item.reference.kind != "development"
        || item.reference.handle() != reference
        || item.body["owner"] != actor
    {
        return Err(failure(
            "Choose an exact revision of one of your own development questions",
        ));
    }
    let current = store::required(db, "development", &item.reference.id)?;
    if current.reference != item.reference {
        return Err(failure(format!(
            "You selected {reference}. The current question is {}. Read its body before revising it, or choose no_change to leave it pending.",
            current.reference.handle()
        )));
    }
    Ok(item)
}

/// Exact versions written by an accepted deferral and their heads in this
/// read snapshot. The implicit maintenance decision has no tool result.
pub fn deferred_revisions(db: &Connection, call: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT v.id,v.revision,h.revision FROM versions v
        JOIN heads h USING(kind,id) JOIN objects b ON b.digest=v.digest WHERE v.kind='development' AND v.invocation=?1 AND json_extract(CAST(b.bytes AS TEXT),'$.deferral.decision')=v.invocation ORDER BY v.id,v.revision",
    )?;
    let rows = query.query_map([call], |row| {
        let id: String = row.get(0)?;
        let written: i64 = row.get(1)?;
        let current: i64 = row.get(2)?;
        Ok(json!({
            "written": format!("development:{id}@{written}"),
            "current": format!("development:{id}@{current}")
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

const MAX_INDEX_CANDIDATES_PER_QUESTION: usize = 4;

fn package_review_targets_actor_digest(db: &Connection, digest: &str, actor: &str) -> bool {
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
    if let Some(delivery_ref) = subject["delivery"].as_str() {
        if let Ok(delivery) = store::exact(db, delivery_ref) {
            if delivery.reference.kind == "delivery"
                && delivery.body["owner"].as_str() == Some(actor)
            {
                return true;
            }
        }
    }
    subject["members"].as_object().is_some_and(|members| {
        members
            .values()
            .any(|member| member["content_author"].as_str() == Some(actor))
    })
}

/// Compact cues only. Real arrivals use the actual event sequence. Listing a
/// due question never changes work eligibility or another persona's judgment.
pub(super) fn index(db: &Connection, actor: &str) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let persona = store::required(db, "persona", actor)?;
    let now_unix = super::now();
    let mut assessments_by_candidate: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT h.id,h.revision,o.bytes FROM heads h JOIN objects o ON h.digest=o.digest
             JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
             WHERE h.kind='assessment' AND json_extract(CAST(o.bytes AS TEXT),'$.owner')=?1
             ORDER BY v.rowid DESC",
        )?;
        for row in stmt.query_map([actor], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })? {
            let (id, rev, bytes) = row?;
            let body: Value = serde_json::from_slice(&bytes)?;
            if body["owner"] != actor || body["completed"] != true {
                continue;
            }
            if let Some(candidate) = body["candidate"].as_str() {
                assessments_by_candidate
                    .entry(candidate.to_owned())
                    .or_default()
                    .push(json!({
                        "assessment": format!("assessment:{id}@{rev}"),
                        "completed": true,
                    }));
            }
        }
    }
    let mut candidates_by_question: BTreeMap<String, Vec<(Value, String)>> = BTreeMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT h.id,h.revision,o.bytes FROM heads h JOIN objects o ON h.digest=o.digest
             JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
             WHERE h.kind='candidate' AND json_extract(CAST(o.bytes AS TEXT),'$.owner')=?1
             ORDER BY v.rowid DESC",
        )?;
        for row in stmt.query_map([actor], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })? {
            let (id, rev, bytes) = row?;
            let body: Value = serde_json::from_slice(&bytes)?;
            if body["owner"] != actor
                || body["model"] == persona.body["model"]
                || body["predecessor"] != persona.body["model"]
            {
                continue;
            }
            let Some(origin_dev) = body["development"].as_str() else {
                continue;
            };
            let Some(question_id) = origin_dev
                .strip_prefix("development:")
                .and_then(|rest| rest.split('@').next())
            else {
                continue;
            };
            let handle = format!("candidate:{id}@{rev}");
            let assessments = assessments_by_candidate
                .get(&handle)
                .cloned()
                .unwrap_or_default();
            candidates_by_question
                .entry(question_id.to_owned())
                .or_default()
                .push((
                    json!({
                        "candidate": handle,
                        "model": body["model"],
                        "predecessor_matches_active": true,
                        "assessments": assessments,
                    }),
                    origin_dev.to_owned(),
                ));
        }
    }
    let dev_records: Vec<(String, i64, String, Value)> = {
        let mut statement = db.prepare(
            "SELECT h.id, h.revision, h.digest, o.bytes FROM heads h JOIN objects o ON h.digest=o.digest
            JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
            WHERE h.kind='development' AND json_extract(CAST(o.bytes AS TEXT),'$.owner')=?1 ORDER BY v.rowid DESC",
        )?;
        let raw_rows = statement
            .query_map([actor], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut parsed = Vec::with_capacity(raw_rows.len());
        for (key, rev, digest, bytes) in raw_rows {
            parsed.push((key, rev, digest, serde_json::from_slice::<Value>(&bytes)?));
        }
        parsed
    };
    let matching_sql = format!(
        "SELECT e.seq, e.kind, e.actor, e.target, e.invocation, e.digest,
                CASE WHEN e.kind='tool_result' AND e.invocation IS NOT NULL AND e.actor=?1
                THEN EXISTS(
                    SELECT 1 FROM outbox o
                    WHERE o.invocation=e.invocation AND o.state IN ('completed','superseded')
                      AND o.id=(SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.effect') END FROM objects WHERE digest=e.digest)
                )
                ELSE 0 END
         FROM events e
         WHERE e.seq>?2
           AND (?3 IS NULL OR e.work=?3)
           AND ({})
         ORDER BY e.seq ASC",
        experience::VISIBLE
    );
    let feedback_sql = format!(
        "SELECT MAX(e.seq)
         FROM events e JOIN objects o ON o.digest=e.digest
         WHERE e.seq>?2
           AND (?3 IS NULL OR e.work=?3)
           AND e.actor<>?1
           AND ({})
           AND (
             e.kind IN ('user_message','user_acceptance','requirements_amended','asset_feedback')
             OR (e.kind='package_review' AND e.actor<>?1)
             OR (e.kind='delivery_check' AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.success'),0)!=1)
             OR (
               e.kind='delegated_task_completed'
               AND e.target=?1
               AND (
                 NOT json_valid(CAST(o.bytes AS TEXT))
                 OR COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.status'),'')<>'completed'
                 OR TRIM(COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.summary'),''))=''
                 OR instr(lower(COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.summary'),'')),'interrupted with error:')>0
               )
             )
             OR (e.kind='decision_rejected' AND e.actor='runtime' AND e.target=?1)
           )",
        experience::VISIBLE
    );
    let later_follow_up_sql = format!(
        "SELECT e.seq, e.kind
         FROM events e
         WHERE e.work=?2 AND e.seq>?3
           AND ({})
           AND (
             (e.actor<>?1 AND e.actor<>'runtime' AND e.kind NOT IN (
                'appraisal_selected','decision_rejected','control_changed','configuration_changed',
                'persona_retired','operator_render','inference_recovery_scheduled','provider_failure',
                'provider_failover','context_recovery_scheduled','output_recovery_scheduled',
                'character_input_unverified','runner_failure','activity_execution_ended',
                'model_changed','workspace_connection_changed','initialization_note',
                'homeostasis_friction','homeostasis_proposal','vault_export_failed','peer_paused'
             ))
             OR (
               e.actor=?1 AND e.target=?1 AND e.kind='tool_result' AND e.invocation=?4
               AND EXISTS(
                   SELECT 1 FROM outbox o
                   WHERE o.invocation=e.invocation AND o.state IN ('completed','superseded')
                     AND o.id=(SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.effect') END FROM objects WHERE digest=e.digest)
               )
             )
           )
         ORDER BY e.seq DESC LIMIT 1",
        experience::VISIBLE
    );
    type RecentUsageRow = (String, String, Value, Option<i64>);
    let mut recent_calls_cache: Option<Vec<RecentUsageRow>> = None;
    for (key, revision, digest, record_body) in dev_records {
        let detail = &record_body["interpretation"];
        let revisit = &detail["revisit"];
        let is_closed = matches!(
            detail["disposition"].as_str(),
            Some("closed_no_change" | "rejected")
        );
        let mut matching: Option<i64> = None;
        let mut feedback: Option<i64> = None;
        if !is_closed {
            let revisit_after = record_body["revisit_after_event"].as_i64().unwrap_or(0);
            let revisit_work_norm = revisit["work"].as_str().map(normalize_revisit_work);
            let mut revisit_kinds: Vec<&str> = Vec::new();
            if let Some(kind) = revisit["event_kind"].as_str() {
                revisit_kinds.push(kind);
            }
            if let Some(kinds) = revisit["on_events"].as_array() {
                for k in kinds.iter().filter_map(Value::as_str) {
                    if !revisit_kinds.contains(&k) {
                        revisit_kinds.push(k);
                    }
                }
            }
            if !revisit_kinds.is_empty() {
                let mut stmt = db.prepare(&matching_sql)?;
                let mut rows = stmt.query(params![actor, revisit_after, revisit_work_norm])?;
                while let Some(row) = rows.next()? {
                    let ev_seq: i64 = row.get(0)?;
                    let ev_kind: String = row.get(1)?;
                    let ev_actor: String = row.get(2)?;
                    let ev_target: String = row.get(3)?;
                    let ev_invocation: Option<String> = row.get(4)?;
                    let ev_digest: String = row.get(5)?;
                    let async_outbox_result: bool = row.get(6)?;
                    let is_cross_work_return = matches!(
                        ev_kind.as_str(),
                        "request_reply"
                            | "request_delivery"
                            | "request_joined"
                            | "request_declined"
                            | "request_left"
                            | "requester_message"
                            | "requester_review"
                    );
                    if ev_actor == actor
                        && !is_cross_work_return
                        && !(ev_kind == "tool_result" && async_outbox_result)
                    {
                        continue;
                    }
                    let targeted_package_review = ev_actor != actor
                        && ev_kind == "package_review"
                        && (ev_target == actor
                            || (ev_target == "*"
                                && revisit_kinds
                                    .iter()
                                    .any(|k| matches!(*k, "peer_message" | "result_review"))
                                && package_review_targets_actor_digest(db, &ev_digest, actor)));
                    let incoming_peer_message = ev_actor != actor
                        && (ev_target == actor || targeted_package_review)
                        && store::is_direct_peer_message_kind(ev_kind.as_str());
                    let incoming_room_update = (ev_actor != actor || ev_invocation.is_none())
                        && (ev_target == actor || ev_target == "*")
                        && store::is_room_coordination_kind(ev_kind.as_str());
                    if revisit_kinds.iter().any(|requested| {
                        store::wait_event_matches(
                            requested,
                            ev_kind.as_str(),
                            incoming_peer_message,
                            incoming_room_update,
                            targeted_package_review,
                        )
                    }) {
                        matching = Some(ev_seq);
                        break;
                    }
                }
            }
            feedback = db.query_row(
                &feedback_sql,
                params![actor, revisit_after, revisit_work_norm],
                |r| r.get(0),
            )?;
        }
        let last = record_body["adoptions"].as_array().and_then(|a| a.last());
        let active = last
            .is_some_and(|a| a["model"] == persona.body["model"] && a["epoch"] == persona.body["epoch"]);
        let current_handle = store::Reference {
            kind: "development".into(),
            id: key.clone(),
            revision,
            digest,
        }
        .handle();
        let mut follow_up_ready = Vec::new();
        if active && !is_closed {
            if let (Some(adoption_decision), Some(model), Some(epoch)) = (
                last.and_then(|a| a["decision"].as_str()),
                persona.body["model"].as_str(),
                persona.body["epoch"].as_u64(),
            ) {
                let recorded_uses: BTreeSet<String> = record_body["follow_ups"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f["observation"]["character_use"].as_str().map(str::to_owned))
                    .collect();
                if recent_calls_cache.is_none() {
                    let mut stmt = db.prepare(
                        "SELECT i.id, i.work, uo.bytes,
                                CASE
                                    WHEN deo.bytes IS NOT NULL AND json_valid(CAST(deo.bytes AS TEXT))
                                    THEN json_extract(CAST(deo.bytes AS TEXT), '$.last_event')
                                    ELSE NULL
                                END
                         FROM invocations i
                         JOIN versions v ON v.kind='character_use' AND v.id=i.id AND v.revision=1
                         JOIN objects uo ON uo.digest = v.digest
                         LEFT JOIN heads deh ON deh.kind='decision_effects' AND deh.id=i.id
                         LEFT JOIN objects deo ON deo.digest = deh.digest
                         WHERE i.actor=?1 AND i.state='accepted' AND i.response IS NOT NULL
                           AND json_valid(CAST(uo.bytes AS TEXT))
                           AND json_extract(CAST(uo.bytes AS TEXT), '$.owner') = ?1
                           AND json_extract(CAST(uo.bytes AS TEXT), '$.package') = ?2
                           AND json_extract(CAST(uo.bytes AS TEXT), '$.epoch') = ?3
                         ORDER BY i.rowid DESC LIMIT 12",
                    )?;
                    let raw: Vec<(String, String, Vec<u8>, Option<i64>)> = stmt
                        .query_map(params![actor, model, epoch as i64], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    let mut parsed = Vec::with_capacity(raw.len());
                    for (call, work_id, ubytes, last_event) in raw {
                        if let Ok(usage_body) = serde_json::from_slice::<Value>(&ubytes) {
                            parsed.push((call, work_id, usage_body, last_event));
                        }
                    }
                    recent_calls_cache = Some(parsed);
                }
                for (call, work_id, usage_body, last_event_opt) in
                    recent_calls_cache.as_deref().unwrap_or(&[])
                {
                    if call == adoption_decision {
                        continue;
                    }
                    let usage_handle = format!("character_use:{call}@1");
                    if recorded_uses.contains(&usage_handle) {
                        continue;
                    }
                    if usage_body["owner"] != actor
                        || usage_body["package"] != model
                        || usage_body["epoch"] != json!(epoch)
                    {
                        continue;
                    }
                    let Some(last_event) = *last_event_opt else {
                        continue;
                    };
                    let mut chosen: Option<(String, String)> = None;
                    if let Ok(responses) = experience::responses_to_call(db, actor, work_id, call) {
                        if let Some(resp) = responses.last() {
                            if let Some(exp) = resp["experience"].as_str() {
                                let rel = resp["relation"].as_str().unwrap_or("linked_response");
                                chosen = Some((exp.to_owned(), rel.to_owned()));
                            }
                        }
                    }
                    if chosen.is_none() {
                        let later: Option<(i64, String)> = db
                            .query_row(
                                &later_follow_up_sql,
                                params![actor, work_id, last_event, call],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .optional()?;
                        if let Some((seq, kind)) = later {
                            chosen = Some((format!("experience:event-{seq}@1"), kind));
                        }
                    }
                    if let Some((outcome_handle, relation)) = chosen {
                        follow_up_ready.push(json!({
                            "character_use": &usage_handle,
                            "decision": format!("experience:{call}@1"),
                            "work": work_id,
                            "outcome": &outcome_handle,
                            "relation": relation,
                            "read_together": [&current_handle, &usage_handle, &outcome_handle],
                        }));
                        if follow_up_ready.len() >= 2 {
                            break;
                        }
                    }
                }
            }
        }
        let mut entry = json!({
            "reference": &current_handle,
            "origin_work": record_body["origin_work"],
            "question": detail["question"],
            "disposition": detail["disposition"],
            "revisit": revisit,
            "last_adoption": last.map(|a| json!({
                "candidate": a["candidate"],
                "model": a["model"],
                "epoch": a["epoch"],
                "decision": a["decision"],
                "revision_uses": a["decision"].as_str().map(|id| format!("experience:{id}@1"))
            })),
            "observing_active_model": active,
            "outcome_observations": record_body["follow_ups"].as_array().map_or(0, Vec::len),
            "due_by_time": !is_closed && revisit["at_unix"].as_i64().is_some_and(|t| t <= now_unix),
            "matching_experience": matching.map(|n| format!("experience:event-{n}@1")),
            "later_feedback": feedback.map(|n| format!("experience:event-{n}@1"))
        });
        if !follow_up_ready.is_empty() {
            entry["follow_up_ready"] = json!(follow_up_ready);
        }
        let non_goals = record_body["protected_non_goals"]
            .as_array()
            .or_else(|| detail["protected_non_goals"].as_array());
        if let Some(goals) = non_goals.filter(|g| !g.is_empty()) {
            entry["protected_non_goals"] = json!(goals);
        }
        if detail["disposition"].as_str() != Some("closed_no_change") {
            let reviews = record_body["candidate_reviews"].as_array();
            let adopted_candidates: BTreeSet<&str> = record_body["adoptions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row["candidate"].as_str())
                .collect();
            let candidates: Vec<Value> = candidates_by_question
                .get(&key)
                .into_iter()
                .flatten()
                .filter_map(|(cand, origin_dev)| {
                    if cand["candidate"]
                        .as_str()
                        .is_some_and(|c| adopted_candidates.contains(c))
                    {
                        return None;
                    }
                    let mut cand = cand.clone();
                    if let Some(disp) = reviews.and_then(|rows| {
                        rows.iter()
                            .rev()
                            .find(|r| r["review"]["candidate"] == cand["candidate"])
                            .map(|r| &r["disposition"])
                    }) {
                        if disp.as_str() == Some("rejected") {
                            return None;
                        }
                        cand["reviewed_disposition"] = disp.clone();
                    }
                    if origin_dev != &current_handle {
                        cand["question_changed_since_proposal"] = json!(true);
                    }
                    Some(cand)
                })
                .take(MAX_INDEX_CANDIDATES_PER_QUESTION)
                .collect();
            entry["candidates"] = json!(candidates);
        }
        entries.push(entry);
    }
    Ok(entries)
}

pub(super) fn related_to_use(db: &Connection, usage: &Value) -> Result<Vec<Value>> {
    let Some(owner) = usage["owner"].as_str() else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare(
        "SELECT h.id, h.revision, h.digest, o.bytes
         FROM heads h JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'development'
           AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?1
         ORDER BY h.id",
    )?;
    let rows = stmt
        .query_map([owner], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut related = Vec::new();
    for (id, revision, digest, bytes) in rows {
        let body: Value = serde_json::from_slice(&bytes)?;
        if body["owner"] != usage["owner"] {
            continue;
        }
        let handle = store::Reference {
            kind: "development".into(),
            id,
            revision,
            digest,
        }
        .handle();
        for adoption in body["adoptions"].as_array().into_iter().flatten() {
            if adoption["model"] == usage["package"] && adoption["epoch"] == usage["epoch"] {
                related.push(json!({
                    "current_question": &handle,
                    "adopted_from": adoption["origin"],
                    "candidate": adoption["candidate"],
                    "adoption_decision": adoption["decision"]
                }));
            }
        }
    }
    Ok(related)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_json_array_item_handles_corrupt_bodies_without_panicking() {
        let mut non_object = json!("not an object");
        assert!(append_json_array_item(&mut non_object, "follow_ups", json!({"x": 1})).is_err());

        let mut wrong_field_type = json!({"candidate_reviews": 42});
        append_json_array_item(&mut wrong_field_type, "candidate_reviews", json!({"a": 1}))
            .expect("replace non-array field safely");
        assert_eq!(wrong_field_type["candidate_reviews"], json!([{"a": 1}]));

        let mut missing_field = json!({});
        append_json_array_item(&mut missing_field, "follow_ups", json!({"b": 2}))
            .expect("create missing array field safely");
        assert_eq!(missing_field["follow_ups"], json!([{"b": 2}]));
    }

    #[test]
    fn reflection_signals_accepted_by_experience_basis() {
        let snap: Snapshot = serde_json::from_value(json!({
            "contract_object": "object:contract",
            "invocation": "call-refl-1",
            "persona_revision": 1,
            "participation_revision": 1,
            "work": "w1",
            "actor": "alice",
            "epoch": 1,
            "model": "active-model",
            "cursor": 15,
            "observation_through": 15,
            "data": {
                "tray_2_commission": {
                    "new_events": [],
                    "decision_continuity": {
                        "reflection_signals": {
                            "recent_rejections": 2,
                            "latest_rejection_event": "experience:event-10@1",
                            "failed_workcells": [
                                {"experience": "experience:event-11@1", "task_id": "wt-1"}
                            ],
                            "peer_review_concerns": [
                                {"experience": "experience:event-12@1", "reviewer": "bob"}
                            ],
                            "recent_failed_tool_results": [
                                {"experience": "experience:event-13@1", "tool": "command.run"}
                            ],
                            "consecutive_exploratory_turns": 0
                        }
                    }
                },
                "tray_3_chosen_pages": {
                    "selected_resources": []
                },
                "tray_4_receipt": {}
            },
            "data_order": [],
            "nested_data_order": {},
            "supplied_references": [],
            "tool_names": [],
            "image_blobs": []
        }))
        .expect("deserialize test snapshot");

        assert_eq!(
            experience_basis(&snap, "experience:event-10@1"),
            Some("reflection_signal")
        );
        assert_eq!(
            experience_basis(&snap, "experience:event-11@1"),
            Some("reflection_signal")
        );
        assert_eq!(
            experience_basis(&snap, "experience:event-12@1"),
            Some("reflection_signal")
        );
        assert_eq!(
            experience_basis(&snap, "experience:event-13@1"),
            Some("reflection_signal")
        );
        assert_eq!(experience_basis(&snap, "experience:event-99@1"), None);

        // Context recovery disables reflection_signals supply basis.
        let mut recovery_snap = snap;
        recovery_snap.data["tray_4_receipt"]["context_recovery"] = json!({"active": true});
        assert_eq!(
            experience_basis(&recovery_snap, "experience:event-10@1"),
            None
        );
    }

    #[test]
    fn revisit_on_events_alias_matches_peer_message_and_excludes_self_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut peer_msg_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "kind": "task", "phase": "open"}),
                None,
            )?;
            store::write(
                tx,
                "persona",
                "alice",
                0,
                &json!({
                    "id": "alice",
                    "label": "Alice",
                    "seed": "methodical",
                    "seed_author": "operator",
                    "model": "model-e1",
                    "epoch": 1,
                    "lifecycle": "active"
                }),
                None,
            )?;
            store::write(
                tx,
                "persona",
                "bob",
                0,
                &json!({
                    "id": "bob",
                    "label": "Bob",
                    "seed": "collaborative",
                    "seed_author": "operator",
                    "model": "model-bob",
                    "epoch": 1,
                    "lifecycle": "active"
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &json!({"persona": "alice", "work": "w1", "accepted": true, "declined": false}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "operator",
                "alice",
                "invitation",
                &json!({"contribution": "help"}),
                None,
            )?;
            let after_accept = store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true, "commitment": "build", "reason": "ready"}),
                Some("call-accept"),
            )?;
            store::write(
                tx,
                "development",
                "q-peer-alias",
                0,
                &json!({
                    "owner": "alice",
                    "origin_work": "w1",
                    "origin_decision": "call-accept",
                    "origin_experiences": [],
                    "adoptions": [],
                    "revisit_after_event": after_accept,
                    "interpretation": {
                        "question": "Check whether peer feedback clarifies scope",
                        "disposition": "awaiting_evidence",
                        "revisit": {
                            "condition": "When a peer sends a clarifying message",
                            "on_events": ["peer_message"],
                            "work": "w1"
                        }
                    }
                }),
                Some("call-accept"),
            )?;
            // Self-authored message from alice must NOT trigger matching_experience.
            store::event(
                tx,
                "w1",
                "alice",
                "bob",
                "message",
                &json!({"text": "Sending a note to Bob"}),
                Some("call-self-msg"),
            )?;
            Ok(())
        })
        .expect("create store");

        // Validate unknown revisit.on_events filters are rejected by normalize_revisit.
        let bad_revisit = Revisit {
            condition: "When custom thing happens".to_owned(),
            at_unix: None,
            event_kind: None,
            on_events: vec!["not_a_known_filter".to_owned()],
            work: Some("w1".to_owned()),
        };
        assert!(
            normalize_revisit(&store.db, "alice", &bad_revisit).is_err(),
            "unknown revisit.on_events filter must be rejected"
        );
        let good_revisit = Revisit {
            condition: "When a peer sends a clarifying message".to_owned(),
            at_unix: None,
            event_kind: None,
            on_events: vec!["peer_message".to_owned()],
            work: Some("w1".to_owned()),
        };
        assert!(normalize_revisit(&store.db, "alice", &good_revisit).is_ok());

        // Self-authored message must not match.
        let before = index(&store.db, "alice").expect("index before peer message");
        assert_eq!(before.len(), 1);
        assert!(
            before[0]["matching_experience"].is_null(),
            "self-authored message must not trigger matching_experience: {}",
            before[0]
        );

        // Incoming peer `message` (kind = "message") must match `on_events: ["peer_message"]`.
        let mut store = store;
        store
            .transaction(|tx| {
                peer_msg_seq = store::event(
                    tx,
                    "w1",
                    "bob",
                    "alice",
                    "message",
                    &json!({"text": "Clarifying the exact interface scope"}),
                    Some("call-bob-msg"),
                )?;
                Ok(())
            })
            .expect("insert peer message");

        let after = index(&store.db, "alice").expect("index after peer message");
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0]["matching_experience"],
            json!(format!("experience:event-{peer_msg_seq}@1")),
            "revisit.on_events: [\"peer_message\"] must match incoming peer message event"
        );
    }
}
