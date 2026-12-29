use crate::neural::{
    context::{supplied_resources, Snapshot},
    development::{self, Update},
    experience, failure, provider_evidence, store, Result,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn supplied_record(snapshot: &Snapshot, reference: &str, record: &Value) -> bool {
    development::observed_record(snapshot, reference) == Some(record)
        || supplied_resources(&snapshot.data).iter().any(|source| {
            matches!(
                source.via,
                "selection"
                    | "asset.read"
                    | "persona.read"
                    | "development.update"
                    | "development.close"
            ) && source.value["reference"] == reference
                && source.value.get("record") == Some(record)
        })
}

fn matches_operator_observation(
    snapshot: &Snapshot,
    reference: &str,
    seq: i64,
    event: &Value,
    obs: &Value,
) -> bool {
    if obs == event {
        return true;
    }
    let full_envelope = obs["reference"] == reference
        && obs["work"] == event["work"]
        && obs["work"] == snapshot.work
        && obs["actor"] == event["actor"]
        && obs["target"] == event["target"]
        && obs["kind"] == event["kind"]
        && obs["invocation"] == event["invocation"]
        && obs["time"] == event["time"]
        && obs["source"] == event["source"]
        && obs["body"] == event["body"];
    if full_envelope {
        return true;
    }
    obs["experience"] == reference
        && obs["seq"] == seq
        && obs["actor"] == event["actor"]
        && obs["created"] == event["time"]
        && obs["text"].is_string()
        && obs["text"] == event["body"]["text"]
        && event["work"] == snapshot.work
        && matches!(
            event["kind"].as_str(),
            Some("user_message" | "explicit_resume")
        )
        && (event["target"] == snapshot.actor || event["target"] == "*")
        && event["invocation"].is_null()
        && obs
            .get("human_request")
            .is_none_or(|v| v == &event["body"]["human_request"])
        && obs
            .get("reply_to")
            .is_none_or(|v| v == &event["body"]["reply_to"])
        && obs
            .get("delivery")
            .is_none_or(|v| v == &event["body"]["delivery"])
        && obs
            .get("attachments")
            .is_none_or(|v| v == &event["body"]["attachments"])
}

fn matches_recalled_observation(item: &Value, reference: &str, seq: i64, event: &Value) -> bool {
    let obs = &item["observation_then"];
    if let Some(e) = obs.get("event").filter(|v| v.is_object()) {
        return obs["work"] == event["work"]
            && e["experience"] == reference
            && e.get("event").is_none_or(|n| n.as_i64() == Some(seq))
            && e["digest"]
                .as_str()
                .is_some_and(|d| event["source"] == format!("object:{d}"))
            && e["created"] == event["time"]
            && ["actor", "target", "kind", "invocation"]
                .iter()
                .all(|k| e[*k] == event[*k]);
    }
    if let Some(record) = obs.get("record").filter(|v| v.is_object()) {
        if record == event {
            return true;
        }
        let full_match = [
            "reference",
            "source",
            "work",
            "actor",
            "target",
            "kind",
            "time",
            "invocation",
        ]
        .iter()
        .all(|k| record[*k] == event[*k])
            && record.get("body").is_none_or(|b| b == &event["body"]);
        if full_match {
            return true;
        }
        let expected_work = item["work"].as_str().unwrap_or("");
        return record["experience"] == reference
            && record["seq"] == seq
            && record["actor"] == event["actor"]
            && record["created"] == event["time"]
            && record["text"].is_string()
            && record["text"] == event["body"]["text"]
            && !expected_work.is_empty()
            && event["work"] == expected_work
            && matches!(
                event["kind"].as_str(),
                Some("user_message" | "explicit_resume")
            )
            && event["invocation"].is_null();
    }
    false
}

fn outcome(db: &Connection, snapshot: &Snapshot, reference: &str) -> Result<Value> {
    let read = experience::read(db, Some(&snapshot.actor), reference)?;
    let event = &read["record"];
    let seq = reference
        .strip_prefix("experience:event-")
        .and_then(|r| r.strip_suffix("@1"))
        .and_then(|r| r.parse::<i64>().ok())
        .ok_or_else(|| failure("Expected an exact outcome event"))?;
    let incoming = crate::neural::tray::new_events(&snapshot.data)
        .iter()
        .any(|e| {
            e["experience"] == reference
                && e["event"] == seq
                && event["work"] == snapshot.work
                && e.get("work").is_none_or(|work| work == &event["work"])
                && e["created"] == event["time"]
                && e["actor"] == event["actor"]
                && e["target"] == event["target"]
                && e["kind"] == event["kind"]
                && e["invocation"] == event["invocation"]
                && e["digest"]
                    .as_str()
                    .is_some_and(|d| event["source"] == format!("object:{d}"))
        });
    let reconsidered =
        crate::neural::context::reconsideration::operator_observation(snapshot, reference)
            .or_else(|| {
                snapshot
                    .data
                    .pointer("/tray_2_commission/user_messages")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items.iter().find(|obs| {
                            obs.get("experience").and_then(Value::as_str) == Some(reference)
                                || obs.get("reference").and_then(Value::as_str) == Some(reference)
                        })
                    })
            })
            .is_some_and(|obs| matches_operator_observation(snapshot, reference, seq, event, obs));
    let recalled = experience::recall::supplied(snapshot, reference)
        && crate::neural::tray::selected_resources(&snapshot.data)
            .iter()
            .any(|item| {
                experience::recall::authentic_selection(snapshot, item)
                    && item["considered"] == reference
                    && matches_recalled_observation(item, reference, seq, event)
            });
    if event["reference"] != reference
        || seq > snapshot.observation_through
        || !(incoming || supplied_record(snapshot, reference, event) || reconsidered || recalled)
    {
        return Err(failure(
            "The exact outcome and its attribution differ from the interpreting input",
        ));
    }
    Ok(read["record"].clone())
}

