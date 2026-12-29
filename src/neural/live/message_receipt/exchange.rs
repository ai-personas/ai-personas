//! Publication, receipt and direct response are three separate facts.
use super::{supplied, Event};
use crate::neural::{
    accepted_choice::Choice, context::Snapshot, experience::recall, failure, operations,
    peer_timing, provider_evidence, store, tools, tray, Result,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn published(db: &Connection, event: &Event) -> Result<(Choice, Value)> {
    let call = event
        .invocation
        .as_deref()
        .ok_or_else(|| failure("Message has no sending decision"))?;
    let choice = Choice::recorded(db, &event.actor, call)?;
    let sent = published_in_choice(db, &choice, event)?;
    Ok((choice, sent))
}

fn published_in_choice(db: &Connection, choice: &Choice, event: &Event) -> Result<Value> {
    let call = event
        .invocation
        .as_deref()
        .ok_or_else(|| failure("Message has no sending decision"))?;
    let s = &choice.accepted.snapshot;
    if s.model.is_none() || s.work != event.work || !choice.contains(event.seq) {
        return Err(failure("Message is outside the sending persona’s decision"));
    }
    let mut sent =
        json!({"decision":format!("experience:{call}@1"),"binding":choice.accepted.binding});
    if event.kind == "reply" {
        let answer = &choice.accepted.response;
        let unique: i64 = db.query_row(
            "SELECT count(*) FROM events WHERE invocation=?1 AND kind='reply'",
            [call],
            |r| r.get(0),
        )?;
        let mut body = json!({"operational_persona":true,"text":answer["reply"]});
        if !answer["reply_to"].is_null() {
            body["reply_to"] = json!(answer["reply_to"].as_str().ok_or_else(|| failure("Invalid reply address"))?);
        }
        // An unthreaded desk update is a publication, not a direct answer.
        // direct() independently requires the exact observed parent.
        if unique != 1 || event.target != "user" || !answer["reply"].is_string() || event.body != body
        {
            return Err(failure(
                "The published reply differs from the accepted answer",
            ));
        }
        return Ok(sent);
    }
    if event.kind != "message" {
        return Err(failure("Not a published message"));
    }
    let mut q = db.prepare(
        "SELECT seq, digest FROM events
         WHERE work=?1 AND invocation=?2 AND actor=?3 AND target=?3
           AND kind='tool_result'
         ORDER BY seq",
    )?;
    let mut rows = q.query(params![event.work, call, event.actor])?;
    let mut matched_seqs = Vec::new();
    while let Some(row) = rows.next()? {
        let result_seq: i64 = row.get(0)?;
        if !choice.contains(result_seq) {
            continue;
        }
        let receipt_ev: Value = store::object(db, &row.get::<_, String>(1)?)?;
        if receipt_ev["tool"] != "peer.message"
            || !receipt_ev["effect"].is_null()
            || receipt_ev["context"] != "complete"
        {
            continue;
        }
        let Some(digest) = receipt_ev["result"]
            .as_str()
            .and_then(|v| v.strip_prefix("object:"))
        else {
            continue;
        };
        let result_body: Value = store::object(db, digest)?;
        let claims_event = result_body["event"].as_i64() == Some(event.seq)
            || result_body["cc_deliveries"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["event"].as_i64() == Some(event.seq))
            });
        if claims_event {
            matched_seqs.push(result_seq);
        }
    }
    let (op, result, seq) = match matched_seqs.as_slice() {
        [] => {
            return Err(failure(
                "The accepted operation and its retained result do not identify this event",
            ))
        }
        [result_seq] => choice.at_result(db, "peer.message", *result_seq)?,
        _ => {
            return Err(failure(
                "Competing operations claim the same published event",
            ))
        }
    };
    let message: tools::Message = serde_json::from_value(op.input)?;
    let inbox_receipt_ok = result["delivered_to_inbox"].as_bool() == Some(true)
        && result["read_or_accepted"].as_bool() == Some(false);
    let primary_match = inbox_receipt_ok
        && result["event"].as_i64() == Some(event.seq)
        && message.to == event.target;
    let cc_match = inbox_receipt_ok
        && result["event"]
            .as_i64()
            .is_some_and(|primary| choice.contains(primary) && primary < event.seq)
        && message.to != event.target
        && message.cc.iter().any(|r| r == &event.target)
        && result["cc_deliveries"].as_array().is_some_and(|entries| {
            let mut matched = entries
                .iter()
                .filter(|entry| entry["event"].as_i64() == Some(event.seq));
            let mut target_entries = entries
                .iter()
                .filter(|entry| entry["to"].as_str() == Some(event.target.as_str()));
            matches!(
                (
                    matched.next(),
                    matched.next(),
                    target_entries.next(),
                    target_entries.next(),
                ),
                (Some(entry), None, Some(_), None)
                    if entry["to"].as_str() == Some(event.target.as_str())
                        && entry["delivered_to_inbox"].as_bool() == Some(true)
                        && entry["read_or_accepted"].as_bool() == Some(false)
            )
        });
    if seq <= event.seq
        || serde_json::to_value(&message)? != event.body
        || (!primary_match && !cc_match)
    {
        return Err(failure(
            "Peer message differs from its accepted operation or inbox result",
        ));
    }
    sent["operation"] = json!(op.id);
    sent["receipt"] = json!(format!("experience:event-{seq}@1"));
    Ok(sent)
}

