//! Find earlier occasions the owner explicitly considered for character maintenance,
//! even if their verdict was no change. A cue is an address, not an observation.
use super::{is_missing_object_error, metadata, VISIBLE};
use crate::neural::{context::Snapshot, failure, provider_evidence, store, tray, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn is_recallable_reference(reference: &str) -> bool {
    reference.ends_with("@1")
        && (reference.starts_with("experience:event-")
            || reference.starts_with("experience:call-"))
}

fn decision_cites_experience(decision: &Value, target: &str) -> bool {
    if tray::decision_considered_experience(decision)
        .iter()
        .any(|v| v == target)
    {
        return true;
    }
    decision["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|op| match op["tool"].as_str() {
            Some("development.update") => op["input"]["evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(
                    op["input"]["contrary_evidence"]
                        .as_array()
                        .into_iter()
                        .flatten(),
                )
                .any(|v| v == target),
            Some("development.close") => op["input"]["evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v == target),
            _ => false,
        })
}

/// Join a citation (from `considered_experience`, `development.update` evidence or
/// contrary evidence, or `development.close` evidence) to its exact event or accepted
/// decision and to the recorded owner/input/output of the decision that considered it.
fn pairs() -> String {
    format!(
        "WITH valid_decisions(call_rowid, call_id, snapshot, call_work, reply_bytes) AS (
            SELECT i.rowid, i.id, i.snapshot, i.work, CAST(reply.bytes AS TEXT)
            FROM invocations i
            JOIN objects reply ON reply.digest=i.response
            JOIN heads u ON u.kind='character_use' AND u.id=i.id
            JOIN objects binding ON binding.digest=u.digest
            WHERE i.actor=?1 AND i.state='accepted'
              AND (?2 IS NULL OR i.work=?2)
              AND json_valid(CAST(reply.bytes AS TEXT))
              AND json_valid(CAST(binding.bytes AS TEXT))
              AND CASE WHEN json_valid(CAST(binding.bytes AS TEXT)) THEN json_extract(CAST(binding.bytes AS TEXT),'$.response') END='object:'||i.response
              AND CASE WHEN json_valid(CAST(binding.bytes AS TEXT)) THEN json_extract(CAST(binding.bytes AS TEXT),'$.snapshot') END='object:'||i.snapshot
              AND CASE WHEN json_valid(CAST(binding.bytes AS TEXT)) THEN json_extract(CAST(binding.bytes AS TEXT),'$.owner') END=?1
        ),
        cited(call_rowid, call_id, snapshot, call_work, cite_ref) AS (
            SELECT d.call_rowid, d.call_id, d.snapshot, d.call_work, cite.value
            FROM valid_decisions d
            CROSS JOIN json_each(CASE
                WHEN json_valid(d.reply_bytes) AND json_type(d.reply_bytes,'$.maintenance.character.considered_experience')='array'
                THEN json_extract(d.reply_bytes,'$.maintenance.character.considered_experience')
                ELSE '[]' END) cite
            WHERE cite.type='text'
            UNION
            SELECT d.call_rowid, d.call_id, d.snapshot, d.call_work, ev.value
            FROM valid_decisions d
            CROSS JOIN json_each(CASE
                WHEN json_valid(d.reply_bytes) AND json_type(d.reply_bytes,'$.operations')='array'
                THEN json_extract(d.reply_bytes,'$.operations')
                ELSE '[]' END) op
            CROSS JOIN json_each(CASE
                WHEN op.type='object' AND json_valid(op.value)
                 AND json_type(op.value,'$.tool')='text'
                 AND json_extract(op.value,'$.tool') IN ('development.update','development.close')
                 AND json_type(op.value,'$.input.evidence')='array'
                THEN json_extract(op.value,'$.input.evidence')
                ELSE '[]' END) ev
            WHERE ev.type='text'
            UNION
            SELECT d.call_rowid, d.call_id, d.snapshot, d.call_work, cev.value
            FROM valid_decisions d
            CROSS JOIN json_each(CASE
                WHEN json_valid(d.reply_bytes) AND json_type(d.reply_bytes,'$.operations')='array'
                THEN json_extract(d.reply_bytes,'$.operations')
                ELSE '[]' END) op
            CROSS JOIN json_each(CASE
                WHEN op.type='object' AND json_valid(op.value)
                 AND json_type(op.value,'$.tool')='text'
                 AND json_extract(op.value,'$.tool')='development.update'
                 AND json_type(op.value,'$.input.contrary_evidence')='array'
                THEN json_extract(op.value,'$.input.contrary_evidence')
                ELSE '[]' END) cev
            WHERE cev.type='text'
        )
        SELECT call_rowid, call_id, snapshot, call_work, cited_ref, cited_work, cited_kind, cited_actor, cited_order
        FROM (
            SELECT c.call_rowid, c.call_id, c.snapshot, c.call_work,
                   'experience:event-'||e.seq||'@1' AS cited_ref,
                   e.work AS cited_work, e.kind AS cited_kind, e.actor AS cited_actor,
                   e.seq AS cited_order
            FROM cited c
            JOIN events e ON e.seq=CAST(substr(c.cite_ref,length('experience:event-')+1) AS INTEGER)
                AND c.cite_ref='experience:event-'||e.seq||'@1'
            WHERE substr(c.cite_ref,1,17)='experience:event-'
              AND {VISIBLE}
              AND (?3 IS NULL OR e.actor=?3 OR e.actor='operator:'||?3)
              AND (?4 IS NULL OR e.kind=?4)
            UNION
            SELECT c.call_rowid, c.call_id, c.snapshot, c.call_work,
                   'experience:'||target_i.id||'@1' AS cited_ref,
                   target_i.work AS cited_work, 'accepted_decision' AS cited_kind, target_i.actor AS cited_actor,
                   target_i.rowid AS cited_order
            FROM cited c
            JOIN invocations target_i ON target_i.state='accepted'
                AND target_i.actor=?1
                AND c.cite_ref='experience:'||target_i.id||'@1'
            WHERE substr(c.cite_ref,1,16)='experience:call-'
              AND (?3 IS NULL OR target_i.actor=?3)
              AND (?4 IS NULL OR ?4='accepted_decision')
        )
        ORDER BY call_rowid DESC, cited_order DESC, cited_ref DESC"
    )
}