fn confirm_result(
    db: &Connection,
    snapshot: &Snapshot,
    operation: &str,
    written: &store::Record,
) -> Result<()> {
    // One local operation can emit one completed result. An additional result
    // with the same operation ID makes its provenance ambiguous.
    let mut query = db.prepare_cached(
        "SELECT e.seq,e.actor,e.target,e.work,e.digest FROM events e JOIN objects o ON o.digest=e.digest
        WHERE e.invocation=?1 AND e.kind='tool_result'
          AND json_valid(CAST(o.bytes AS TEXT))
          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.operation') END=?2",
    )?;
    let mut rows = query.query(params![snapshot.invocation, operation])?;
    let row = rows
        .next()?
        .ok_or_else(|| failure("The development update has no retained result"))?;
    let seq: i64 = row.get(0)?;
    let actor: String = row.get(1)?;
    let target: String = row.get(2)?;
    let work: String = row.get(3)?;
    let receipt: Value = store::object(db, &row.get::<_, String>(4)?)?;
    let effects = store::exact(db, &format!("decision_effects:{}@1", snapshot.invocation))?;
    let window = effects.body["first_event_exclusive"]
        .as_i64()
        .zip(effects.body["last_event"].as_i64());
    let decision = experience::metadata(
        db,
        Some(&snapshot.actor),
        &format!("experience:{}@1", snapshot.invocation),
    )?;
    if rows.next()?.is_some()
        || actor != snapshot.actor
        || target != actor
        || work != snapshot.work
        || seq <= snapshot.observation_through
        || !window.is_some_and(|(first, last)| first < seq && seq <= last)
        || !store::written_by(db, &effects, &snapshot.invocation)?
        || effects.body["work"] != work
        || effects.body["owner"] != actor
        || effects.body["response"] != decision["source"]
        || receipt["tool"] != "development.update"
        || receipt["context"] != "complete"
        || receipt["bootstrap"] != false
    {
        return Err(failure(
            "The result is not uniquely attributable to this ordinary development update",
        ));
    }
    let digest = receipt["result"]
        .as_str()
        .and_then(|r| r.strip_prefix("object:"))
        .ok_or_else(|| failure("The development update has no immutable result object"))?;
    let result: Value = store::object(db, digest)?;
    if result["reference"] != written.reference.handle() || result["record"] != written.body {
        return Err(failure(
            "The question revision differs from its original tool result",
        ));
    }
    Ok(())
}