/// A roster card names an outgoing publication, not its author's inbox. This
/// lookup does not follow reply_to or attached references. Since it authorizes
/// raw bytes, require the publisher's serialization, not just equal JSON.
pub(in crate::neural) fn roster_publication(db: &Connection, seq: i64, work: &str, author: &str, card: &Value) -> Result<bool> {
    let Some(e) = Event::get(db, seq)? else { return Ok(false) };
    if e.target != "user" || e.work != work || e.actor != author || card["author"] != author
        || card["kind"] != e.kind || card["created"] != e.created || card["record"] != e.body
        || card["reference"] != format!("object:{}", e.digest) { return Ok(false) }
    let bytes = match e.kind.as_str() {
        "reply" => serde_json::to_vec(&e.body)?,
        "message" => serde_json::to_vec(&serde_json::from_value::<tools::Message>(e.body.clone())?)?,
        _ => return Ok(false),
    };
    if crate::store::sha256_bytes(&bytes) != e.digest { return Ok(false) }
    published(db, &e)?;
    Ok(true)
}

// Count only an actual copy of this attributed message in the provider input.
// Reply addresses, references attached to the message and mentions in prose
// are not message bodies. A context-capacity recovery may withhold the body.
fn full_input(
    db: &Connection,
    s: &Snapshot,
    event: &Event,
    handle: &str,
) -> Result<Option<&'static str>> {
    let recipient_matches =
        event.target == s.actor || (event.target == "*" && event.invocation.is_none());
    if !recipient_matches
        || s.work != event.work
        || s.model.is_none()
        || tray::has_context_recovery(&s.data)
        || s.observation_through < event.seq
    {
        return Ok(None);
    }
    if let Some(incoming) = tray::new_events(&s.data)
        .iter()
        .find(|e| e["experience"] == handle)
    {
        if !event.incoming_matches(incoming) {
            return Err(failure("Incoming message differs from its publication"));
        }
        return Ok(Some("incoming_event"));
    }
    if event.in_operator_turn(s) {
        return Ok(Some("operator_turn"));
    }
    for r in supplied(db, s, &BTreeSet::from([handle]))? {
        if r.value["record"].is_object()
            && matches!(r.via, "selection" | "asset.read" | "persona.read")
        {
            if !event.experience_matches(r.value) {
                return Err(failure("Selected exchange differs from its publication"));
            }
            return Ok(Some(if r.via == "selection" {
                "selection"
            } else {
                "experience_read"
            }));
        }
    }
    let carried =
        |obs: &Value| event.incoming_matches(&obs["event"]) || event.record_matches(&obs["record"]);
    if tray::selected_resources(&s.data).iter().any(|v| {
        v["considered"] == handle
            && recall::authentic_selection(s, v)
            && carried(&v["observation_then"])
    }) {
        return Ok(Some("recalled_observation"));
    }
    Ok(None)
}

