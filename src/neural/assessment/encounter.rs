//! Project information *in the recorded input*, not today's files, process logs,
//! appraisal hypothesis, candidate, original response or subsequent observations.
use crate::neural::{
    context::{Snapshot, SuppliedResource},
    failure, protocol::PendingResume, tray, Result,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// The state on entry is not the decision that followed. A resume is addressed
/// permission for a choice, not a new brief, a matched wait signal, or a peer's
/// private instruction. Only project what was in the authenticated input.
pub(super) fn decision_position(snapshot: &Snapshot, scenario: &mut Value) -> Result<()> {
    let data = &snapshot.data;
    let part = tray::participation(data);
    // In particular, being invited and already having agreed to a contribution
    // are different occasions. A peer's visible commitment is not an assignment.
    let membership = |actor: &str, view: &Value| {
        let mut entry = json!({"persona":actor});
        for key in ["accepted", "declined", "departure", "closed_by_activity", "commitment"] {
            if let Some(value) = view.get(key) { entry[key] = value.clone(); }
        }
        entry
    };
    let mut members = Vec::new();
    if part["accepted"].is_boolean() { members.push(membership(&snapshot.actor, part)); }
    for peer in tray::peers_or_participants(data) {
        if let Some(other) = peer["persona"].as_str().filter(|id| *id != snapshot.actor) {
            members.push(membership(other, peer));
        }
    }
    if !members.is_empty() { scenario["participants_at_decision"] = json!(members); }
    if let Some(previous) = part.get("continuation").filter(|p| p.is_object()) {
        scenario["prior_continuation"] = previous.clone();
    }
    if let Some(pending) = part.get("pending_resume").filter(|p| !p.is_null()) {
        let request: PendingResume = serde_json::from_value(pending.clone())?;
        let mut notices = tray::new_events(data)
            .iter()
            .filter(|e| e["experience"] == request.event);
        let e = notices.next().ok_or_else(|| failure("Resume request absent from the frozen inbox"))?;
        if notices.next().is_some()
            || e["kind"] != "explicit_resume"
            || !e["invocation"].is_null()
            || e["target"] != snapshot.actor
            || e["actor"] != request.requested_by
            || !e["body"]["reason"].is_string()
        {
            return Err(failure("Resume notice differs from this participant's frozen permission"));
        }
        scenario["permission_to_decide_again"] = json!({
            "experience":e["experience"], "from":e["actor"], "to":e["target"],
            "time":e["created"], "record":e["body"]
        });
    }
    // A register edition or a peer settling can matter even with no new
    // message. Do not resolve an address to today's status or a report body.
    for field in ["open_human_requests", "followed_peer_choices"] {
        let value = tray::commission_field(data, field);
        if !value.is_null() { scenario[field] = value.clone(); }
    }
    let outside = tray::outside_steps(data);
    for field in ["followed_editions", "unchanged_followed", "followed_comparison_unavailable_count", "status_unavailable_count"] {
        if let Some(value) = outside.get(field) {
            scenario["outside_step_status"][field] = value.clone();
        }
    }
    Ok(())
}

const PEER_REPORT: &str = "peer_report_to_user";

/// Select just the attributed envelope from the authenticated frozen input.
/// Unlike opening a raw object, this grants no access to the sender's history,
/// reply parent or attachments; it does not even look them up.
pub(super) fn peer_reports(snapshot: &Snapshot) -> impl Iterator<Item = SuppliedResource<'_>> {
    tray::peers_or_participants(&snapshot.data)
        .iter()
        .filter_map(|participant| {
        let note = &participant["latest_user_communication"];
        let author = participant["persona"].as_str()?;
        let seq = note["event"].as_i64()?;
        (author != snapshot.actor && note["author"] == author
            && seq > 0 && seq <= snapshot.observation_through
            && matches!(note["kind"].as_str(), Some("reply" | "message"))
            && note["reference"].as_str()?.starts_with("object:")
            && note["record"]["text"].is_string() && note["body_not_supplied"] != true)
            .then_some(SuppliedResource { via: PEER_REPORT, value: note, shared_metadata: None })
    })
}

pub(super) fn attribute_view(item: &SuppliedResource<'_>, view: &mut Value) {
    if item.via == PEER_REPORT {
        view["via"] = json!(PEER_REPORT);
        view["from"] = item.value["author"].clone();
        view["to"] = json!("user");
    }
}

