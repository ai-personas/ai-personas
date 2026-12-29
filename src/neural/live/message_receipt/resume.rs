//! What became of one operator's decision request? Inspect the permission
//! write and inputs made against it, not the nearest decision in the timeline.
mod registration;
use super::{rejection::Refused, Event};
use crate::neural::{
    accepted_choice::Choice,
    context::Snapshot,
    failure,
    operations,
    protocol::Continuation,
    provider_evidence,
    store::{self, Record},
    tools, tray, Result,
};
use registration::Registration;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn successor(n: i64) -> Result<i64> {
    n.checked_add(1)
        .ok_or_else(|| failure("Invalid participation revision"))
}

fn input(
    db: &Connection,
    e: &Event,
    call: &str,
    s: &Snapshot,
    reg: &Registration,
) -> Result<Value> {
    if s.invocation != call
        || s.work != e.work
        || s.actor != e.target
        || !(reg.first.reference.revision..=reg.last_pending).contains(&s.participation_revision)
    {
        return Err(failure(
            "Call is not based on the participation holding this permission",
        ));
    }
    let handle = s.data["work"]["reference"]
        .as_str()
        .ok_or_else(|| failure("Missing input brief"))?;
    let b = store::exact(db, handle)?;
    if b.reference.kind != "work"
        || b.reference.id != e.work
        || b.reference.handle() != handle
        || b.body["id"] != e.work
        || (s.model.is_some() && s.data["work"]["record"] != b.body)
    {
        return Err(failure("Input brief differs from its recorded edition"));
    }
    let reference = e.reference();
    let mut entries = tray::new_events_opt(&s.data)
        .ok_or_else(|| failure("Missing input inbox"))?
        .iter()
        .filter(|v| v["event"] == e.seq || v["experience"] == reference);
    let part = tray::participation(&s.data);
    if s.model.is_none() {
        if entries.next().is_some()
            || !part["pending_resume"].is_null()
            || s.data["work"]["record"]["stage"] != "character_initialization"
        {
            return Err(failure("Inconsistent initialization input"));
        }
        return Ok(json!({"notice":"withheld_for_initialization","brief":handle}));
    }
    if part["pending_resume"] != reg.first.body["pending_resume"]
        || part["continuation"] != reg.first.body["continuation"]
        || s.cursor < e.seq
        || s.observation_through < e.seq
    {
        return Err(failure(
            "Missing request or preserved choice in frozen input",
        ));
    }
    let incoming = entries
        .next()
        .ok_or_else(|| failure("Missing request inbox entry"))?;
    if entries.next().is_some()
        || incoming["experience"] != reference
        || incoming["created"] != e.created
    {
        return Err(failure("Ambiguous or inconsistent request entry"));
    }
    let notice = if !tray::has_context_recovery(&s.data) {
        if !e.incoming_matches(incoming) {
            return Err(failure("Input differs from the original decision request"));
        }
        "reason"
    } else {
        // Capacity recovery can carry the marker and address without the reason.
        let address = format!("object:{}", e.digest);
        let mut metadata = crate::neural::context::reference_metadata(db, &address)?;
        metadata["tool"] = Value::Null;
        metadata["operation"] = Value::Null;
        let mut full = incoming.clone();
        full["body"] = e.body.clone();
        if !e.incoming_matches(&full) || incoming["body"] != metadata {
            return Err(failure("Recovery input differs from the request metadata"));
        }
        "metadata"
    };
    Ok(json!({"notice":notice,"brief":handle}))
}