fn first_receipt(
    db: &Connection,
    event: &Event,
    handle: &str,
) -> Result<(Option<Value>, Vec<Value>)> {
    // Search forward in admission order. Timestamps can tie; an invocation
    // prepared before the sending decision cannot already contain this event.
    // The JSON predicates find candidates, not proof. Avoid re-verifying all
    // later choices just because they retained the same reply address.
    let sql = format!(
        "SELECT i.id,i.updated FROM invocations i JOIN objects s ON s.digest=i.snapshot
        WHERE i.rowid>(SELECT rowid FROM invocations WHERE id=?1) AND i.actor=?2 AND i.work=?3 AND i.state='accepted'
        AND instr(s.bytes,CAST(?4 AS BLOB))>0 AND (
            EXISTS(SELECT 1 FROM json_each({}) e WHERE
                json_extract(e.value,'$.experience')=?4 OR json_extract(e.value,'$.supplied_result.record.reference')=?4)
            OR EXISTS(SELECT 1 FROM json_each({}) r WHERE
                json_extract(r.value,'$.record.reference')=?4 OR json_extract(r.value,'$.considered')=?4)) ORDER BY i.rowid",
        tray::SQL_SNAP_NEW_EVENTS_JSON,
        tray::SQL_SNAP_SELECTED_RESOURCES_JSON,
    );
    let mut q = db.prepare(&sql)?;
    let mut rows = q.query(params![event.invocation, event.target, event.work, handle])?;
    let mut gaps = Vec::new();
    while let Some(row) = rows.next()? {
        let call: String = row.get(0)?;
        let evidence = provider_evidence::accepted(db, &event.target, &call, true).and_then(|a| {
            let via = full_input(db, &a.snapshot, event, handle)?;
            Ok(via.map(|via| (a, via)))
        });
        match evidence {
            Ok(Some((accepted, via))) => {
                let cites = |v: &Value| {
                    v.as_array()
                        .is_some_and(|refs| refs.iter().any(|r| r == handle))
                };
                return Ok((
                    Some(
                        json!({"decision":format!("experience:{call}@1"),"accepted_at":row.get::<_,i64>(1)?,
                    "via":via,"binding":accepted.binding,"cited_in_work":cites(&accepted.response["work"]["evidence"]),
                    "considered_for_character":tray::decision_considered_experience(&accepted.response).iter().any(|r| r == handle)}),
                    ),
                    gaps,
                ));
            }
            Ok(None) => (),
            Err(e) => {
                gaps.push(json!({"decision":format!("experience:{call}@1"),"reason":e.to_string()}))
            }
        }
    }
    Ok((None, gaps))
}

pub(super) fn direct(db: &Connection, event: &Event, parent: &Event) -> Result<Value> {
    let handle = parent.reference();
    let to = match parent.kind.as_str() {
        "user_message" if parent.invocation.is_none() => "user",
        "message" if parent.invocation.is_some() => parent.actor.as_str(),
        _ => return Err(failure("Not an addressed parent message")),
    };
    let actor_matches =
        event.actor == parent.target || (parent.target == "*" && parent.invocation.is_none());
    if event.work != parent.work
        || !actor_matches
        || event.target != to
        || event.seq <= parent.seq
        || event.body["reply_to"] != handle
    {
        return Err(failure(
            "Reply is not addressed to this message in its activity",
        ));
    }
    let (choice, sent) = published(db, event)?;
    let s = &choice.accepted.snapshot;
    if parent.seq > s.observation_through {
        return Err(failure("Parent message is later than the answering input"));
    }
    operations::check_observed_reply(db, s, to, &handle)?;
    let via = if let Some(via) = full_input(db, s, parent, &handle)? {
        via
    } else if tray::reply_targets(&s.data).iter().any(|r| {
        r["experience"] == handle
            && r["author"] == parent.actor
            && r["kind"] == parent.kind
            && r["received_at"] == parent.created
            && r["recipient_for_reply"] == to
    }) {
        "reply_address"
    } else {
        return Err(failure(
            "Reply has no matching supplied message or reply address",
        ));
    };
    Ok(
        json!({"event":event.seq,"message":event.reference(),"kind":event.kind,"sent_at":event.created,
            "text":event.body["text"],"sent":sent,"parent_via":via}),
    )
}