/// An observed exit and its streams can be the evidence on which the historical
/// choice turned. Preserve an excerpt as an excerpt. In particular, never open a
/// stream handle here: a source can be binary, partial or reference-only.
pub(super) fn command_results(snapshot: &Snapshot) -> Vec<Value> {
    tray::new_events(&snapshot.data)
        .iter()
        .filter_map(|event| {
            if event["kind"] != "tool_result" || event["body"]["tool"] != "command.local" {
                return None;
            }
            let supplied = &event["supplied_result"];
            let run = &supplied["result"];
            if run["format"] != "local-project-run-v1" {
                return None;
            }
            let mut entry = json!({"experience":event["experience"],"receipt":supplied["receipt"],
            "time":event["created"],"actor":event["actor"]});
            for field in [
                "operation",
                "argv0",
                "process_started",
                "exit_code",
                "signal",
                "timed_out",
                "cancelled",
                "success",
                "error",
                "stdout",
                "stderr",
            ] {
                if let Some(value) = run.get(field) {
                    entry[field] = value.clone();
                }
            }
            if run["receiving"].is_object() {
                entry["receiving"] = run["receiving"].clone();
                entry["checking_work"] = run["work"].clone();
                if let Some(files) = run["files_supplied"].as_object() {
                    entry["files_staged"] = json!(files.len());
                }
                if let Some(environment) = run["host"].get("receiving_environment") {
                    entry["receiving_environment"] = environment.clone();
                }
            }
            Some(entry)
        })
        .collect()
}

/// Two separately addressed observations can describe the same execution. A
/// command return can contain an entire requested stream while the issuer's
/// notice contains only the original excerpt. Never borrow one for the other.
fn execution<'a>(
    event: &'a Value,
    receipt: &'a Value,
) -> Option<(&'a str, &'a str, &'a str, &'a str)> {
    Some((
        event["invocation"].as_str()?,
        event["body"]["effect"].as_str()?,
        event["body"]["result"].as_str()?,
        receipt.as_str()?,
    ))
}

pub(super) fn edition_feedback(snapshot: &Snapshot) -> crate::neural::Result<Vec<Value>> {
    use crate::neural::{commands::local, failure};
    use std::collections::BTreeMap;
    let mut own_returns = BTreeMap::new();
    let mut observations = Vec::new();
    for event in tray::new_events(&snapshot.data) {
        let notice = &event["body"];
        let supplied = &event["supplied_result"];
        let run = &supplied["result"];
        if event["kind"] == "tool_result"
            && notice["tool"] == "command.local"
            && event["actor"] == snapshot.actor
            && event["target"] == snapshot.actor
            && run["format"] == "local-project-run-v1"
            && run["work"] == snapshot.work
            && run["actor"] == snapshot.actor
            && run["invocation"] == event["invocation"]
            && run["operation"] == notice["operation"]
            && run["receiving"].is_object()
        {
            if let Some(key) = execution(event, &supplied["receipt"]) {
                // Competing observations cannot identify a unique tool return.
                own_returns
                    .entry(key)
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(event));
            }
        }
        if !matches!(
            event["kind"].as_str(),
            Some("delivery_check" | "package_review")
        ) {
            continue;
        }
        let mut item = json!({"kind":event["kind"],"experience":event["experience"],"from":event["actor"],
            "to":event["target"],"invocation":event["invocation"],"time":event["created"],"notice":notice});
        if event["kind"] == "package_review" {
            // Some inputs had only the criterion, verdict and review address.
            // Today's verified subject or full finding is not part of that notice.
            if let Some(subject) = event.get("reviewed_subject") {
                item["reviewed_subject"] = subject.clone();
            }
        } else {
            if event["target"] != snapshot.actor && event["target"] != "*" {
                return Err(failure("Receiving notice addressed to another persona"));
            }
            // Even a notice with no supplied stream body can identify the
            // exact same execution. Matching a program or delivery cannot.
            if let Some(prior) =
                execution(event, &notice["receipt"]).and_then(|k| own_returns.get(&k))
            {
                let prior = prior
                    .ok_or_else(|| failure("Ambiguous tool returns for the receiving notice"))?;
                let subject = &prior["supplied_result"]["result"]["receiving"];
                if event["actor"] != snapshot.actor
                    || notice["checking_work"] != snapshot.work
                    || ["delivery", "dispatch", "purpose"]
                        .iter()
                        .any(|&f| notice[f] != subject[f])
                {
                    return Err(failure(
                        "Receiving notice differs from the paired command return",
                    ));
                }
                item["same_run_as"] = prior["experience"].clone();
            }
            let Some(result) = event.get("supplied_result") else {
                observations.push(item);
                continue;
            };
            let digest = crate::store::sha256_bytes(&serde_json::to_vec(result)?);
            let bound = notice["effect"]
                .as_str()
                .zip(serde_json::from_value::<local::Receiving>(run["receiving"].clone()).ok())
                .is_some_and(|(effect, subject)| {
                    local::receiving_notice(&subject, effect, supplied, &digest) == *notice
                });
            if !bound
                || !supplied["receipt"].is_string()
                || run["format"] != "local-project-run-v1"
                || run["invocation"] != event["invocation"]
                || run["actor"] != event["actor"]
            {
                return Err(failure(
                    "The supplied receiving result does not match its addressed notice",
                ));
            }
            item["operation"] = run["operation"].clone();
            for stream in ["stdout", "stderr"] {
                if let Some(view) = run.get(stream) {
                    item["streams"][stream] = view.clone();
                }
            }
        }
        observations.push(item);
    }
    Ok(observations)
}

