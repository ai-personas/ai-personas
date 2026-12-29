//! Posting order is not reading order. A reciprocal message may have reached
//! the inbox after a decision's input was frozen but before its send committed.
use super::{failure, store, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

pub(super) struct Window {
    pub input_through: i64,
    pub arrivals: Vec<i64>,
}

impl Window {
    // The recipient and sender can already discover these *same-activity*
    // exchanges. Supply a bounded address, not either party's private input,
    // or another automatic copy of old message bodies and attachments.
    pub fn cue(&self) -> Option<Value> {
        self.arrivals.last().map(|latest| {
            json!({
                "count": self.arrivals.len(),
                "latest": format!("experience:event-{latest}@1"),
                "crossed_in_flight": true,
                "note": "Sender wrote before seeing newer messages or coordination events; reconcile against current state before reversing ownership or plans."
            })
        })
    }
}

pub(super) fn before_send(
    db: &Connection,
    work: &str,
    sender: &str,
    recipient: &str,
    input_through: i64,
    cursor: i64,
    sent: i64,
) -> Result<Option<Window>> {
    if sender == recipient || recipient == "user" {
        return Ok(None);
    }
    // The participation cursor is filtered and is NOT a station-wide clock.
    if input_through < cursor || input_through >= sent || input_through < 0 {
        return Err(failure(
            "Peer message has an inconsistent sending input boundary",
        ));
    }
    let arrivals = if recipient == "*" {
        let mut q = db.prepare(
            "SELECT seq FROM events WHERE work=?1 AND target IN (?2, '*')
            AND seq>?3 AND seq<?4
            AND (
                (invocation IS NOT NULL AND actor<>?2 AND (
                    kind IN ('message','agreement_proposed','agreement_response','handoff_offered','handoff_resolved','responsibility_accepted','commitment_changed','outcome_changed','participation_left')
                    OR (target='*' AND kind IN ('delivery','package_review'))
                ))
                OR (invocation IS NULL AND (
                    kind IN ('agreement_proposed','agreement_response','user_message','requirements_amended')
                    OR (target='*' AND kind='package_review')
                ))
            )
            ORDER BY seq",
        )?;
        let rows = q
            .query_map(params![work, sender, input_through, sent], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        rows
    } else {
        let mut q = db.prepare(
            "SELECT seq FROM events WHERE work=?1 AND target IN (?2, '*')
            AND seq>?4 AND seq<?5
            AND (
                (invocation IS NOT NULL AND actor=?3 AND (
                    kind IN ('message','agreement_proposed','agreement_response','handoff_offered','handoff_resolved','responsibility_accepted','commitment_changed','outcome_changed','participation_left','requester_message','requester_review')
                    OR (target='*' AND kind IN ('delivery','package_review'))
                ))
                OR (invocation IS NULL AND (
                    kind IN ('agreement_proposed','agreement_response','user_message','requirements_amended')
                    OR (target='*' AND kind='package_review')
                ))
            )
            ORDER BY seq",
        )?;
        let rows = q
            .query_map(params![work, sender, recipient, input_through, sent], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        rows
    };
    Ok(Some(Window {
        input_through,
        arrivals,
    }))
}

#[derive(Clone, Deserialize)]
struct InputBoundary {
    actor: String,
    work: String,
    invocation: String,
    cursor: i64,
    observation_through: i64,
}

const BOUNDARY_CACHE_CAPACITY: usize = 256;

#[derive(Default)]
struct BoundaryCache {
    entries: HashMap<String, InputBoundary>,
    order: VecDeque<String>,
}

/// Content-addressed snapshot headers are immutable; cache the small
/// `InputBoundary` projection by SHA-256 digest (still checking object
/// existence in `db`) so multi-event turns and concurrent readers do not
/// repeatedly deserialize 140–510 KB `Snapshot` blobs.
fn cached_boundary(db: &Connection, digest: &str) -> Result<InputBoundary> {
    static CACHE: OnceLock<Mutex<BoundaryCache>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(BoundaryCache::default()));
    let hit = lock
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .entries
        .get(digest)
        .cloned();
    if let Some(boundary) = hit {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
            [digest],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(boundary);
        }
    }
    let raw = store::bytes_arc(db, digest)?;
    let boundary: InputBoundary = serde_json::from_slice(&raw)?;
    let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    if !guard.entries.contains_key(digest) {
        while guard.order.len() >= BOUNDARY_CACHE_CAPACITY {
            if let Some(evicted) = guard.order.pop_front() {
                guard.entries.remove(&evicted);
            }
        }
        guard.order.push_back(digest.to_owned());
        guard.entries.insert(digest.to_owned(), boundary.clone());
    }
    Ok(boundary)
}

/// Enrich this inbox projection, not the published message or its digest.
/// No timing is inferred from wall-clock seconds, nearby turns or a reply link.
pub(super) fn annotate_incoming(
    db: &Connection,
    work: &str,
    reader: &str,
    event: &mut Value,
) -> Result<()> {
    let kind = event["kind"].as_str().unwrap_or("");
    let target = event["target"].as_str().unwrap_or("");
    let same_work_event = match kind {
        "message" => target == reader,
        "handoff_offered" => target == reader,
        "agreement_proposed"
        | "agreement_response"
        | "handoff_resolved"
        | "responsibility_accepted"
        | "commitment_changed"
        | "outcome_changed"
        | "participation_left"
        | "delivery"
        | "package_review" => target == "*",
        _ => false,
    };
    if !same_work_event || event["actor"] == reader {
        return Ok(());
    }
    let (Some(call), Some(sender), Some(sent)) = (
        event["invocation"].as_str(),
        event["actor"].as_str(),
        event["event"].as_i64(),
    ) else {
        return Ok(());
    };
    // Own the sender identity so `event` can be annotated below while it is still used.
    let (call, sender) = (call.to_owned(), sender.to_owned());
    let (call, sender) = (call.as_str(), sender.as_str());
    let Some((source, response, receipt)): Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT snapshot,response,receipt FROM invocations WHERE id=?1 AND actor=?2 AND work=?3 AND state='accepted'",
            params![call, sender, work],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    let boundary = cached_boundary(db, &source)?;
    if boundary.actor != sender || boundary.work != work || boundary.invocation != call {
        return Err(failure("Peer message does not identify its sender’s input"));
    }
    let (Some(response), Some(receipt)) = (response, receipt) else {
        return Ok(());
    };
    store::verify_completion(
        db,
        call,
        sender,
        work,
        &source,
        &response,
        &receipt,
        "responded",
    )?;
    if let Some(cue) = before_send(
        db,
        work,
        sender,
        reader,
        boundary.observation_through,
        boundary.cursor,
        sent,
    )?
    .and_then(|w| w.cue())
    {
        event["your_messages_after_sender_input"] = cue;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn before_send_detects_concurrent_operator_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let initial = store::event(
            db,
            "w1",
            "maya",
            "*",
            "user_message",
            &json!({"text": "kickoff"}),
            None,
        )
        .expect("initial");
        let op_ag = store::event(
            db,
            "w1",
            "operator:maya",
            "*",
            "agreement_proposed",
            &json!({"reference": "agreement:a1@1"}),
            None,
        )
        .expect("op agreement");
        let op_amend = store::event(
            db,
            "w1",
            "maya",
            "*",
            "requirements_amended",
            &json!({"brief": "work:w1@2"}),
            None,
        )
        .expect("op amend");
        let op_msg = store::event(
            db,
            "w1",
            "maya",
            "alice",
            "user_message",
            &json!({"text": "hold on"}),
            None,
        )
        .expect("op msg");
        let sent = store::event(
            db,
            "w1",
            "alice",
            "*",
            "agreement_response",
            &json!({"agreement": "agreement:a1@1"}),
            Some("inv-a1"),
        )
        .expect("alice send");

        let broadcast_window = before_send(db, "w1", "alice", "*", initial, 0, sent)
            .expect("before_send broadcast")
            .expect("window");
        assert_eq!(broadcast_window.arrivals, vec![op_ag, op_amend, op_msg]);
        let cue = broadcast_window.cue().expect("cue");
        assert_eq!(cue["crossed_in_flight"], json!(true));
        assert_eq!(cue["count"], json!(3));

        let direct_window = before_send(db, "w1", "alice", "bob", initial, 0, sent)
            .expect("before_send direct")
            .expect("window");
        assert_eq!(direct_window.arrivals, vec![op_ag, op_amend, op_msg]);
        assert_eq!(
            direct_window.cue().expect("direct cue")["crossed_in_flight"],
            json!(true)
        );
    }
}