/// Deliberate search, unlike automatic choice cards. Match the actual
/// historical observation, not the later interpretation or an unread stream.
/// Only one source snapshot and one page of result addresses need stay in memory.
pub(in crate::neural) fn search(
    db: &Connection,
    owner: &str,
    query: &crate::neural::tools::ExperienceQuery,
) -> Result<Value> {
    if query.page_size == 0 {
        return Err(failure("page size must be positive"));
    }
    let regex = query.expression()?;
    let literal = query.query.to_lowercase();
    fn find(value: &Value, test: &impl Fn(&str) -> bool) -> bool {
        match value {
            Value::String(s) => test(s),
            Value::Array(a) => a.iter().any(|v| find(v, test)),
            Value::Object(o) => o.values().any(|v| find(v, test)),
            _ => false,
        }
    }
    let sql = pairs();
    let mut q = db.prepare_cached(&sql)?;
    let mut rows = q.query(params![owner, query.work, query.author, query.kind])?;
    let mut previous = None::<Snapshot>;
    let mut missing_call = None::<String>;
    let mut items = Vec::new();
    let mut total = 0usize;
    let mut skipped_missing_blobs = 0usize;
    while let Some(row) = rows.next()? {
        let call = row.get_ref(1)?.as_str()?;
        let work = row.get_ref(3)?.as_str()?;
        if missing_call.as_deref() == Some(call) {
            skipped_missing_blobs += 1;
            continue;
        }
        if previous.as_ref().is_none_or(|s| s.invocation != call) {
            match store::object::<Snapshot>(db, row.get_ref(2)?.as_str()?) {
                Ok(snap) => {
                    previous = Some(snap);
                    missing_call = None;
                }
                Err(err) if is_missing_object_error(&err) => {
                    previous = None;
                    missing_call = Some(call.to_owned());
                    skipped_missing_blobs += 1;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        let Some(s) = previous.as_ref() else {
            continue;
        };
        if s.actor != owner || s.invocation != call || s.work != work {
            return Err(failure("Consideration has a different source identity"));
        }
        if s.model.is_none() || tray::has_context_recovery(&s.data) {
            continue;
        }
        let cited_ref = row.get_ref(4)?.as_str()?;
        let Some(observed) = previous_observation(s, cited_ref) else {
            continue;
        };
        if !literal.is_empty() || regex.is_some() {
            let body = observed.get("event").unwrap_or(&observed["record"]);
            let found = find(body, &|s| {
                regex
                    .as_ref()
                    .map_or_else(|| s.to_lowercase().contains(&literal), |r| r.is_match(s))
            });
            if !found {
                continue;
            }
        }
        if total >= query.offset && items.len() < query.page_size {
            items.push(json!({
                "selection": {"reference": format!("experience:{call}@1"), "considered": cited_ref},
                "work": work,
                "event_work": row.get_ref(5)?.as_str()?,
                "kind": row.get_ref(6)?.as_str()?,
                "author": row.get_ref(7)?.as_str()?,
            }));
        }
        total += 1;
    }
    Ok(json!({
        "items": items,
        "total": total,
        "offset": query.offset,
        "body_supplied": false,
        "skipped_missing_blobs": skipped_missing_blobs,
        "scope": "Observations you explicitly cited for maintenance or development evidence. Select a pair to read the earlier observation and your choice together. The work filter selects the considering decision; author and kind select its cited observation.",
    }))
}

pub(in crate::neural) fn previous_observation(input: &Snapshot, event: &str) -> Option<Value> {
    if let Some(e) = tray::new_events(&input.data)
        .iter()
        .find(|e| e["experience"] == event)
    {
        return Some(
            json!({"via":"inbox","at_decision":input.invocation,"work":input.work,"event":e}),
        );
    }
    if let Some(record) = crate::neural::context::reconsideration::operator_observation(input, event) {
        return Some(json!({"via":"wait_reconsideration","at_decision":input.invocation,"record":record}));
    }
    if !tray::has_context_recovery(&input.data) {
        if let Some(record) = tray::user_messages(&input.data).iter().find(|r| {
            r["body_not_supplied"] != true
                && r.get("reference").is_none()
                && r["experience"] == event
                && r["text"].is_string()
        }) {
            return Some(json!({"via":"wait_reconsideration","at_decision":input.invocation,"record":record}));
        }
    }
    if let Some(record) = whole_read(input, event) {
        // An experience read may have supplied only the event envelope, not the
        // underlying command streams. Never open those objects on its behalf.
        return Some(
            json!({"via":"experience_read","at_decision":input.invocation,"record":record}),
        );
    }
    tray::selected_resources(&input.data)
        .iter()
        .find(|v| authentic_selection(input, v) && v["considered"] == event)
        .and_then(|v| v.get("observation_then"))
        .cloned()
}

/// The record supplied to this input, not a discovery pointer, excerpt or
/// working note. A full experience read can come from selection or a tool.
pub(super) fn whole_read<'a>(input: &'a Snapshot, reference: &str) -> Option<&'a Value> {
    let reads = tray::new_events(&input.data)
        .iter()
        .filter(|e| {
            e["kind"] == "tool_result"
                && matches!(e["body"]["tool"].as_str(), Some("asset.read" | "persona.read"))
        })
        .filter_map(|e| e.get("supplied_result"));
    tray::selected_resources(&input.data)
        .iter()
        .chain(reads)
        .find(|v| {
            v["reference"] == reference
                && v["record"]["reference"] == reference
                && v["record"]["body"].is_object()
        })
        .map(|v| &v["record"])
}

/// A pointer in a cue, arbitrary JSON in an asset, or a recovery card is not a
/// supplied pair. A historical working choice is not its whole input either.
pub(in crate::neural) fn authentic_selection(input: &Snapshot, item: &Value) -> bool {
    !tray::has_context_recovery(&input.data)
        && item["view"] == "own_considered_experience"
        && item["owner"] == input.actor
        && item["observation_then"].is_object()
        && item["choice_then"].is_object()
        && tray::participation(&input.data)["selection"]["references"]
            .as_array()
            .is_some_and(|selections| {
                selections.iter().any(|s| {
                    s["reference"] == item["reference"] && s["considered"] == item["considered"]
                })
            })
}

pub(in crate::neural) fn supplied(input: &Snapshot, reference: &str) -> bool {
    tray::selected_resources(&input.data).iter().any(|item| {
        authentic_selection(input, item)
            && (item["reference"] == reference
                || item["considered"] == reference
                || (item["action_before_observation"]["owner"] == input.actor
                    && item["action_before_observation"]["decision"] == reference
                    && item["action_before_observation"]["outcome"] == item["considered"]
                    && item["action_before_observation"]["performed"].is_object()))
    })
}

/// A current-choice alias can only refer to a pair this very response authors.
/// Validation happens inside adoption; the later read checks the accepted input.
pub(in crate::neural) fn current(
    input: &Snapshot,
    considered: &[String],
    event: &str,
) -> Result<String> {
    if input.model.is_none()
        || tray::has_context_recovery(&input.data)
        || !is_recallable_reference(event)
        || !considered.iter().any(|e| e == event)
        || previous_observation(input, event).is_none()
    {
        return Err(failure("To keep a considered observation from this decision, cite its observed experience in considered_experience"));
    }
    Ok(format!("experience:{}@1", input.invocation))
}

/// Deliberate retrieval of one pair. Reconstruct the accepted response and
/// immutable input; an index entry cannot grant read or update authority.
pub(in crate::neural) fn read(
    db: &Connection,
    owner: &str,
    decision: &str,
    event: &str,
) -> Result<Value> {
    let choice = metadata(db, Some(owner), decision)?;
    let call = choice["invocation"]
        .as_str()
        .filter(|_| choice["kind"] == "accepted_decision")
        .ok_or_else(|| failure("Recall requires your own accepted experience:call-ID@1"))?;
    if !is_recallable_reference(event) {
        return Err(failure(
            "Choose one exact event or accepted decision you considered in that decision",
        ));
    }
    let is_event = event.starts_with("experience:event-");
    let original = metadata(db, Some(owner), event)?;
    let accepted = provider_evidence::accepted(db, owner, call, true)?;
    let s = &accepted.snapshot;
    let r = &accepted.response;
    if s.model.is_none()
        || tray::has_context_recovery(&s.data)
        || !decision_cites_experience(r, event)
    {
        return Err(failure(
            "That ordinary decision did not cite this event in considered_experience",
        ));
    }
    let observation = previous_observation(s, event)
        .ok_or_else(|| failure("This event was not an observed experience in the cited input"))?;
    // Do not attach an authentic past observation to a replaced journal row.
    // A deliberate event read, a compact tray_2_commission.user_messages entry,
    // and an inbox projection use different envelopes.
    let same_event = if let Some(e) = observation.get("event") {
        observation["work"] == original["work"]
            && e["experience"] == original["reference"]
            && e["digest"]
                .as_str()
                .is_some_and(|d| original["source"] == format!("object:{d}"))
            && e["created"] == original["time"]
            && ["actor", "target", "kind", "invocation"]
                .iter()
                .all(|k| e[k] == original[k])
    } else {
        let record = &observation["record"];
        if observation["via"] == "wait_reconsideration"
            && record.get("reference").is_none()
            && record["experience"].is_string()
            && record["text"].is_string()
        {
            let same_work = if observation["at_decision"] == s.invocation {
                original["work"] == s.work
            } else if let Some(origin_call) = observation["at_decision"].as_str() {
                metadata(db, Some(owner), &format!("experience:{origin_call}@1"))
                    .ok()
                    .is_some_and(|m| m["work"] == original["work"])
            } else {
                false
            };
            let seq_matches = record
                .get("seq")
                .and_then(Value::as_i64)
                .is_none_or(|seq| original["reference"] == format!("experience:event-{seq}@1"));
            let original_body = original["source"]
                .as_str()
                .and_then(|src| src.strip_prefix("object:"))
                .and_then(|digest| store::object::<Value>(db, digest).ok());
            same_work
                && seq_matches
                && matches!(
                    original["kind"].as_str(),
                    Some("user_message" | "explicit_resume")
                )
                && original["invocation"].is_null()
                && record["experience"] == original["reference"]
                && record["actor"] == original["actor"]
                && record["created"] == original["time"]
                && original_body
                    .as_ref()
                    .is_some_and(|body| record["text"] == body["text"])
        } else {
            [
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
            .all(|k| record[k] == original[k])
        }
    };
    if !same_event {
        return Err(failure(
            "The event does not match the observation in the accepted decision",
        ));
    }
    let operations = r["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|op| json!({"id":op["id"],"tool":op["tool"]}))
        .collect::<Vec<_>>();
    let basis = if tray::is_contextual_basis(&s.data) {
        "contextual"
    } else {
        "baseline"
    };
    let evaluation = tray::evaluation_reference(&s.data);
    let maintenance = tray::decision_character_maintenance(r);
    let mut view = json!({"reference":decision,"considered":event,"owner":owner,"work":s.work,"view":"own_considered_experience",
        "source_response":choice["source"],"response_binding":accepted.binding,
        "observation_then":observation,"choice_then":{"judgment":r["work"],"operations":operations,
        "continuation":r["continuation"],"maintenance":maintenance,"package":s.model,"epoch":s.epoch,
        "basis":basis,"evaluation":evaluation},
        "scope":"The earlier observation as supplied in JSON and your choice, not a current result or its later consequence. Referenced images and files are not attached by recall. Read the decision separately for later outcome addresses."});
    // Only on deliberate retrieval: do not automatically replay earlier prose in other work.
    if is_event {
        match super::action::origin(
            db,
            owner,
            original["work"]
                .as_str()
                .ok_or_else(|| failure("Missing event work"))?,
            event,
        ) {
            Ok(Some(action)) => view["action_before_observation"] = action,
            Ok(None) => {}
            Err(_) => view["action_origin_status"] = json!("unavailable"),
        }
    }
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::tools::ExperienceQuery;

    #[test]
    fn recall_read_verifies_compact_wait_reconsideration_user_messages_and_rejects_tampering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut msg_seq = 0i64;
        let mut tampered_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            msg_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Please verify the tolerances carefully."}),
                None,
            )?;
            let msg_created: i64 = tx.query_row(
                "SELECT created FROM events WHERE seq=?1",
                [msg_seq],
                |r| r.get(0),
            )?;
            let msg_ref = format!("experience:event-{msg_seq}@1");

            // Compact tray_2_commission.user_messages entry as produced by recent_user_messages.
            let compact_entry = json!({
                "experience": msg_ref,
                "seq": msg_seq,
                "actor": "dev",
                "created": msg_created,
                "text": "Please verify the tolerances carefully.",
            });
            let (snap, resp_digest, first_ev) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-compact",
                json!({
                    "tray_2_commission": {
                        "new_events": [],
                        "user_messages": [compact_entry],
                    },
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([]),
                json!({
                    "kind": "detailed",
                    "character": {
                        "kind": "no_change",
                        "reason": "Checked tolerances",
                        "considered_experience": [format!("experience:event-{msg_seq}@1")],
                    },
                }),
                None,
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap,
                &resp_digest,
                first_ev,
                first_ev,
            )?;

            // Tampered compact entry (different text) must be rejected.
            tampered_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Original text"}),
                None,
            )?;
            let tampered_created: i64 = tx.query_row(
                "SELECT created FROM events WHERE seq=?1",
                [tampered_seq],
                |r| r.get(0),
            )?;
            let tampered_ref = format!("experience:event-{tampered_seq}@1");
            let (snap_bad, resp_bad_digest, first_bad) =
                super::super::test_support::stage_decision_prefix(
                    tx,
                    "w1",
                    "alice",
                    "call-tampered",
                    json!({
                        "tray_2_commission": {
                            "new_events": [],
                            "user_messages": [{
                                "experience": tampered_ref,
                                "seq": tampered_seq,
                                "actor": "dev",
                                "created": tampered_created,
                                "text": "Altered text",
                            }],
                        },
                        "tray_3_chosen_pages": {"selected_resources": []},
                        "tray_4_receipt": {},
                    }),
                    json!([]),
                    json!({
                        "kind": "detailed",
                        "character": {
                            "kind": "no_change",
                            "reason": "Checked message",
                            "considered_experience": [format!("experience:event-{tampered_seq}@1")],
                        },
                    }),
                    None,
                )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_bad,
                &resp_bad_digest,
                first_bad,
                first_bad,
            )?;
            Ok(())
        })
        .expect("create recall compact test store");

        let msg_ref = format!("experience:event-{msg_seq}@1");
        let recalled = read(&store.db, "alice", "experience:call-compact@1", &msg_ref)
            .expect("compact wait_reconsideration user_message must recall cleanly");
        assert_eq!(recalled["observation_then"]["via"], json!("wait_reconsideration"));
        assert_eq!(
            recalled["observation_then"]["record"]["text"],
            json!("Please verify the tolerances carefully.")
        );

        let tampered_ref = format!("experience:event-{tampered_seq}@1");
        read(&store.db, "alice", "experience:call-tampered@1", &tampered_ref)
            .expect_err("tampered compact user_message text must fail verification");
    }

    #[test]
    fn recall_search_unions_development_evidence_allows_call_citations_and_skips_missing_blobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ev1_seq = 0i64;
        let mut ev2_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            ev1_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Evidence alpha"}),
                None,
            )?;
            ev2_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Contrary beta"}),
                None,
            )?;
            let ev1_created: i64 = tx.query_row("SELECT created FROM events WHERE seq=?1", [ev1_seq], |r| r.get(0))?;
            let ev2_created: i64 = tx.query_row("SELECT created FROM events WHERE seq=?1", [ev2_seq], |r| r.get(0))?;

            // Earlier accepted decision call-prev to be cited as experience:call-prev@1.
            let (snap_prev, resp_prev_digest, first_prev) =
                super::super::test_support::stage_decision_prefix(
                    tx,
                    "w1",
                    "alice",
                    "call-prev",
                    json!({
                        "tray_2_commission": {"new_events": []},
                        "tray_3_chosen_pages": {"selected_resources": []},
                        "tray_4_receipt": {},
                    }),
                    json!([]),
                    json!({"kind": "no_change"}),
                    None,
                )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_prev,
                &resp_prev_digest,
                first_prev,
                first_prev,
            )?;
            let prev_read = super::super::read(tx, Some("alice"), "experience:call-prev@1")?;

            // Decision citing ev1 in development.update.evidence, ev2 in contrary_evidence,
            // and experience:call-prev@1 in development.close.evidence — WITHOUT considered_experience.
            let (snap_dev, resp_dev_digest, first_dev) =
                super::super::test_support::stage_decision_prefix(
                    tx,
                    "w1",
                    "alice",
                    "call-dev",
                    json!({
                        "tray_2_commission": {
                            "new_events": [],
                            "user_messages": [
                                {
                                    "experience": format!("experience:event-{ev1_seq}@1"),
                                    "seq": ev1_seq,
                                    "actor": "dev",
                                    "created": ev1_created,
                                    "text": "Evidence alpha",
                                },
                                {
                                    "experience": format!("experience:event-{ev2_seq}@1"),
                                    "seq": ev2_seq,
                                    "actor": "dev",
                                    "created": ev2_created,
                                    "text": "Contrary beta",
                                }
                            ],
                        },
                        "tray_3_chosen_pages": {
                            "selected_resources": [prev_read],
                        },
                        "tray_4_receipt": {},
                    }),
                    json!([
                        {
                            "id": "du1",
                            "tool": "development.update",
                            "input": {
                                "question": "Check tolerances",
                                "evidence": [format!("experience:event-{ev1_seq}@1")],
                                "contrary_evidence": [format!("experience:event-{ev2_seq}@1")],
                            },
                        },
                        {
                            "id": "dc1",
                            "tool": "development.close",
                            "input": {
                                "base": "development:q1@1",
                                "reason": "Resolved",
                                "evidence": ["experience:call-prev@1"],
                            },
                        }
                    ]),
                    json!({"kind": "detailed", "character": {"kind": "change", "reason": "Updated question"}}),
                    None,
                )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_dev,
                &resp_dev_digest,
                first_dev,
                first_dev,
            )?;

            // Decision whose snapshot CAS blob is pruned — must be skipped, not abort search.
            let (snap_gone, resp_gone_digest, first_gone) =
                super::super::test_support::stage_decision_prefix(
                    tx,
                    "w1",
                    "alice",
                    "call-pruned",
                    json!({
                        "tray_2_commission": {"new_events": []},
                        "tray_3_chosen_pages": {"selected_resources": []},
                        "tray_4_receipt": {},
                    }),
                    json!([]),
                    json!({
                        "kind": "detailed",
                        "character": {
                            "kind": "no_change",
                            "reason": "Pruned snapshot",
                            "considered_experience": [format!("experience:event-{ev1_seq}@1")],
                        },
                    }),
                    None,
                )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_gone,
                &resp_gone_digest,
                first_gone,
                first_gone,
            )?;
            Ok(())
        })
        .expect("create recall search test store");
        let gone_snap_digest: String = store
            .db
            .query_row(
                "SELECT snapshot FROM invocations WHERE id='call-pruned'",
                [],
                |r| r.get(0),
            )
            .expect("gone snap digest");
        store.db.execute_batch("PRAGMA foreign_keys = OFF;").expect("fk off");
        store
            .db
            .execute("DELETE FROM objects WHERE digest=?1", [gone_snap_digest])
            .expect("delete pruned snapshot blob");
        store.db.execute_batch("PRAGMA foreign_keys = ON;").expect("fk on");

        let res = search(
            &store.db,
            "alice",
            &ExperienceQuery {
                query: String::new(),
                regex: false,
                considered: true,
                work: None,
                author: None,
                kind: None,
                offset: 0,
                page_size: 20,
            },
        )
        .expect("recall::search must survive pruned snapshot blobs");

        assert_eq!(res["skipped_missing_blobs"], json!(1));
        assert_eq!(res["total"], json!(3));
        let items = res["items"].as_array().expect("items");
        let cited: Vec<&str> = items
            .iter()
            .filter_map(|it| it["selection"]["considered"].as_str())
            .collect();
        let ev1_ref = format!("experience:event-{ev1_seq}@1");
        let ev2_ref = format!("experience:event-{ev2_seq}@1");
        assert!(cited.contains(&ev1_ref.as_str()), "missing ev1: {cited:?}");
        assert!(cited.contains(&ev2_ref.as_str()), "missing ev2: {cited:?}");
        assert!(
            cited.contains(&"experience:call-prev@1"),
            "missing call-prev: {cited:?}"
        );

        // Recalling both the development.update evidence event and the call-prev citation succeeds.
        read(&store.db, "alice", "experience:call-dev@1", &ev1_ref)
            .expect("recall development.update evidence");
        read(&store.db, "alice", "experience:call-dev@1", "experience:call-prev@1")
            .expect("recall experience:call-* citation");
    }
}