/// Reconstruct a persona's scoped judgment from the decision which first
/// appended it. Subsequent versions of the same question retain that entry.
pub fn inspect_follow_up(
    db: &Connection,
    owner: &str,
    question_reference: &str,
    index: usize,
) -> Result<Value> {
    let requested = store::exact(db, question_reference)?;
    if requested.reference.kind != "development"
        || requested.reference.handle() != question_reference
        || requested.body["owner"] != owner
    {
        return Err(failure(
            "Choose an exact development question belonging to this persona",
        ));
    }
    let selected = requested.body["follow_ups"]
        .as_array()
        .and_then(|entries| entries.get(..=index))
        .ok_or_else(|| failure("This question revision has no follow-up at the selected index"))?;
    let (revision, call): (i64, String) = {
        let mut stmt = db.prepare_cached(
            "SELECT v.revision,v.invocation FROM versions v JOIN objects o ON o.digest=v.digest
             WHERE v.kind='development' AND v.id=?1 AND v.revision<=?2
               AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                   AND json_type(CAST(o.bytes AS TEXT),'$.follow_ups')='array'
                   THEN json_array_length(CAST(o.bytes AS TEXT),'$.follow_ups') ELSE 0 END>?3
             ORDER BY v.revision LIMIT 1",
        )?;
        stmt.query_row(
            params![requested.reference.id, requested.reference.revision, i64::try_from(index)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    };
    if revision < 2 {
        return Err(failure(
            "A follow-up requires an existing adoption in the preceding question",
        ));
    }
    let handle = |n| format!("development:{}@{n}", requested.reference.id);
    let written = store::exact(db, &handle(revision))?;
    let previous = store::exact(db, &handle(revision - 1))?;
    let prior = match previous.body.get("follow_ups") {
        None => &[][..],
        Some(value) => value
            .as_array()
            .ok_or_else(|| failure("Invalid earlier follow-up history"))?
            .as_slice(),
    };
    if prior != &selected[..index]
        || written.body["follow_ups"].as_array().map(Vec::as_slice) != Some(selected)
        || written.body["owner"] != owner
        || previous.body["owner"] != owner
    {
        return Err(failure(
            "The selected entry or its position differs from its original question revision",
        ));
    }
    let entry = &selected[index];
    let author = provider_evidence::accepted(db, owner, &call, true)?;
    let snapshot = &author.snapshot;
    let base = previous.reference.handle();
    if snapshot.model.is_none()
        || crate::neural::tray::has_context_recovery(&snapshot.data)
        || entry["decision"] != call
        || entry["work"] != snapshot.work
        || !supplied_record(snapshot, &base, &previous.body)
    {
        return Err(failure(
            "The judgment or its preceding question differs from the interpreting input",
        ));
    }
    let mut updates = author.response["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|op| {
            op["tool"] == "development.update"
                && op["input"]["base"] == base
                && op["input"]["follow_up"].is_object()
        });
    let op = updates.next().ok_or_else(|| {
        failure("The accepted response has no follow-up update for this question")
    })?;
    let operation = op["id"]
        .as_str()
        .ok_or_else(|| failure("The development update has no operation ID"))?;
    if updates.next().is_some() {
        return Err(failure(
            "Ambiguous follow-up updates in the accepted decision",
        ));
    }
    let mut update: Update = serde_json::from_value(op["input"].clone())?;
    if let Some(revisit) = update.revisit.as_mut() {
        if let Some(work) = revisit.work.as_mut() {
            let normalized = development::normalize_revisit_work(work).to_owned();
            *work = normalized;
        }
    }
    let stored_update: Update = serde_json::from_value(written.body["interpretation"].clone())?;
    let interpretation = update
        .follow_up
        .as_ref()
        .ok_or_else(|| failure("Missing follow-up interpretation"))?;
    if serde_json::to_value(&update)? != serde_json::to_value(&stored_update)?
        || entry["interpretation"] != serde_json::to_value(interpretation)?
        || entry["disposition"] != serde_json::to_value(&update.disposition)?
        || entry["alternative_explanations"] != update.alternatives
    {
        return Err(failure(
            "The stored judgment differs from its author's accepted development update",
        ));
    }
    confirm_result(db, snapshot, operation, &written)?;
    let usage = store::exact(db, &interpretation.character_use)?;
    if usage.reference.kind != "character_use"
        || usage.reference.handle() != interpretation.character_use
        || !store::written_by(db, &usage, &usage.reference.id)?
        || !supplied_record(snapshot, &interpretation.character_use, &usage.body)
    {
        return Err(failure(
            "The character-use receipt differs from the one supplied to the interpreting decision",
        ));
    }
    let event = outcome(db, snapshot, &interpretation.outcome)?;
    let mut reconstructed =
        development::follow_up_record(db, snapshot, &previous.body, interpretation)?;
    if entry["observation"] != reconstructed {
        return Err(failure(
            "The original observation differs from its reconstructed evidence",
        ));
    }
    let mut comparison = reconstructed
        .as_object_mut()
        .and_then(|v| v.remove("numerical_comparison"))
        .ok_or_else(|| failure("The reconstructed observation has no numerical comparison"))?;
    comparison["question_revision"] = json!(written.reference.handle());
    comparison["judgment_binding"] = json!(author.binding);
    comparison["outcome_kind"] = event["kind"].clone();
    comparison["outcome_invocation"] = event["invocation"].clone();
    Ok(comparison)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_snapshot(work: &str, actor: &str, observation_through: i64, data: Value) -> Snapshot {
        Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: "call-judge".to_owned(),
            persona_revision: 2,
            participation_revision: 1,
            work: work.to_owned(),
            actor: actor.to_owned(),
            epoch: 2,
            model: Some("pkg-e2".to_owned()),
            cursor: observation_through,
            observation_through,
            work_delivery_head: None,
            data,
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        }
    }

    #[test]
    fn outcome_accepts_compact_user_messages_and_rejects_tampered_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut msg_seq = 0i64;
        let s = store::Store::create(dir.path(), |tx| {
            msg_seq = store::event(
                tx,
                "w1",
                "operator",
                "alice",
                "user_message",
                &json!({"text": "Nice catch on the edge case."}),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let reference = format!("experience:event-{msg_seq}@1");
        let created: i64 = db
            .query_row("SELECT created FROM events WHERE seq=?1", [msg_seq], |r| {
                r.get(0)
            })
            .expect("created");

        let compact_snap = test_snapshot(
            "w1",
            "alice",
            msg_seq,
            json!({
                "tray_2_commission": {
                    "user_messages": [{
                        "experience": reference,
                        "seq": msg_seq,
                        "actor": "operator",
                        "created": created,
                        "text": "Nice catch on the edge case."
                    }]
                }
            }),
        );
        let verified = outcome(db, &compact_snap, &reference).expect("compact user_message");
        assert_eq!(verified["reference"], reference);
        assert_eq!(verified["kind"], "user_message");

        // Tampered text must be rejected.
        let tampered_text = test_snapshot(
            "w1",
            "alice",
            msg_seq,
            json!({
                "tray_2_commission": {
                    "user_messages": [{
                        "experience": reference,
                        "seq": msg_seq,
                        "actor": "operator",
                        "created": created,
                        "text": "Different fabricated praise"
                    }]
                }
            }),
        );
        assert!(outcome(db, &tampered_text, &reference).is_err());

        // Mismatched work must be rejected.
        let wrong_work = test_snapshot(
            "w-other",
            "alice",
            msg_seq,
            json!({
                "tray_2_commission": {
                    "user_messages": [{
                        "experience": reference,
                        "seq": msg_seq,
                        "actor": "operator",
                        "created": created,
                        "text": "Nice catch on the edge case."
                    }]
                }
            }),
        );
        assert!(outcome(db, &wrong_work, &reference).is_err());

        // Full-envelope operator_observation fallback still works.
        let full_record = experience::read(db, Some("alice"), &reference).expect("read")["record"]
            .clone();
        let full_snap = test_snapshot(
            "w1",
            "alice",
            msg_seq,
            json!({
                "tray_2_commission": {
                    "user_messages": [full_record]
                }
            }),
        );
        assert!(outcome(db, &full_snap, &reference).is_ok());
    }

    #[test]
    fn outcome_accepts_recalled_considered_pair_and_rejects_unselected_or_mismatched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut msg_seq = 0i64;
        let s = store::Store::create(dir.path(), |tx| {
            msg_seq = store::event(
                tx,
                "w1",
                "bob",
                "alice",
                "message",
                &json!({"text": "Your revised checklist prevented the outage."}),
                Some("call-bob-1"),
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let reference = format!("experience:event-{msg_seq}@1");
        let (created, digest): (i64, String) = db
            .query_row(
                "SELECT created, digest FROM events WHERE seq=?1",
                [msg_seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("event row");

        let recalled_snap = test_snapshot(
            "w2",
            "alice",
            msg_seq + 5,
            json!({
                "tray_2_commission": {
                    "participation": {
                        "selection": {
                            "references": [{
                                "reference": "experience:call-prev@1",
                                "considered": reference
                            }]
                        }
                    }
                },
                "tray_3_chosen_pages": {
                    "selected_resources": [{
                        "view": "own_considered_experience",
                        "owner": "alice",
                        "work": "w1",
                        "reference": "experience:call-prev@1",
                        "considered": reference,
                        "observation_then": {
                            "via": "inbox",
                            "at_decision": "call-prev",
                            "work": "w1",
                            "event": {
                                "experience": reference,
                                "event": msg_seq,
                                "created": created,
                                "actor": "bob",
                                "target": "alice",
                                "kind": "message",
                                "invocation": "call-bob-1",
                                "digest": digest
                            }
                        },
                        "choice_then": {"judgment": {"status": "continuing"}}
                    }]
                }
            }),
        );
        let verified = outcome(db, &recalled_snap, &reference).expect("recalled pair");
        assert_eq!(verified["reference"], reference);

        // Missing participation selection fails authentic_selection.
        let unselected_snap = test_snapshot(
            "w2",
            "alice",
            msg_seq + 5,
            json!({
                "tray_3_chosen_pages": {
                    "selected_resources": [{
                        "view": "own_considered_experience",
                        "owner": "alice",
                        "work": "w1",
                        "reference": "experience:call-prev@1",
                        "considered": reference,
                        "observation_then": {
                            "via": "inbox",
                            "at_decision": "call-prev",
                            "work": "w1",
                            "event": {
                                "experience": reference,
                                "event": msg_seq,
                                "created": created,
                                "actor": "bob",
                                "target": "alice",
                                "kind": "message",
                                "invocation": "call-bob-1",
                                "digest": digest
                            }
                        },
                        "choice_then": {"judgment": {"status": "continuing"}}
                    }]
                }
            }),
        );
        assert!(outcome(db, &unselected_snap, &reference).is_err());

        // Tampered digest in observation_then must be rejected.
        let tampered_recalled = test_snapshot(
            "w2",
            "alice",
            msg_seq + 5,
            json!({
                "tray_2_commission": {
                    "participation": {
                        "selection": {
                            "references": [{
                                "reference": "experience:call-prev@1",
                                "considered": reference
                            }]
                        }
                    }
                },
                "tray_3_chosen_pages": {
                    "selected_resources": [{
                        "view": "own_considered_experience",
                        "owner": "alice",
                        "work": "w1",
                        "reference": "experience:call-prev@1",
                        "considered": reference,
                        "observation_then": {
                            "via": "inbox",
                            "at_decision": "call-prev",
                            "work": "w1",
                            "event": {
                                "experience": reference,
                                "event": msg_seq,
                                "created": created,
                                "actor": "bob",
                                "target": "alice",
                                "kind": "message",
                                "invocation": "call-bob-1",
                                "digest": "forged-digest"
                            }
                        },
                        "choice_then": {"judgment": {"status": "continuing"}}
                    }]
                }
            }),
        );
        assert!(outcome(db, &tampered_recalled, &reference).is_err());
    }
}
