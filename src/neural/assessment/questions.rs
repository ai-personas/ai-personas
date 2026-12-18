//! The person's own inquiry can already be on the desk when a choice opens.
//! Reproduce the cue they received, not a fresh search, the contents of its
//! links, today's interpretation, or the package active in the original run.
use crate::neural::{context::Snapshot, failure, store, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

fn fields(row: &Value, keys: &[&str]) -> Value {
    let mut view = json!({});
    for &key in keys {
        if let Some(value) = row.get(key) {
            view[key] = value.clone();
        }
    }
    view
}

// Only use the immutable edition to check provenance. Never hydrate a cue
// from this body: an earlier input sometimes supplied only the condition.
fn edition(db: &Connection, owner: &str, row: &Value, key: &str) -> Result<Value> {
    let address = row[key]
        .as_str()
        .filter(|s| s.starts_with("development:"))
        .ok_or_else(|| failure("Missing exact question in the frozen cue"))?;
    let q = store::exact(db, address)?;
    if q.reference.handle() != address
        || q.body["owner"] != owner
        || row
            .get("origin_work")
            .is_some_and(|w| w != &q.body["origin_work"])
    {
        return Err(failure(
            "Frozen question cue differs from its owner's edition",
        ));
    }
    Ok(q.body)
}

fn rows(value: &Value, f: impl Fn(&Value) -> Result<Value>) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let items = value
        .as_array()
        .ok_or_else(|| failure("Expected a list of frozen question cues"))?;
    Ok(Value::Array(items.iter().map(f).collect::<Result<_>>()?))
}

// A forecast was sometimes withheld, even though the question itself was
// shown. Do not reconstruct it from an available edition in that case.
fn forecast(shown: &Value, q: &Value, address: &Value) -> Result<Value> {
    if shown.is_null() {
        return Ok(Value::Null);
    }
    let keys = [
        "prediction",
        "your_finding_then",
        "interpreting_choice",
        "read_together",
    ];
    if shown["status"] == "unavailable" && keys.iter().all(|&k| shown.get(k).is_none()) {
        return Ok(fields(shown, &["status", "reason"]));
    }
    let note = &q["interpretation"]["question_observation"];
    let writer = q["question_observations"]
        .as_array()
        .and_then(|v| v.last())
        .and_then(|last| last["interpretation_decision"].as_str());
    if shown.get("status").is_some()
        || !shown["prediction"].is_string()
        || shown["prediction"] != q["interpretation"]["prediction"]
        || shown["your_finding_then"] != note["finding"]
        || !writer.is_some_and(|id| shown["interpreting_choice"] == format!("experience:{id}@1"))
        || shown["read_together"] != json!([address, note["application"], note["outcome"]])
    {
        return Err(failure(
            "Frozen forecast differs from the owner's interpreted application",
        ));
    }
    Ok(fields(shown, &keys))
}

fn cue(db: &Connection, owner: &str, row: &Value) -> Result<Value> {
    let q = edition(db, owner, row, "reference")?;
    let detail = &q["interpretation"];
    for (key, expected) in [
        ("question", &detail["question"]),
        ("condition", &detail["revisit"]["condition"]),
        ("revisit", &detail["revisit"]),
        ("disposition", &detail["disposition"]),
    ] {
        if row.get(key).is_some_and(|value| value != expected) {
            return Err(failure(
                "Frozen question or revisit condition differs from its edition",
            ));
        }
    }
    // Do not copy the ordinary model-monitoring fields (e.g. last_adoption
    // and observing_active_model), or the host's instructions on using cues.
    let mut view = fields(
        row,
        &[
            "reference",
            "origin_work",
            "question",
            "condition",
            "revisit",
            "disposition",
            "due_by_time",
            "matching_experience",
            "later_feedback",
            "application_count",
            "outcome_observations",
        ],
    );
    for key in ["your_plan", "behavioral_plan"] {
        if let Some(plan) = row.get(key) {
            if !plan.is_null() && !plan.is_object() {
                return Err(failure("Frozen personal plan differs from its edition"));
            }
            let shown = fields(
                plan,
                &[
                    "when",
                    "approach",
                    "alternative",
                    "watch_for",
                    "preserve",
                    "scope",
                    "origin",
                    "outcome",
                    "decision",
                ],
            );
            if shown
                .as_object()
                .into_iter()
                .flatten()
                .any(|(k, v)| v != &q["behavioral_plan"][k])
            {
                return Err(failure("Frozen personal plan differs from its edition"));
            }
            view[key] = if plan.is_null() { Value::Null } else { shown };
        }
    }
    if let Some(shown) = row.get("latest_application") {
        view["latest_application"] = if shown.is_null() {
            Value::Null
        } else {
            fields(shown, &["work", "application"])
        };
    }
    if let Some(shown) = row.get("after_your_observation") {
        view["after_your_observation"] = forecast(shown, &q, &row["reference"])?;
    }
    if row["disposition_subject"]["kind"] == "practice_application" {
        let shown = fields(
            &row["disposition_subject"],
            &["kind", "application", "outcome"],
        );
        if shown
            .as_object()
            .into_iter()
            .flatten()
            .any(|(k, v)| v != &q["disposition_subject"][k])
        {
            return Err(failure(
                "Frozen disposition subject differs from its edition",
            ));
        }
        view["disposition_subject"] = shown;
    }
    if let Some(pending) = row.get("pending_responses") {
        view["pending_responses"] = rows(pending, |p| {
            if let Some(bundle) = p.get("read_together") {
                if bundle != &json!([row["reference"], p["application"], p["experience"]]) {
                    return Err(failure("Pending response addresses differ from the frozen question and application"));
                }
            }
            Ok(fields(
                p,
                &[
                    "application",
                    "work",
                    "experience",
                    "sequence",
                    "author",
                    "relation",
                    "target",
                    "read_together",
                ],
            ))
        })?;
    }
    Ok(view)
}

pub(super) fn project(db: &Connection, s: &Snapshot) -> Result<Option<Value>> {
    let development = crate::neural::tray::development_view(&s.data);
    let mut view = fields(development, &["open_count"]);
    for key in ["items", "personal_reminders", "revisit_cues"] {
        if let Some(items) = development.get(key) {
            view[key] = rows(items, |r| cue(db, &s.actor, r))?;
        }
    }
    if let Some(one) = development.get("recent_personal_reminder") {
        view["recent_personal_reminder"] = if one.is_null() {
            Value::Null
        } else {
            cue(db, &s.actor, one)?
        };
    }
    if let Some(items) = development.get("later_feedback") {
        view["later_feedback"] = rows(items, |r| {
            edition(db, &s.actor, r, "question")?;
            Ok(fields(r, &["question", "origin_work", "experience"]))
        })?;
    }
    if view.as_object().is_none_or(|v| v.is_empty()) {
        return Ok(None);
    }
    view["owner"] = json!(s.actor);
    Ok(Some(view))
}
