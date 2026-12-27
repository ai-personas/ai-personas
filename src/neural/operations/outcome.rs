//! Outcome editions retain the author's intent and the responsibility chain.
//! A local operation ID denotes this write, not the mutable outcome head.
use super::{check_references_with_supplied, failure, id, store, tools, Result, Snapshot};
use rusqlite::Connection;
use serde_json::{json, Value};

/// Normalize an outcome identifier supplied by a persona when updating an
/// existing outcome: trim whitespace, strip an optional `"outcome:"` prefix,
/// and strip an optional `"@<digits>"` revision suffix so both bare IDs
/// (`"outcome-abc123def456"`) and full handles (`"outcome:outcome-abc123def456@2"`)
/// resolve cleanly.
fn normalize_outcome_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("outcome:").unwrap_or(trimmed);
    let bare = match without_prefix.rsplit_once('@') {
        Some((head, rev)) if !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => without_prefix,
    };
    bare.trim().to_owned()
}

fn parse_outcome_handle_revision(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("outcome:").unwrap_or(trimmed);
    let (_, rev) = without_prefix.rsplit_once('@')?;
    if rev.is_empty() || !rev.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rev.parse::<i64>().ok().filter(|&n| n >= 1)
}

pub(crate) fn is_substantive_remaining_text(r: &str) -> bool {
    !matches!(
        r.trim().to_ascii_lowercase().as_str(),
        "" | "none" | "n/a" | "na" | "null" | "nothing" | "-"
    )
}

fn normalize_outcome_id_and_rev(change: &mut tools::Outcome) {
    if let Some(raw) = change.id.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            change.id = None;
            return;
        }
        if change.expected_revision.is_none() {
            change.expected_revision = parse_outcome_handle_revision(trimmed);
        }
        let normalized = normalize_outcome_id(trimmed);
        change.id = Some(normalized);
    }
}

fn normalize_outcome_change(change: &mut tools::Outcome) {
    normalize_outcome_id_and_rev(change);
    change
        .remaining
        .retain(|r| is_substantive_remaining_text(r));
}

fn body(
    snapshot: &Snapshot,
    operation: &str,
    change: &tools::Outcome,
    previous: Option<&store::Record>,
) -> Result<Value> {
    let mut value = serde_json::to_value(change)?;
    value["owner"] = json!(snapshot.actor);
    value["work"] = json!(snapshot.work);
    value["origin_decision"] = json!(snapshot.invocation);
    value["origin_operation"] = json!(operation);
    match (change.id.as_ref(), change.expected_revision, previous) {
        (None, None, None) => value["original_author"] = json!(snapshot.actor),
        (Some(key), Some(n), Some(prior)) => {
            if prior.reference.kind != "outcome"
                || prior.reference.id != *key
                || prior.reference.revision != n
            {
                return Err(failure("Outcome changed; use its current exact revision"));
            }
            if prior.body["owner"] != snapshot.actor || prior.body["work"] != snapshot.work {
                return Err(failure("cannot change another persona's outcome"));
            }
            value["prior_outcome"] = json!(prior.reference.handle());
            value["original_author"] = prior
                .body
                .get("original_author")
                .unwrap_or(&prior.body["owner"])
                .clone();
            for field in [
                "accepted_handoff",
                "accepted_responsibility",
                "released_by_departure",
                "released_by_dissolution",
            ] {
                if let Some(earlier) = prior.body.get(field) {
                    value[field] = earlier.clone();
                }
            }
        }
        _ => {
            return Err(failure(
                "outcome update needs both id and expected_revision",
            ))
        }
    }
    Ok(value)
}