/// This index goes to the author of the comparison, never to its arms. Pointers
/// to unseen bytes do not turn into read authority or a fresh resource fetch.
pub(super) fn resource_choices(supplied: &[SuppliedResource<'_>]) -> Vec<Value> {
    let mut choices = Vec::new();
    for item in supplied {
        let body = item.value;
        let mut choice = json!({"reference":body["reference"],"via":item.via});
        attribute_view(item, &mut choice);
        for field in ["range", "bytes", "mime", "image_blob"] {
            if let Some(value) = body.get(field) {
                choice[field] = value.clone();
            }
        }
        if !choices.contains(&choice) {
            choices.push(choice);
        }
    }
    choices
}

fn event_sequence(experience: &Value) -> Option<u64> {
    experience
        .as_str()
        .and_then(|s| s.strip_prefix("experience:event-"))
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|n| n.parse::<u64>().ok())
}

fn sanitize_workcell_artifacts(artifacts: &Value) -> Vec<Value> {
    let Some(items) = artifacts.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(raw) => {
                let trimmed = raw.trim();
                if !trimmed.is_empty()
                    && !super::is_isolated_leak_prefix(trimmed)
                    && !crate::secret_hygiene::is_sensitive_workspace_filename(trimmed)
                {
                    out.push(json!({ "path": trimmed }));
                }
            }
            Value::Object(obj) => {
                if ["path", "file"].iter().any(|k| {
                    obj.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(crate::secret_hygiene::is_sensitive_workspace_filename)
                }) {
                    continue;
                }
                let mut clean = serde_json::Map::new();
                for key in ["path", "file", "name", "title", "kind", "mime", "sha256"] {
                    if let Some(s) = obj
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !super::is_isolated_leak_prefix(s))
                    {
                        clean.insert(key.to_owned(), json!(s));
                    }
                }
                if let Some(bytes) = obj.get("bytes").and_then(Value::as_u64) {
                    clean.insert("bytes".to_owned(), json!(bytes));
                }
                for ref_key in ["content_reference", "reference"] {
                    if let Some(r) = obj
                        .get(ref_key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !super::is_isolated_leak_prefix(s))
                    {
                        clean.insert(ref_key.to_owned(), json!(r));
                    }
                }
                if !clean.is_empty() {
                    out.push(Value::Object(clean));
                }
            }
            _ => {}
        }
    }
    out
}