/// Validate the adopted continuation against the accepted choice, accounting
/// for deterministic adoption-time normalizations (`strip_dead_workcell_wait_events`,
/// filling blank `Wait`/`Stop` `reason` from `work.reason`, `auto_ready_purpose`,
/// `auto_wait_after_claimed_complete`, and `$id` wait alias binding).
/// Do not re-run adoption or resolve against current heads.
fn adopted(db: &Connection, c: &Choice, written: &Record) -> Result<()> {
    let b = &written.body;
    let r = &c.accepted.response;
    let s = &c.accepted.snapshot;
    let actual_cont = &b["continuation"];
    let ops = r["operations"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let work_reason = r["work"]["reason"].as_str().unwrap_or("");
    let next: Continuation = serde_json::from_value(r["continuation"].clone())?;

    match next {
        Continuation::Ready { purpose } => {
            let exact = Continuation::Ready {
                purpose: purpose.clone(),
            };
            if *actual_cont == serde_json::to_value(&exact)? {
                return Ok(());
            }
            let has_external_turn_op = ops
                .iter()
                .any(|op| op["tool"].as_str().is_some_and(tools::is_external));
            let issues_claimed_complete_delivery = ops.iter().any(|op| {
                op["tool"]
                    .as_str()
                    .is_some_and(|t| operations::is_claimed_complete_delivery_op(t, &op["input"]))
            });
            if !has_external_turn_op && issues_claimed_complete_delivery {
                let reason = if !purpose.trim().is_empty() {
                    purpose
                } else {
                    operations::AUTO_WAIT_CLAIMED_COMPLETE_FALLBACK_REASON.to_owned()
                };
                let auto_wait = Continuation::Wait {
                    reason,
                    wake_at_unix: None,
                    on_events: vec!["user_message".to_owned(), "peer_message".to_owned()],
                    on_peer_settled: Vec::new(),
                    on_peer_publication: Vec::new(),
                };
                if *actual_cont == serde_json::to_value(&auto_wait)? {
                    return Ok(());
                }
            }
            Err(failure(
                "Adopted continuation differs from the accepted choice",
            ))
        }
        Continuation::Stop { reason } => {
            let exact = Continuation::Stop {
                reason: reason.clone(),
            };
            if *actual_cont == serde_json::to_value(&exact)? {
                return Ok(());
            }
            if reason.trim().is_empty() && !work_reason.trim().is_empty() {
                let filled = Continuation::Stop {
                    reason: work_reason.to_owned(),
                };
                if *actual_cont == serde_json::to_value(&filled)? {
                    return Ok(());
                }
            }
            Err(failure(
                "Adopted continuation differs from the accepted choice",
            ))
        }
        Continuation::Wait {
            reason,
            wake_at_unix,
            mut on_events,
            on_peer_settled,
            on_peer_publication,
        } => {
            let leaving_or_declining = ops.iter().any(|op| {
                op["tool"].as_str() == Some("work.leave")
                    || (op["tool"].as_str() == Some("peer.respond")
                        && op["input"]["accept"].as_bool() == Some(false))
            });
            let accepting_this_turn = ops.iter().any(|op| {
                op["tool"].as_str() == Some("peer.respond")
                    && op["input"]["accept"].as_bool() == Some(true)
            });
            let has_async_op = ops
                .iter()
                .any(|op| op["tool"].as_str().is_some_and(operations::is_async_wait_tool));
            let has_async_or_workcell_or_reply =
                r.get("reply").is_some_and(|v| !v.is_null()) || has_async_op;
            let has_peer_message = ops
                .iter()
                .any(|op| op["tool"].as_str() == Some("peer.message"));
            let delivering_this_turn = ops
                .iter()
                .any(|op| op["tool"].as_str() == Some("result.deliver"));
            let has_internal_read_query = ops.iter().any(|op| {
                op["tool"]
                    .as_str()
                    .is_some_and(operations::is_auto_ready_internal_query_tool)
            });
            let is_social = s.data["work"]["record"]["kind"].as_str() == Some("social");

            let eligible_auto_ready = if !leaving_or_declining
                && !is_social
                && accepting_this_turn
                && !has_async_or_workcell_or_reply
            {
                Some(operations::AUTO_READY_ACCEPT_PURPOSE)
            } else if !leaving_or_declining
                && has_internal_read_query
                && !has_async_or_workcell_or_reply
                && !has_peer_message
                && !delivering_this_turn
            {
                Some(operations::AUTO_READY_INTERNAL_QUERY_PURPOSE)
            } else {
                None
            };
            if let Some(purpose) = eligible_auto_ready {
                let auto_ready = Continuation::Ready {
                    purpose: purpose.to_owned(),
                };
                if *actual_cont == serde_json::to_value(&auto_ready)? {
                    return Ok(());
                }
            }

            let actual_events = actual_cont
                .get("on_events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let can_strip_dead_workcell =
                eligible_auto_ready != Some(operations::AUTO_READY_ACCEPT_PURPOSE)
                    && on_events
                        .iter()
                        .any(|e| operations::is_dead_workcell_wait_event(e))
                    && !ops
                        .iter()
                        .any(|op| op["tool"].as_str() == Some("workcell.dispatch"))
                    && !delivering_this_turn
                    && on_events.iter().any(|e| {
                        !operations::is_dead_workcell_wait_event(e)
                            && !e.trim().is_empty()
                            && (e.starts_with('$')
                                || e.starts_with("human_request:")
                                || store::is_known_wait_event_filter(e))
                    });
            if can_strip_dead_workcell {
                let stripped: Vec<String> = on_events
                    .iter()
                    .filter(|e| !operations::is_dead_workcell_wait_event(e))
                    .cloned()
                    .collect();
                if actual_events.len() == stripped.len() {
                    on_events = stripped;
                }
            }

            for (i, trigger) in on_events.iter_mut().enumerate() {
                let Some(id) = trigger.strip_prefix('$') else {
                    continue;
                };
                let actual = actual_events.get(i).unwrap_or(&Value::Null);
                let reference = actual
                    .as_str()
                    .filter(|s| s.starts_with("human_request:"))
                    .ok_or_else(|| failure("Missing bound outside step in wait"))?;
                let tool = ops
                    .iter()
                    .find(|op| op["id"] == id)
                    .and_then(|op| op["tool"].as_str())
                    .ok_or_else(|| failure("Missing wait alias operation"))?;
                let (op, result, _) = c.operation(db, tool, "reference", actual)?;
                if op.id != id
                    || !c.issued_alias(db, &op, &store::exact(db, reference)?, &result)?
                {
                    return Err(failure("Different outside step in adopted wait"));
                }
                *trigger = reference.into();
            }

            let reason_was_blank = reason.trim().is_empty();
            let mut normalized = Continuation::Wait {
                reason,
                wake_at_unix,
                on_events,
                on_peer_settled,
                on_peer_publication,
            };
            if *actual_cont == serde_json::to_value(&normalized)? {
                return Ok(());
            }
            if reason_was_blank && !work_reason.trim().is_empty() {
                if let Continuation::Wait { reason, .. } = &mut normalized {
                    *reason = work_reason.to_owned();
                }
                if *actual_cont == serde_json::to_value(&normalized)? {
                    return Ok(());
                }
            }
            Err(failure(
                "Adopted continuation differs from the accepted choice",
            ))
        }
    }
}

struct Call<'a> {
    id: &'a str,
    state: &'a str,
    source: &'a str,
    response: Option<&'a str>,
    receipt: Option<&'a str>,
    completion_order: Option<i64>,
}

fn attempt(db: &Connection, e: &Event, reg: &Registration, record: &Call<'_>) -> Result<Value> {
    let (call, state, source) = (record.id, record.state, record.source);
    let mut a = json!({"invocation":call,"state":state,"snapshot":format!("object:{source}")});
    let observed = match state {
        "accepted" => {
            let completed = provider_evidence::accepted(db, &e.target, call, true)?;
            let s = &completed.snapshot;
            let observed = input(db, e, call, s, reg)?;
            let n = successor(s.participation_revision)?;
            let written =
                store::exact(db, &format!("participation:{}@{n}", reg.first.reference.id))?;
            if reg.clearing_writer.as_deref() != Some(call)
                || s.participation_revision != reg.last_pending
                || !store::written_by(db, &written, call)?
                || written.body["cursor"] != s.cursor
                || written.body["work"] != e.work
                || written.body["persona"] != e.target
                || !written.body["pending_resume"].is_null()
            {
                return Err(failure(
                    "No matching participation write consuming the decision request",
                ));
            }
            a["binding"] = json!(completed.binding);
            a["participation"] = json!(written.reference.handle());
            if s.model.is_some() {
                let choice = Choice::from_accepted(db, completed)?;
                adopted(db, &choice, &written)?;
                a["decision"] = json!(format!("experience:{call}@1"));
                a["continuation"] = written.body["continuation"].clone();
                a["tools_chosen"] = json!(choice.accepted.response["operations"]
                    .as_array()
                    .ok_or_else(|| failure("Missing recorded operations"))?
                    .iter()
                    .map(|op| &op["tool"])
                    .collect::<Vec<_>>());
            }
            observed
        }
        "rejected" => {
            let seq: i64 = db.query_row(
                "SELECT seq FROM events WHERE invocation=?1 AND kind='decision_rejected'",
                [call],
                |r| r.get(0),
            )?;
            let post = Event::get(db, seq)?.ok_or_else(|| failure("Missing rejection notice"))?;
            let refused = Refused::load(db, &post)?;
            let observed = input(db, e, call, &refused.input, reg)?;
            a["rejection_event"] = json!(seq);
            a["reason"] = post.body["reason"].clone();
            a["binding"] = refused.links["binding"].clone();
            observed
        }
        "unverified_response" => {
            return Err(failure(
                "The runtime could not verify the input for this returned response",
            ))
        }
        _ => {
            let s: Snapshot = store::object(db, source)?;
            let observed = input(db, e, call, &s, reg)?;
            if matches!(state, "responded" | "canceled_response")
                || record.response.is_some()
                || record.completion_order.is_some()
            {
                // A provider can finish before adoption, or return after a stop.
                // Verify what it received; never interpret the unadopted reply as work.
                let disposition = match state {
                    "responded" | "interrupted" => "responded",
                    "canceled_response" => "canceled_response",
                    _ => {
                        return Err(failure(
                            "Completion does not agree with the invocation state",
                        ))
                    }
                };
                let (_, binding) = provider_evidence::unadopted_reply(
                    db,
                    &s,
                    [
                        source,
                        record
                            .response
                            .ok_or_else(|| failure("Missing returned response"))?,
                        record
                            .receipt
                            .ok_or_else(|| failure("Missing completion receipt"))?,
                    ],
                    disposition,
                    None,
                )?;
                a["binding"] = json!(binding);
            }
            observed
        }
    };
    if a["binding"].is_string() {
        a["response"] = json!(format!(
            "object:{}",
            record
                .response
                .ok_or_else(|| failure("Missing response address"))?
        ));
        a["receipt"] = json!(format!(
            "object:{}",
            record
                .receipt
                .ok_or_else(|| failure("Missing receipt address"))?
        ));
    }
    a["input"] = observed;
    Ok(a)
}

pub(super) fn report(db: &Connection, e: &Event) -> Result<Value> {
    let reg = Registration::read(db, e)?;
    // Admission order, not wall time. Don't miss a consuming write merely
    // because its alleged writer has a missing or substituted snapshot.
    let sql = format!(
        "WITH target_invocations AS (
          SELECT rowid, id, state, snapshot, response, receipt
          FROM invocations
          WHERE id = ?6
          UNION
          SELECT rowid, id, state, snapshot, response, receipt
          FROM invocations
          WHERE work = ?1 AND actor = ?2 AND state NOT GLOB 'probe_*'
        )
        SELECT i.id,i.state,i.snapshot,i.response,i.receipt,v.rowid,
        CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN CASE
          WHEN json_extract(CAST(s.bytes AS TEXT),'$.purpose')='isolated_character_assessment' THEN 0
          WHEN json_type(CAST(s.bytes AS TEXT),'$.participation_revision')='integer' THEN
            json_extract(CAST(s.bytes AS TEXT),'$.participation_revision') BETWEEN ?3 AND ?4 OR
            coalesce({}=?5,0)
        END END FROM target_invocations i LEFT JOIN objects s ON s.digest=i.snapshot
        LEFT JOIN versions v ON v.kind='provider_completion' AND v.id=i.id AND v.revision=1 AND v.invocation=i.id
        ORDER BY i.rowid",
        tray::SQL_SNAP_PENDING_RESUME_EVENT,
    );
    let mut q = db.prepare_cached(&sql)?;
    let mut rows = q.query(params![
        e.work,
        e.target,
        reg.first.reference.revision,
        reg.last_pending,
        e.reference(),
        reg.clearing_writer
    ])?;
    let mut attempts = Vec::new();
    let mut unplaced = 0;
    while let Some(row) = rows.next()? {
        let call = row.get_ref(0)?.as_str()?;
        let state = row.get_ref(1)?.as_str()?;
        // Even an unadopted completion has a write order. A missing or
        // replaced input must not quietly erase an intermediate refusal.
        let order: Option<i64> = row.get(5)?;
        let basis: Option<bool> = row.get(6)?;
        let inside = order.is_some_and(|n| {
            n > reg.registered_write && reg.cleared_write.is_none_or(|end| n < end)
        });
        if !inside && basis != Some(true) && reg.clearing_writer.as_deref() != Some(call) {
            if order.is_none() && basis.is_none() {
                unplaced += 1;
            }
            continue;
        }
        let result = if reg.clearing_writer.as_deref() == Some(call) && state != "accepted" {
            Err(failure("Participation write without an accepted decision"))
        } else {
            attempt(
                db,
                e,
                &reg,
                &Call {
                    id: call,
                    state,
                    source: row.get_ref(2)?.as_str()?,
                    response: row.get_ref(3)?.as_str_or_null()?,
                    receipt: row.get_ref(4)?.as_str_or_null()?,
                    completion_order: order,
                },
            )
        };
        attempts.push(
            result.unwrap_or_else(|err| json!({"invocation":call,"unavailable":err.to_string()})),
        );
    }
    if let Some(call) = &reg.clearing_writer {
        if !attempts.iter().any(|a| a["invocation"] == call.as_str()) {
            attempts
                .push(json!({"invocation":call,"unavailable":"Participation writer not found"}));
        }
    }
    let through: i64 = db.query_row("SELECT MAX(seq) FROM events", [], |r| r.get(0))?;
    Ok(
        json!({"kind":"decision_request","event":e.seq,"source":format!("object:{}",e.digest),"through":through,
            "request":e.reference(),"operator":e.actor,"recipient":e.target,"work":e.work,"created":e.created,
            "reason":e.body["reason"],"brief":e.body["brief"],"previous_participation":reg.prior.reference.handle(),
            "preserved":reg.prior.body["continuation"],"registered_participation":reg.first.reference.handle(),
            "operator_receipt":reg.operator_receipt,"permission_pending":reg.cleared_write.is_none(),"attempts":attempts,"unplaced_calls":unplaced}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn make_choice(
        db: &Connection,
        call: &str,
        work_kind: &str,
        response: Value,
        first_event_exclusive: i64,
        last_event: i64,
    ) -> Choice {
        let snapshot = Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: call.to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: "w1".to_owned(),
            actor: "alice".to_owned(),
            epoch: 1,
            model: Some("m1".to_owned()),
            cursor: 0,
            observation_through: 0,
            work_delivery_head: None,
            data: json!({"work": {"record": {"id": "w1", "kind": work_kind}}}),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        };
        let snap_digest = store::put(db, &snapshot).unwrap();
        let resp_digest = store::put(db, &response).unwrap();
        let receipt_digest = store::put(db, &json!({"ok": true})).unwrap();
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
             VALUES(?1,'w1','alice','accepted',?2,?3,?4,1,1)",
            params![call, snap_digest, resp_digest, receipt_digest],
        )
        .unwrap();
        store::write(
            db,
            "decision_effects",
            call,
            0,
            &json!({
                "owner": "alice",
                "work": "w1",
                "model": "m1",
                "first_event_exclusive": first_event_exclusive,
                "last_event": last_event,
                "response": format!("object:{resp_digest}")
            }),
            Some(call),
        )
        .unwrap();
        Choice::from_accepted(
            db,
            provider_evidence::Accepted {
                input_digest: snap_digest,
                receipt_digest,
                snapshot,
                response,
                binding: "provider_completion",
            },
        )
        .unwrap()
    }

    fn written_record(continuation: &Continuation) -> Record {
        Record {
            reference: store::Reference {
                kind: "participation".to_owned(),
                id: "w1/alice".to_owned(),
                revision: 2,
                digest: "d".to_owned(),
            },
            body: json!({"continuation": serde_json::to_value(continuation).unwrap()}),
        }
    }

    #[test]
    fn adopted_accepts_stripped_dead_workcell_events_before_human_request_alias_and_blank_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let call = "call-strip-alias";
        let hr = store::write(
            db,
            "human_request",
            "help-1",
            0,
            &json!({"work": "w1", "requester": "alice", "state": "open"}),
            Some(call),
        )
        .unwrap();
        let res_digest = store::put(db, &json!({"reference": hr.handle(), "state": "open"})).unwrap();
        let tr_seq = store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "h1", "tool": "human.request", "result": format!("object:{res_digest}"), "context": "complete", "bootstrap": false}),
            Some(call),
        )
        .unwrap();

        let response = json!({
            "invocation": call,
            "work": {"reason": "Waiting on human field check"},
            "operations": [
                {"id": "h1", "tool": "human.request", "input": {"title": "Check", "action": "Verify"}}
            ],
            "continuation": {
                "kind": "wait",
                "reason": "",
                "wake_at_unix": null,
                "on_events": ["delegated_task_completed", "$h1", "delegated_consultation", "user_message"]
            },
            "reply": null
        });
        let choice = make_choice(db, call, "task", response, 0, tr_seq);

        // Stripped dead workcell events shift $h1 from index 1 -> index 0 and fill blank reason.
        let stripped = written_record(&Continuation::Wait {
            reason: "Waiting on human field check".to_owned(),
            wake_at_unix: None,
            on_events: vec![hr.handle(), "user_message".to_owned()],
            on_peer_settled: Vec::new(),
            on_peer_publication: Vec::new(),
        });
        assert!(adopted(db, &choice, &stripped).is_ok());

        // Unstripped wait (when a live workcell existed) still validates too.
        let unstripped = written_record(&Continuation::Wait {
            reason: "Waiting on human field check".to_owned(),
            wake_at_unix: None,
            on_events: vec![
                "delegated_task_completed".to_owned(),
                hr.handle(),
                "delegated_consultation".to_owned(),
                "user_message".to_owned(),
            ],
            on_peer_settled: Vec::new(),
            on_peer_publication: Vec::new(),
        });
        assert!(adopted(db, &choice, &unstripped).is_ok());

        // Tampered reason or dropped alias is rejected.
        let bad_reason = written_record(&Continuation::Wait {
            reason: "Fabricated reason".to_owned(),
            wake_at_unix: None,
            on_events: vec![hr.handle(), "user_message".to_owned()],
            on_peer_settled: Vec::new(),
            on_peer_publication: Vec::new(),
        });
        assert!(adopted(db, &choice, &bad_reason).is_err());

        let dropped_alias = written_record(&Continuation::Wait {
            reason: "Waiting on human field check".to_owned(),
            wake_at_unix: None,
            on_events: vec!["user_message".to_owned()],
            on_peer_settled: Vec::new(),
            on_peer_publication: Vec::new(),
        });
        assert!(adopted(db, &choice, &dropped_alias).is_err());
    }

    #[test]
    fn adopted_accepts_blank_stop_reason_auto_ready_and_auto_wait_and_rejects_invalid_transitions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        // 1. Blank Stop reason filled from work.reason
        let stop_choice = make_choice(
            db,
            "call-stop",
            "task",
            json!({
                "invocation": "call-stop",
                "work": {"reason": "All deliverables verified"},
                "operations": [],
                "continuation": {"kind": "stop", "reason": ""},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &stop_choice,
            &written_record(&Continuation::Stop {
                reason: "All deliverables verified".to_owned()
            })
        )
        .is_ok());
        assert!(adopted(
            db,
            &stop_choice,
            &written_record(&Continuation::Stop {
                reason: "Tampered".to_owned()
            })
        )
        .is_err());

        // 2. auto_ready_purpose Branch 1 (peer.respond accept on task)
        let accept_choice = make_choice(
            db,
            "call-accept",
            "task",
            json!({
                "invocation": "call-accept",
                "work": {"reason": "Joining task"},
                "operations": [{"id": "p1", "tool": "peer.respond", "input": {"accept": true, "reason": "ok", "commitment": "build"}}],
                "continuation": {"kind": "wait", "reason": "waiting", "on_events": ["user_message"]},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &accept_choice,
            &written_record(&Continuation::Ready {
                purpose: operations::AUTO_READY_ACCEPT_PURPOSE.to_owned()
            })
        )
        .is_ok());

        // 3. auto_ready_purpose Branch 2 (human.requests) vs guarded by peer.message / reply
        let query_choice = make_choice(
            db,
            "call-query",
            "task",
            json!({
                "invocation": "call-query",
                "work": {"reason": "Inspect requests"},
                "operations": [{"id": "q1", "tool": "human.requests", "input": {}}],
                "continuation": {"kind": "wait", "reason": "waiting", "on_events": ["user_message"]},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &query_choice,
            &written_record(&Continuation::Ready {
                purpose: operations::AUTO_READY_INTERNAL_QUERY_PURPOSE.to_owned()
            })
        )
        .is_ok());

        let dev_with_msg_choice = make_choice(
            db,
            "call-dev-msg",
            "task",
            json!({
                "invocation": "call-dev-msg",
                "work": {"reason": "Log note and ask peer"},
                "operations": [
                    {"id": "d1", "tool": "development.update", "input": {}},
                    {"id": "m1", "tool": "peer.message", "input": {"to": "bob", "text": "check"}}
                ],
                "continuation": {"kind": "wait", "reason": "waiting on bob", "on_events": ["peer_message"]},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &dev_with_msg_choice,
            &written_record(&Continuation::Ready {
                purpose: operations::AUTO_READY_INTERNAL_QUERY_PURPOSE.to_owned()
            })
        )
        .is_err());

        // 4. auto_wait_after_claimed_complete (Ready -> Wait)
        let deliver_choice = make_choice(
            db,
            "call-deliver",
            "task",
            json!({
                "invocation": "call-deliver",
                "work": {"reason": "Delivered complete package"},
                "operations": [
                    {"id": "del1", "tool": "result.deliver", "input": {"scope": "claimed_complete", "remaining": []}}
                ],
                "continuation": {"kind": "ready", "purpose": "Await feedback"},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &deliver_choice,
            &written_record(&Continuation::Wait {
                reason: "Await feedback".to_owned(),
                wake_at_unix: None,
                on_events: vec!["user_message".to_owned(), "peer_message".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            })
        )
        .is_ok());
        // Tampered on_events on auto_wait is rejected
        assert!(adopted(
            db,
            &deliver_choice,
            &written_record(&Continuation::Wait {
                reason: "Await feedback".to_owned(),
                wake_at_unix: None,
                on_events: vec!["delivery".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            })
        )
        .is_err());

        // 5. Branch-1 accept turn cannot accept a tampered stripped Wait, while Branch-2 internal
        // query still allows dead-workcell stripping when auto-ready was suppressed by live outbox.
        let accept_dead_wc_choice = make_choice(
            db,
            "call-accept-dead-wc",
            "task",
            json!({
                "invocation": "call-accept-dead-wc",
                "work": {"reason": "Joining task"},
                "operations": [{"id": "p1", "tool": "peer.respond", "input": {"accept": true, "reason": "ok", "commitment": "build"}}],
                "continuation": {"kind": "wait", "reason": "waiting", "on_events": ["delegated_task_completed", "user_message"]},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &accept_dead_wc_choice,
            &written_record(&Continuation::Ready {
                purpose: operations::AUTO_READY_ACCEPT_PURPOSE.to_owned()
            })
        )
        .is_ok());
        assert!(adopted(
            db,
            &accept_dead_wc_choice,
            &written_record(&Continuation::Wait {
                reason: "waiting".to_owned(),
                wake_at_unix: None,
                on_events: vec!["user_message".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            })
        )
        .is_err());

        let query_dead_wc_choice = make_choice(
            db,
            "call-query-dead-wc",
            "task",
            json!({
                "invocation": "call-query-dead-wc",
                "work": {"reason": "Inspect requests"},
                "operations": [{"id": "q1", "tool": "human.requests", "input": {}}],
                "continuation": {"kind": "wait", "reason": "waiting", "on_events": ["delegated_task_completed", "user_message"]},
                "reply": null
            }),
            0,
            0,
        );
        assert!(adopted(
            db,
            &query_dead_wc_choice,
            &written_record(&Continuation::Wait {
                reason: "waiting".to_owned(),
                wake_at_unix: None,
                on_events: vec!["user_message".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            })
        )
        .is_ok());
    }
}