pub(super) fn record(
    db: &Connection,
    snapshot: &Snapshot,
    operation: &str,
    mut change: tools::Outcome,
) -> Result<Value> {
    normalize_outcome_change(&mut change);
    check_references_with_supplied(
        db,
        Some(snapshot.actor.as_str()),
        &change.evidence,
        &snapshot.supplied_references,
    )?;
    for reference in &change.artifacts {
        if !reference.starts_with("asset:") {
            return Err(failure(format!("work.outcome.artifacts requires exact asset:id@revision references; {reference:?} is not an asset reference (put object references in evidence, or use artifacts=[] when there are no assets).")));
        }
        let asset = store::exact(db, reference).map_err(|error| {
            failure(format!(
                "Invalid work.outcome.artifacts reference {reference:?}: {error}"
            ))
        })?;
        if asset.reference.handle() != *reference {
            return Err(failure(
                "Use the canonical exact asset revision in work.outcome.artifacts",
            ));
        }
    }
    let (key, revision, previous) = match (&change.id, change.expected_revision) {
        (None, None) => {
            if change.state == tools::OutcomeState::Withdrawn {
                return Err(failure(
                    "Cannot create a new outcome in withdrawn state; withdraw only an existing outcome you own by supplying its id and expected_revision",
                ));
            }
            (id("outcome")?, 0, None)
        }
        (Some(key), Some(n)) => (key.clone(), n, Some(store::required(db, "outcome", key)?)),
        _ => {
            return Err(failure(
                "outcome update needs both id and expected_revision",
            ))
        }
    };
    let value = body(snapshot, operation, &change, previous.as_ref())?;
    if change.state != tools::OutcomeState::Withdrawn && change.description.trim().is_empty() {
        return Err(failure("work.outcome requires a non-empty description"));
    }
    if change.state == tools::OutcomeState::ClaimedComplete && !change.remaining.is_empty() {
        return Err(failure(
            "An outcome with state \"claimed_complete\" must have an empty remaining list (use state \"partial\" or \"open\" while work remains)",
        ));
    }
    if change.state == tools::OutcomeState::Withdrawn {
        if change.description.trim().is_empty() {
            return Err(failure(
                "When withdrawing an outcome, provide a non-empty description explaining why it was withdrawn or superseded",
            ));
        }
        if !change.remaining.is_empty() {
            return Err(failure(
                "When withdrawing an outcome, leave remaining empty and note any details in description or evidence",
            ));
        }
        if let Some(offer) = crate::neural::handoff::offers(db, Some(&snapshot.work))?
            .into_iter()
            .find(|offer| {
                offer["state"] == "offered"
                    && offer["outcome_id"].as_str() == Some(key.as_str())
                    && (offer["from"].as_str() == Some(snapshot.actor.as_str())
                        || offer["basis_current"] == true)
            })
        {
            let offer_ref = offer["reference"].as_str().unwrap_or("handoff");
            return Err(failure(format!(
                "Withdraw open handoff offer {offer_ref} before withdrawing this outcome"
            )));
        }
    }
    let edition = store::write(
        db,
        "outcome",
        &key,
        revision,
        &value,
        Some(&snapshot.invocation),
    )?;
    store::event(
        db,
        &snapshot.work,
        &snapshot.actor,
        "*",
        "outcome_changed",
        &json!({
            "reference": edition.handle(),
            "description": change.description,
            "state": change.state,
            "owner": snapshot.actor,
        }),
        Some(&snapshot.invocation),
    )?;
    Ok(json!({"reference":edition.handle()}))
}

pub(in crate::neural) fn matches(
    db: &Connection,
    snapshot: &Snapshot,
    op: &super::Operation,
    edition: &store::Record,
) -> Result<bool> {
    let r = &edition.reference;
    if r.kind != "outcome" || r.revision < 1 {
        return Ok(false);
    }
    let raw_change: tools::Outcome = serde_json::from_value(op.input.clone())?;
    let mut normalized = raw_change.clone();
    normalize_outcome_change(&mut normalized);
    let prior = match r.revision {
        1 if normalized.id.is_none() && normalized.expected_revision.is_none() => None,
        n if n > 1
            && normalized.id.as_ref() == Some(&r.id)
            && normalized.expected_revision == Some(n - 1) =>
        {
            Some(store::exact(db, &format!("outcome:{}@{}", r.id, n - 1))?)
        }
        _ => return Ok(false),
    };
    if body(snapshot, &op.id, &normalized, prior.as_ref())? == edition.body {
        return Ok(true);
    }
    // Fall back to id/revision-only normalization so historical SQLite records
    // written before non-substantive `remaining` stripping stay audit-compatible.
    let mut legacy = raw_change;
    normalize_outcome_id_and_rev(&mut legacy);
    Ok(body(snapshot, &op.id, &legacy, prior.as_ref())? == edition.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_outcome(id: Option<&str>, expected_revision: Option<i64>) -> tools::Outcome {
        tools::Outcome {
            id: id.map(str::to_owned),
            expected_revision,
            description: "Deliver slice A".to_owned(),
            state: tools::OutcomeState::Open,
            artifacts: Vec::new(),
            evidence: Vec::new(),
            remaining: vec!["finish tests".to_owned()],
            assumptions: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn normalize_outcome_id_treats_blank_and_whitespace_as_none() {
        let mut empty = sample_outcome(Some(""), None);
        normalize_outcome_id_and_rev(&mut empty);
        assert_eq!(empty.id, None);
        assert_eq!(empty.expected_revision, None);

        let mut spaces = sample_outcome(Some("   \t\n "), None);
        normalize_outcome_id_and_rev(&mut spaces);
        assert_eq!(spaces.id, None);
        assert_eq!(spaces.expected_revision, None);

        let mut handle = sample_outcome(Some("  outcome:outcome-abc123def456@2  "), None);
        normalize_outcome_id_and_rev(&mut handle);
        assert_eq!(handle.id.as_deref(), Some("outcome-abc123def456"));
        assert_eq!(handle.expected_revision, Some(2));
    }

    #[test]
    fn record_and_matches_accept_blank_id_when_creating_outcome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let snapshot = Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: "call-1".to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: "w1".to_owned(),
            actor: "alice".to_owned(),
            epoch: 1,
            model: Some("m1".to_owned()),
            cursor: 0,
            observation_through: 0,
            work_delivery_head: None,
            data: json!({"now_unix": 1_000}),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        };

        let blank_change = sample_outcome(Some("   "), None);
        let receipt = record(db, &snapshot, "o1", blank_change.clone()).expect("create with blank id");
        let reference = receipt["reference"].as_str().expect("reference");
        let edition = store::exact(db, reference).expect("edition");
        assert_eq!(edition.reference.revision, 1);

        let op = crate::neural::protocol::Operation {
            id: "o1".to_owned(),
            tool: "work.outcome".to_owned(),
            input: serde_json::to_value(&blank_change).expect("input"),
        };
        assert!(matches(db, &snapshot, &op, &edition).expect("matches"));
    }
}