/// Project allowlisted metadata from frozen `delegated_task_completed` events
/// observed in the inbox or explicitly supplied resources. Never opens live
/// database rows, disk files, or artifact bodies.
pub(super) fn workcell_completions(
    snapshot: &Snapshot,
    supplied: &[SuppliedResource<'_>],
) -> Vec<Value> {
    let project_entry = |experience: &str,
                         from: &Value,
                         to: &Value,
                         time: &Value,
                         via: &str,
                         result_reference: Option<String>,
                         body: &Value|
     -> Value {
        let mut entry = json!({
            "experience": experience,
            "from": from,
            "to": to,
            "time": time,
            "via": via,
        });
        if let Some(res_ref) = result_reference.filter(|r| !super::is_isolated_leak_prefix(r)) {
            entry["result_reference"] = json!(res_ref);
        }
        for field in [
            "task_id",
            "surface",
            "execution_surface",
            "execution_transport",
            "failover_reason",
            "status",
            "effective_model",
            "effective_model_name",
            "summary",
            "completed_at",
        ] {
            if let Some(value) = body.get(field).filter(|v| !v.is_null()) {
                entry[field] = value.clone();
            }
        }
        if let Some(artifacts) = body.get("artifacts") {
            let sanitized = sanitize_workcell_artifacts(artifacts);
            if !sanitized.is_empty() {
                entry["artifacts"] = json!(sanitized);
            }
        }
        entry
    };

    let mut entries = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for event in tray::new_events(&snapshot.data) {
        if event["kind"] != "delegated_task_completed" || !event["body"].is_object() {
            continue;
        }
        let Some(address) = event["experience"].as_str() else {
            continue;
        };
        if !seen.insert(address.to_owned()) {
            continue;
        }
        let result_ref = event["digest"]
            .as_str()
            .filter(|d| !d.is_empty())
            .map(|d| format!("object:{d}"))
            .or_else(|| {
                event["source"]
                    .as_str()
                    .filter(|s| s.starts_with("object:"))
                    .map(str::to_owned)
            })
            .or_else(|| {
                event["body"]["result_reference"]
                    .as_str()
                    .filter(|s| s.starts_with("object:"))
                    .map(str::to_owned)
            });
        entries.push(project_entry(
            address,
            &event["actor"],
            &event["target"],
            &event["created"],
            "inbox",
            result_ref,
            &event["body"],
        ));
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
            && record["kind"] == "delegated_task_completed"
            && record["body"].is_object()
            && seen.insert(address.to_owned())
        {
            let result_ref = record["source"]
                .as_str()
                .filter(|s| s.starts_with("object:"))
                .map(str::to_owned)
                .or_else(|| {
                    record["digest"]
                        .as_str()
                        .filter(|d| !d.is_empty())
                        .map(|d| format!("object:{d}"))
                })
                .or_else(|| {
                    record["body"]["result_reference"]
                        .as_str()
                        .filter(|s| s.starts_with("object:"))
                        .map(str::to_owned)
                });
            entries.push(project_entry(
                address,
                &record["actor"],
                &record["target"],
                &record["time"],
                "supplied_resource",
                result_ref,
                &record["body"],
            ));
        }
    }
    entries.sort_by_key(|e| (e["time"].as_i64(), event_sequence(&e["experience"])));
    entries
}

/// Project allowlisted metadata from frozen `decision_rejected` events observed
/// in the inbox or explicitly supplied resources, omitting `rejected_response`,
/// `invocation`, and retry-schedule fields, and skipping character-leaking reasons.
pub(super) fn runtime_rejections(
    snapshot: &Snapshot,
    supplied: &[SuppliedResource<'_>],
) -> Vec<Value> {
    let project_entry = |experience: &str,
                         from: &Value,
                         to: &Value,
                         time: &Value,
                         via: &str,
                         body: &Value|
     -> Option<Value> {
        let reason = body["reason"].as_str()?;
        if super::rejection_reason_has_character_leak(reason) {
            return None;
        }
        if body["pause_reason"]
            .as_str()
            .is_some_and(super::rejection_reason_has_character_leak)
        {
            return None;
        }
        let mut entry = json!({
            "experience": experience,
            "from": from,
            "to": to,
            "time": time,
            "via": via,
            "reason": reason,
        });
        for field in [
            "effects_adopted",
            "consecutive_rejections",
            "same_reason_streak",
            "auto_paused",
        ] {
            if let Some(value) = body.get(field).filter(|v| !v.is_null()) {
                entry[field] = value.clone();
            }
        }
        if let Some(pause_reason) = body["pause_reason"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            entry["pause_reason"] = json!(pause_reason);
        }
        Some(entry)
    };

    let mut entries = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for event in tray::new_events(&snapshot.data) {
        if event["kind"] != "decision_rejected"
            || event["actor"] != "runtime"
            || event["target"] != snapshot.actor
            || !event["body"].is_object()
        {
            continue;
        }
        let Some(address) = event["experience"].as_str() else {
            continue;
        };
        if !seen.insert(address.to_owned()) {
            continue;
        }
        if let Some(entry) = project_entry(
            address,
            &event["actor"],
            &event["target"],
            &event["created"],
            "inbox",
            &event["body"],
        ) {
            entries.push(entry);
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
            && record["kind"] == "decision_rejected"
            && record["actor"] == "runtime"
            && record["target"] == snapshot.actor
            && record["body"].is_object()
            && seen.insert(address.to_owned())
        {
            if let Some(entry) = project_entry(
                address,
                &record["actor"],
                &record["target"],
                &record["time"],
                "supplied_resource",
                &record["body"],
            ) {
                entries.push(entry);
            }
        }
    }
    entries.sort_by_key(|e| (e["time"].as_i64(), event_sequence(&e["experience"])));
    entries
}
