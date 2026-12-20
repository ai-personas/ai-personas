//! Outcome editions retain the author's intent and the responsibility chain.
//! A local operation ID denotes this write, not the mutable outcome head.
use super::{check_references, failure, id, store, tools, Result, Snapshot};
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

fn normalize_outcome_change(change: &mut tools::Outcome) {
    if let Some(raw) = change.id.as_deref() {
        if change.expected_revision.is_none() {
            change.expected_revision = parse_outcome_handle_revision(raw);
        }
        let normalized = normalize_outcome_id(raw);
        change.id = Some(normalized);
    }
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
    check_references(db, &change.evidence)?;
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
    if change.state == tools::OutcomeState::ClaimedComplete
        && change.remaining.iter().any(|r| !r.trim().is_empty())
    {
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
        &json!({"reference":edition.handle(),"description":change.description,"state":change.state}),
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
    let mut change: tools::Outcome = serde_json::from_value(op.input.clone())?;
    normalize_outcome_change(&mut change);
    let prior = match r.revision {
        1 if change.id.is_none() && change.expected_revision.is_none() => None,
        n if n > 1
            && change.id.as_ref() == Some(&r.id)
            && change.expected_revision == Some(n - 1) =>
        {
            Some(store::exact(db, &format!("outcome:{}@{}", r.id, n - 1))?)
        }
        _ => return Ok(false),
    };
    Ok(body(snapshot, &op.id, &change, prior.as_ref())? == edition.body)
}