pub(super) fn exchange(db: &Connection, event: &Event) -> Result<Value> {
    let (choice, sent) = published(db, event)?;
    let s = &choice.accepted.snapshot;
    let timing = peer_timing::before_send(
        db,
        &s.work,
        &s.actor,
        &event.target,
        s.observation_through,
        s.cursor,
        event.seq,
    )?
    .map(|window| -> Result<Value> {
        let mut arrivals = Vec::new();
        for seq in window.arrivals {
            let earlier =
                Event::get(db, seq)?.ok_or_else(|| failure("Missing reciprocal peer event"))?;
            if earlier.kind == "message" {
                let (_, proof) = published(db, &earlier)?;
                arrivals.push(json!({"event":seq,"message":earlier.reference(),"sent":proof}));
            } else {
                arrivals.push(json!({"event":seq,"kind":earlier.kind,"actor":earlier.actor,"experience":earlier.reference()}));
            }
        }
        Ok(json!({"input_through":window.input_through,"from_recipient_before_send":arrivals}))
    })
    .transpose()?;
    let handle = event.reference();
    let (received, gaps) = first_receipt(db, event, &handle)?;
    // Only reciprocal, explicitly threaded peer.message operations in this
    // activity. The sender's next general status update isn't a direct reply.
    let mut q = db.prepare_cached(
        "SELECT e.seq FROM events e JOIN objects o USING(digest) WHERE e.work=?1 AND e.target=?2
        AND e.actor=?3 AND e.kind='message' AND e.seq>?4
        AND json_valid(CAST(o.bytes AS TEXT))
        AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.reply_to') END=?5
        ORDER BY e.seq",
    )?;
    let mut replies = Vec::new();
    let mut unverified = Vec::new();
    for seq in q.query_map(
        params![event.work, event.actor, event.target, event.seq, handle],
        |r| r.get::<_, i64>(0),
    )? {
        let seq = seq?;
        let result = Event::get(db, seq).and_then(|reply| {
            direct(
                db,
                &reply.ok_or_else(|| failure("Missing reply event"))?,
                event,
            )
        });
        match result {
            Ok(reply) => replies.push(reply),
            Err(error) => unverified.push(json!({"event":seq,"reason":error.to_string()})),
        }
    }
    let history = crate::neural::experience::linked_history(db, &event.target, &event.body)?;
    Ok(
        json!({"kind":"peer_exchange","work":event.work,"message":handle,"sent_at":event.created,
        "sender":event.actor,"recipient":event.target,"text":event.body["text"],"references":event.body["references"],
        "recipient_experience_scope_now":history,
        "sent":sent,"sending_window":timing,"received":received,"replies":replies,"unverified_inputs":gaps,"unverified_replies":unverified,
        "through_event":db.query_row("SELECT max(seq) FROM events",[],|r|r.get::<_,i64>(0))?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_snapshot(work: &str, actor: &str, call: &str) -> Snapshot {
        Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: call.to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: work.to_owned(),
            actor: actor.to_owned(),
            epoch: 1,
            model: Some("m1".to_owned()),
            cursor: 0,
            observation_through: 0,
            work_delivery_head: None,
            data: json!({"work": {"record": {"id": work, "kind": "task"}}}),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        }
    }

    fn record_choice(
        db: &Connection,
        snapshot: Snapshot,
        response: Value,
        first_event_exclusive: i64,
        last_event: i64,
    ) -> Choice {
        let call = snapshot.invocation.clone();
        let snap_digest = store::put(db, &snapshot).expect("put snapshot");
        let resp_digest = store::put(db, &response).expect("put response");
        let receipt_digest = store::put(db, &json!({"ok": true})).expect("put receipt");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
             VALUES(?1,?2,?3,'accepted',?4,?5,?6,1,1)",
            params![
                call,
                snapshot.work,
                snapshot.actor,
                snap_digest,
                resp_digest,
                receipt_digest
            ],
        )
        .expect("insert invocation");
        store::write(
            db,
            "decision_effects",
            &call,
            0,
            &json!({
                "owner": snapshot.actor,
                "work": snapshot.work,
                "model": snapshot.model,
                "first_event_exclusive": first_event_exclusive,
                "last_event": last_event,
                "response": format!("object:{resp_digest}")
            }),
            Some(&call),
        )
        .expect("write decision_effects");
        let accepted = provider_evidence::Accepted {
            input_digest: snap_digest,
            receipt_digest,
            snapshot,
            response,
            binding: "provider_completion",
        };
        Choice::from_accepted(db, accepted).expect("choice from accepted")
    }

    #[test]
    fn published_verifies_primary_and_cc_deliveries_across_multiple_ops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let call = "call-cc-1";
        let msg1 = tools::Message {
            to: "bob".to_owned(),
            cc: vec!["carol".to_owned(), "dave".to_owned()],
            text: "Syncing design".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let msg2 = tools::Message {
            to: "erin".to_owned(),
            cc: Vec::new(),
            text: "Separate note".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let ev_bob = store::event(db, "w1", "alice", "bob", "message", &msg1, Some(call)).unwrap();
        let ev_carol =
            store::event(db, "w1", "alice", "carol", "message", &msg1, Some(call)).unwrap();
        let ev_dave =
            store::event(db, "w1", "alice", "dave", "message", &msg1, Some(call)).unwrap();
        let res1_digest = store::put(
            db,
            &json!({
                "event": ev_bob,
                "delivered_to_inbox": true,
                "read_or_accepted": false,
                "cc_deliveries": [
                    {"to": "carol", "event": ev_carol, "delivered_to_inbox": true, "read_or_accepted": false},
                    {"to": "dave", "event": ev_dave, "delivered_to_inbox": true, "read_or_accepted": false}
                ]
            }),
        )
        .unwrap();
        let tr1 = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res1_digest}"), "context": "complete", "bootstrap": false}),
            Some(call),
        )
        .unwrap();

        let ev_erin =
            store::event(db, "w1", "alice", "erin", "message", &msg2, Some(call)).unwrap();
        let res2_digest = store::put(
            db,
            &json!({
                "event": ev_erin,
                "delivered_to_inbox": true,
                "read_or_accepted": false
            }),
        )
        .unwrap();
        let tr2 = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m2", "tool": "peer.message", "result": format!("object:{res2_digest}"), "context": "complete", "bootstrap": false}),
            Some(call),
        )
        .unwrap();

        let response = json!({
            "invocation": call,
            "operations": [
                {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg1).unwrap()},
                {"id": "m2", "tool": "peer.message", "input": serde_json::to_value(&msg2).unwrap()}
            ]
        });
        let choice = record_choice(db, test_snapshot("w1", "alice", call), response, 0, tr2);

        for (seq, expected_op, expected_tr) in [
            (ev_bob, "m1", tr1),
            (ev_carol, "m1", tr1),
            (ev_dave, "m1", tr1),
            (ev_erin, "m2", tr2),
        ] {
            let ev = Event::get(db, seq).unwrap().unwrap();
            let sent = published_in_choice(db, &choice, &ev).expect("published matches");
            assert_eq!(sent["operation"], json!(expected_op));
            assert_eq!(sent["receipt"], json!(format!("experience:event-{expected_tr}@1")));
        }
    }

    #[test]
    fn published_rejects_invalid_cc_delivery_receipts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let call = "call-cc-bad";
        let msg = tools::Message {
            to: "bob".to_owned(),
            cc: vec!["carol".to_owned(), "dave".to_owned(), "frank".to_owned()],
            text: "Hello".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let ev_bob = store::event(db, "w1", "alice", "bob", "message", &msg, Some(call)).unwrap();
        let ev_carol =
            store::event(db, "w1", "alice", "carol", "message", &msg, Some(call)).unwrap();
        let ev_dave =
            store::event(db, "w1", "alice", "dave", "message", &msg, Some(call)).unwrap();
        let ev_unlisted =
            store::event(db, "w1", "alice", "erin", "message", &msg, Some(call)).unwrap();
        let ev_frank =
            store::event(db, "w1", "alice", "frank", "message", &msg, Some(call)).unwrap();
        let res_digest = store::put(
            db,
            &json!({
                "event": ev_bob,
                "delivered_to_inbox": true,
                "read_or_accepted": false,
                "cc_deliveries": [
                    {"to": "carol", "event": ev_carol, "delivered_to_inbox": false, "read_or_accepted": false},
                    {"to": "dave", "event": ev_dave, "delivered_to_inbox": true, "read_or_accepted": true},
                    {"to": "erin", "event": ev_unlisted, "delivered_to_inbox": true, "read_or_accepted": false},
                    {"to": "bob", "event": ev_frank, "delivered_to_inbox": true, "read_or_accepted": false}
                ]
            }),
        )
        .unwrap();
        let tr = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res_digest}"), "context": "complete", "bootstrap": false}),
            Some(call),
        )
        .unwrap();
        let response = json!({
            "invocation": call,
            "operations": [
                {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg).unwrap()}
            ]
        });
        let choice = record_choice(db, test_snapshot("w1", "alice", call), response, 0, tr);

        assert!(published_in_choice(db, &choice, &Event::get(db, ev_bob).unwrap().unwrap()).is_ok());
        for bad_seq in [ev_carol, ev_dave, ev_unlisted, ev_frank] {
            let ev = Event::get(db, bad_seq).unwrap().unwrap();
            assert!(
                published_in_choice(db, &choice, &ev).is_err(),
                "expected tampered CC event {bad_seq} to be rejected"
            );
        }
    }

    #[test]
    fn published_rejects_competing_cc_claims_duplicate_cc_targets_and_bad_primary_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        // 1. Competing claim: op1 claims ev_bob as primary, tampered op2 claims ev_bob in cc_deliveries.
        let call1 = "call-competing-primary-cc";
        let msg1 = tools::Message {
            to: "bob".to_owned(),
            cc: Vec::new(),
            text: "Primary".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let msg2 = tools::Message {
            to: "erin".to_owned(),
            cc: vec!["bob".to_owned()],
            text: "Tampered CC".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let ev_bob = store::event(db, "w1", "alice", "bob", "message", &msg1, Some(call1)).unwrap();
        let res1 = store::put(
            db,
            &json!({"event": ev_bob, "delivered_to_inbox": true, "read_or_accepted": false}),
        )
        .unwrap();
        let _tr1 = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res1}"), "context": "complete", "bootstrap": false}),
            Some(call1),
        )
        .unwrap();
        let ev_erin =
            store::event(db, "w1", "alice", "erin", "message", &msg2, Some(call1)).unwrap();
        let res2 = store::put(
            db,
            &json!({
                "event": ev_erin,
                "delivered_to_inbox": true,
                "read_or_accepted": false,
                "cc_deliveries": [
                    {"to": "bob", "event": ev_bob, "delivered_to_inbox": true, "read_or_accepted": false}
                ]
            }),
        )
        .unwrap();
        let tr2 = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m2", "tool": "peer.message", "result": format!("object:{res2}"), "context": "complete", "bootstrap": false}),
            Some(call1),
        )
        .unwrap();
        let choice1 = record_choice(
            db,
            test_snapshot("w1", "alice", call1),
            json!({
                "invocation": call1,
                "operations": [
                    {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg1).unwrap()},
                    {"id": "m2", "tool": "peer.message", "input": serde_json::to_value(&msg2).unwrap()}
                ]
            }),
            0,
            tr2,
        );
        let err = published_in_choice(db, &choice1, &Event::get(db, ev_bob).unwrap().unwrap())
            .expect_err("competing primary + CC claim must fail");
        assert!(
            err.to_string()
                .contains("Competing operations claim the same published event"),
            "unexpected error: {err}"
        );

        // 2. Competing claim with an earlier tool_result (seq <= event.seq) must still be caught.
        let call2 = "call-competing-early-seq";
        let first_before_call2: i64 = db
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .unwrap();
        let predicted_ev_bob2 = first_before_call2 + 2;
        let res_early = store::put(
            db,
            &json!({
                "event": first_before_call2,
                "delivered_to_inbox": true,
                "read_or_accepted": false,
                "cc_deliveries": [
                    {"to": "bob", "event": predicted_ev_bob2, "delivered_to_inbox": true, "read_or_accepted": false}
                ]
            }),
        )
        .unwrap();
        let tr_early = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m0", "tool": "peer.message", "result": format!("object:{res_early}"), "context": "complete", "bootstrap": false}),
            Some(call2),
        )
        .unwrap();
        let ev_bob2 =
            store::event(db, "w1", "alice", "bob", "message", &msg1, Some(call2)).unwrap();
        assert_eq!(ev_bob2, predicted_ev_bob2);
        assert!(tr_early < ev_bob2);
        let res_real = store::put(
            db,
            &json!({"event": ev_bob2, "delivered_to_inbox": true, "read_or_accepted": false}),
        )
        .unwrap();
        let tr_real = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res_real}"), "context": "complete", "bootstrap": false}),
            Some(call2),
        )
        .unwrap();
        let choice2 = record_choice(
            db,
            test_snapshot("w1", "alice", call2),
            json!({
                "invocation": call2,
                "operations": [
                    {"id": "m0", "tool": "peer.message", "input": serde_json::to_value(&msg2).unwrap()},
                    {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg1).unwrap()}
                ]
            }),
            first_before_call2,
            tr_real,
        );
        let err = published_in_choice(db, &choice2, &Event::get(db, ev_bob2).unwrap().unwrap())
            .expect_err("earlier-seq competing claim must fail");
        assert!(
            err.to_string()
                .contains("Competing operations claim the same published event"),
            "unexpected error: {err}"
        );

        // 3. Duplicate `to` entries in cc_deliveries must be rejected for both CC events.
        let call3 = "call-dup-cc-to";
        let first_before_call3: i64 = db
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .unwrap();
        let msg_cc = tools::Message {
            to: "bob".to_owned(),
            cc: vec!["carol".to_owned()],
            text: "Dup target".to_owned(),
            references: Vec::new(),
            reply_to: None,
        };
        let ev_p3 =
            store::event(db, "w1", "alice", "bob", "message", &msg_cc, Some(call3)).unwrap();
        let ev_c3a =
            store::event(db, "w1", "alice", "carol", "message", &msg_cc, Some(call3)).unwrap();
        let ev_c3b =
            store::event(db, "w1", "alice", "carol", "message", &msg_cc, Some(call3)).unwrap();
        let res3 = store::put(
            db,
            &json!({
                "event": ev_p3,
                "delivered_to_inbox": true,
                "read_or_accepted": false,
                "cc_deliveries": [
                    {"to": "carol", "event": ev_c3a, "delivered_to_inbox": true, "read_or_accepted": false},
                    {"to": "carol", "event": ev_c3b, "delivered_to_inbox": true, "read_or_accepted": false}
                ]
            }),
        )
        .unwrap();
        let tr3 = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res3}"), "context": "complete", "bootstrap": false}),
            Some(call3),
        )
        .unwrap();
        let choice3 = record_choice(
            db,
            test_snapshot("w1", "alice", call3),
            json!({
                "invocation": call3,
                "operations": [
                    {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg_cc).unwrap()}
                ]
            }),
            first_before_call3,
            tr3,
        );
        assert!(published_in_choice(db, &choice3, &Event::get(db, ev_c3a).unwrap().unwrap()).is_err());
        assert!(published_in_choice(db, &choice3, &Event::get(db, ev_c3b).unwrap().unwrap()).is_err());

        // 4. cc_match requires primary event to be inside the choice and strictly < cc event.
        for (idx, bad_primary_kind) in ["null", "outside", "after"].into_iter().enumerate() {
            let call4 = format!("call-bad-primary-{idx}");
            let first_before: i64 = db
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
                .unwrap();
            let ev_cc = store::event(
                db,
                "w1",
                "alice",
                "carol",
                "message",
                &msg_cc,
                Some(call4.as_str()),
            )
            .unwrap();
            let ev_after = store::event(
                db,
                "w1",
                "alice",
                "bob",
                "message",
                &msg_cc,
                Some(call4.as_str()),
            )
            .unwrap();
            let primary_val = match bad_primary_kind {
                "null" => Value::Null,
                "outside" => json!(first_before),
                "after" => json!(ev_after),
                _ => unreachable!(),
            };
            let res4 = store::put(
                db,
                &json!({
                    "event": primary_val,
                    "delivered_to_inbox": true,
                    "read_or_accepted": false,
                    "cc_deliveries": [
                        {"to": "carol", "event": ev_cc, "delivered_to_inbox": true, "read_or_accepted": false}
                    ]
                }),
            )
            .unwrap();
            let tr4 = store::event(
                db,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "m1", "tool": "peer.message", "result": format!("object:{res4}"), "context": "complete", "bootstrap": false}),
                Some(call4.as_str()),
            )
            .unwrap();
            let choice4 = record_choice(
                db,
                test_snapshot("w1", "alice", &call4),
                json!({
                    "invocation": call4.as_str(),
                    "operations": [
                        {"id": "m1", "tool": "peer.message", "input": serde_json::to_value(&msg_cc).unwrap()}
                    ]
                }),
                first_before,
                tr4,
            );
            assert!(
                published_in_choice(db, &choice4, &Event::get(db, ev_cc).unwrap().unwrap())
                    .is_err(),
                "expected bad primary ({bad_primary_kind}) CC receipt to be rejected"
            );
        }
    }
}
