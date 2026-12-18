//! Voluntary waits for a peer's change of continuation or a peer's public
//! issue in this activity. Neither assigns work nor changes the peer's state.
use super::{
    context::Snapshot,
    failure, now,
    protocol::{Continuation, Operation, Participation, PeerPublication, PublicationKind},
    store, tray, Result,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// Minimum lead time in seconds above `now_unix` / decision creation required for
/// `Continuation::Wait.wake_at_unix` to be accepted or treated as a live future timer.
/// Rejecting `wake_at_unix <= now_unix + 5` (while directing personas to set `null`
/// or at least `now_unix + 10`) prevents 0 ms spin loops when a model copies `now_unix`.
pub(super) const MIN_FUTURE_WAKE_SECS: i64 = 5;

/// True iff `wake_at_unix` is strictly more than `MIN_FUTURE_WAKE_SECS` seconds
/// after `snapshot.data["now_unix"]` (falling back to `adopt_now` if absent).
/// Validating against the snapshot clock rather than post-inference wall clock
/// ensures slow 20-80s inference never falsely rejects valid short timers.
pub(super) fn is_future_wake(wake_at_unix: i64, snapshot: &Snapshot, adopt_now: i64) -> bool {
    let reference_unix = snapshot.data["now_unix"].as_i64().unwrap_or(adopt_now);
    wake_at_unix > reference_unix.saturating_add(MIN_FUTURE_WAKE_SECS)
}

/// Effective future wake deadline for a persisted `Continuation::Wait`.
///
/// Legacy workspaces may contain a persisted `Wait` whose `wake_at_unix` was copied
/// directly from `snapshot.now_unix` or set `<= decision_created_unix + 5`. Treat such
/// non-future deadlines as event-only waits (`Ok(None)`) so legacy workspaces never
/// spin at 0 ms in an infinite loop or mask peer-wait deadlocks. Valid short timers
/// whose inference elapsed past `wake_at_unix` remain due (`Ok(Some(*ts))`).
pub(super) fn effective_wake_at_unix(
    db: &Connection,
    part: &Participation,
) -> Result<Option<i64>> {
    let Continuation::Wait {
        wake_at_unix: Some(ts),
        ..
    } = &part.continuation
    else {
        return Ok(None);
    };
    let part_id = format!("{}/{}", part.work, part.persona);
    let decision_times: Option<(i64, i64)> = db
        .query_row(
            "SELECT v.created, i.created
             FROM versions v
             JOIN invocations i ON i.id = v.invocation
             WHERE v.kind = 'participation'
               AND v.id = ?1
               AND i.work = ?2
               AND i.actor = ?3
               AND i.state = 'accepted'
             ORDER BY v.revision DESC
             LIMIT 1",
            params![part_id, part.work, part.persona],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let created_at = match decision_times {
        Some((v_created, inv_created)) => v_created.min(inv_created),
        None => {
            let v_created: Option<i64> = db
                .query_row(
                    "SELECT created FROM versions
                     WHERE kind = 'participation' AND id = ?1
                     ORDER BY revision DESC
                     LIMIT 1",
                    [&part_id],
                    |r| r.get(0),
                )
                .optional()?;
            match v_created {
                Some(ts_created) => ts_created,
                None => return Ok(Some(*ts)),
            }
        }
    };
    if *ts <= created_at.saturating_add(MIN_FUTURE_WAKE_SECS) {
        return Ok(None);
    }
    Ok(Some(*ts))
}

/// Check whether an event `(kind, target)` emitted in this activity will actually
/// wake a waiting peer under `store::wait_signal` / `store::matching_event_inner`.
/// Only checks inbox wake conditions (`on_events` or completely unfiltered wait);
/// `on_peer_publication` and `on_peer_settled` are checked separately.
pub(super) fn wait_matches_inbox_event(
    continuation: &Value,
    peer: &str,
    kind: &str,
    target: &str,
    from_peer: bool,
) -> bool {
    wait_matches_inbox_event_for(continuation, peer, kind, target, from_peer, true)
}

fn wait_matches_inbox_event_for(
    continuation: &Value,
    peer: &str,
    kind: &str,
    target: &str,
    from_peer: bool,
    peer_accepted: bool,
) -> bool {
    if target != peer && target != "*" {
        return false;
    }
    if target == "*"
        && !peer_accepted
        && !matches!(
            kind,
            "requirements_amended"
                | "activity_dissolved"
                | "activity_reopened"
                | "invitation_response"
        )
    {
        return false;
    }
    if continuation["kind"].as_str().is_some_and(|k| k != "wait") {
        return false;
    }
    let on_events = continuation["on_events"].as_array();
    let on_peer_settled = continuation["on_peer_settled"].as_array();
    let on_peer_publication = continuation["on_peer_publication"].as_array();
    let has_events = on_events.is_some_and(|a| !a.is_empty());
    let has_settled = on_peer_settled.is_some_and(|a| !a.is_empty());
    let has_publication = on_peer_publication.is_some_and(|a| !a.is_empty());
    // Mirrors store::wait_signal: only a completely unfiltered wait defaults to any inbox arrival.
    let check_inbox = has_events || (!has_settled && !has_publication);
    if !check_inbox {
        return false;
    }
    let runtime_bookkeeping = matches!(
        kind,
        "appraisal_selected"
            | "decision_rejected"
            | "control_changed"
            | "inference_recovery_scheduled"
            | "provider_failure"
            | "context_recovery_scheduled"
            | "output_recovery_scheduled"
            | "character_input_unverified"
            | "runner_failure"
            | "activity_execution_ended"
            | "configuration_changed"
            | "persona_retired"
            | "operator_render"
    );
    if !has_events {
        return !runtime_bookkeeping;
    }
    // Restrict "peer_message" alias strictly to direct peer events addressed to `peer`.
    let incoming_peer_message = from_peer
        && target == peer
        && matches!(
            kind,
            "message"
                | "reply"
                | "handoff_offered"
                | "contribution_proposal"
                | "asset_feedback"
                | "request_reply"
                | "request_delivery"
                | "requester_message"
                | "requester_review"
                | "request_declined"
                | "request_left"
        );
    on_events
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|requested| store::wait_event_matches(requested, kind, incoming_peer_message))
}

fn wait_matches_publication(continuation: &Value, actor: &str, pub_kind: &str) -> bool {
    continuation["on_peer_publication"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|watch| watch["peer"] == actor && watch["kind"] == pub_kind)
}

fn peer_watches_actor_settlement(
    continuation: &Value,
    work: &str,
    actor: &str,
    actor_revision: i64,
) -> bool {
    let prefix = format!("participation:{work}/{actor}@");
    continuation["on_peer_settled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|basis| {
            basis
                .strip_prefix(&prefix)
                .and_then(|rev| rev.parse::<i64>().ok())
                .is_some_and(|rev| rev > 0 && rev <= actor_revision)
        })
}

fn has_active_inference_or_outbox(exec: &Value, work: &str) -> bool {
    exec["inference"].as_array().is_some_and(|a| {
        a.iter()
            .any(|item| item["work"].as_str().is_none_or(|w| w == work))
    }) || exec["unfinished_effects"].as_array().is_some_and(|a| {
        a.iter().any(|item| {
            item["work"].as_str().is_none_or(|w| w == work) && item["state"] != "uncertain"
        })
    })
}

fn has_active_execution(
    exec: &Value,
    work: &str,
    peer: &str,
    continuation: &Value,
    peer_accepted: bool,
) -> bool {
    exec["inference"].as_array().is_some_and(|a| {
        a.iter()
            .any(|item| item["work"].as_str().is_none_or(|w| w == work))
    }) || (wait_matches_inbox_event_for(continuation, peer, "tool_result", peer, false, peer_accepted)
        && exec["unfinished_effects"].as_array().is_some_and(|a| {
            a.iter().any(|item| {
                item["work"].as_str().is_none_or(|w| w == work) && item["state"] != "uncertain"
            })
        }))
        || exec["background_jobs"].as_array().is_some_and(|a| {
            a.iter().any(|item| {
                item["work"].as_str().is_none_or(|w| w == work) && item["state"] != "uncertain"
            })
        })
}

/// True when `op` mutates shared/workspace/persona state or emits a peer-visible
/// effect, rather than being a pure read-only query (`tools.search`, `asset.list`,
/// `work.outcomes`, `experience.search`, etc.).
pub(super) fn is_mutating_or_peer_visible_op(op: &Operation) -> bool {
    matches!(
        op.tool.as_str(),
        "asset.save"
            | "asset.register"
            | "asset.organize"
            | "asset.feedback"
            | "asset.import"
            | "workspace.write"
            | "workspace.edit"
            | "workspace.bundle"
            | "peer.message"
            | "peer.invite"
            | "peer.respond"
            | "work.commitment"
            | "work.propose_agreement"
            | "work.agreement_position"
            | "work.leave"
            | "work.assume"
            | "work.handoff"
            | "work.outcome"
            | "work.request"
            | "work.respond"
            | "result.review"
            | "result.deliver"
            | "human.request"
            | "human.issue_packet"
            | "human.withdraw"
            | "persona.create"
            | "persona.initialize"
            | "persona.patch"
            | "persona.assess"
            | "development.update"
            | "development.close"
            | "relationship.record"
            | "relationship.retire"
            | "command.local"
            | "command.run"
            | "command.install"
            | "geometry.install"
            | "geometry.render"
            | "document.print_html"
            | "compute.run"
    )
}

fn asset_feedback_recipient(db: &Connection, op: &Operation) -> Option<String> {
    if let Some(parent_ref) = op.input["reply_to"].as_str() {
        let report = store::exact(db, parent_ref).ok()?;
        if report.reference.kind == "asset_feedback"
            && report.body["author_kind"].as_str() != Some("operator")
        {
            return report.body["author"].as_str().map(str::to_owned);
        }
        return None;
    }
    let asset_ref = op.input["reference"].as_str()?;
    let asset = store::exact(db, asset_ref).ok()?;
    if asset.reference.kind != "asset" {
        return None;
    }
    asset.body["last_content_author"]
        .as_str()
        .or_else(|| asset.body["owner"].as_str())
        .map(str::to_owned)
}

pub(super) fn op_event_for_peer(
    db: &Connection,
    op: &Operation,
    peer: &str,
) -> Option<(&'static str, String, Option<&'static str>)> {
    match op.tool.as_str() {
        "peer.message" => match op.input["to"].as_str() {
            Some(to) if to == peer => Some(("message", to.to_owned(), None)),
            _ => None,
        },
        "work.handoff" => match op.input["kind"].as_str() {
            Some("offer") if op.input["to"].as_str() == Some(peer) => {
                Some(("handoff_offered", peer.to_owned(), None))
            }
            Some("answer" | "withdraw") => Some(("handoff_resolved", "*".to_owned(), None)),
            _ => None,
        },
        "work.propose_agreement" => Some(("agreement_proposed", "*".to_owned(), None)),
        "work.agreement_position" => Some(("agreement_response", "*".to_owned(), None)),
        "peer.invite" if op.input["persona"].as_str() == Some(peer) => {
            Some(("contribution_proposal", peer.to_owned(), None))
        }
        "result.deliver" => Some(("delivery", "*".to_owned(), Some("delivery"))),
        "result.review" => Some(("package_review", "*".to_owned(), Some("package_review"))),
        "work.outcome" => Some(("outcome_changed", "*".to_owned(), None)),
        "work.commitment" => Some(("commitment_changed", "*".to_owned(), None)),
        "work.assume" => Some(("responsibility_accepted", "*".to_owned(), None)),
        "asset.feedback"
            if asset_feedback_recipient(db, op).as_deref() == Some(peer) =>
        {
            Some(("asset_feedback", peer.to_owned(), None))
        }
        "peer.respond" => Some(("invitation_response", "*".to_owned(), None)),
        "work.leave" => Some(("participation_left", "*".to_owned(), None)),
        _ => None,
    }
}

fn wakes_peer(
    db: &Connection,
    ops: &[Operation],
    snapshot: &Snapshot,
    peer: &str,
    continuation: &Value,
    peer_accepted: bool,
) -> bool {
    if ops.is_empty() {
        return false;
    }
    // Adopting this Wait decision settles `actor` at a newer revision and wakes any peer
    // watching `actor` via `on_peer_settled`, provided this decision performs at least one
    // state-mutating or peer-visible operation (not pure read-only queries like tools.search,
    // asset.list, work.outcomes, or experience.search).
    if ops.iter().any(is_mutating_or_peer_visible_op)
        && peer_watches_actor_settlement(
            continuation,
            &snapshot.work,
            &snapshot.actor,
            snapshot.participation_revision,
        )
    {
        return true;
    }
    ops.iter().any(|op| {
        let Some((kind, target, pub_kind)) = op_event_for_peer(db, op, peer) else {
            return false;
        };
        wait_matches_inbox_event_for(continuation, peer, kind, &target, true, peer_accepted)
            || (peer_accepted
                && pub_kind.is_some_and(|pk| wait_matches_publication(continuation, &snapshot.actor, pk)))
    })
}

fn has_live_invocation_or_outbox(db: &Connection, work: &str, peer: &str) -> Result<bool> {
    let active_inv: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations
            WHERE work = ?1 AND actor = ?2 AND state IN ('prepared', 'dispatched', 'responded')
        )",
        params![work, peer],
        |r| r.get(0),
    )?;
    if active_inv {
        return Ok(true);
    }
    let active_outbox: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM outbox
            WHERE work = ?1 AND actor = ?2 AND state IN ('pending', 'dispatched')
        )",
        params![work, peer],
        |r| r.get(0),
    )?;
    Ok(active_outbox)
}

fn parse_settled_peer<'a>(work: &str, reference: &'a str) -> Option<&'a str> {
    let prefix = format!("participation:{work}/");
    let rest = reference.strip_prefix(&prefix)?;
    let (peer, _) = rest.rsplit_once('@')?;
    (!peer.is_empty()).then_some(peer)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CycleState {
    Alive,
    Blocked { reaches_actor: bool },
}

/// Explicit allowlist of non-peer external wait triggers (operator events,
/// human-request handles/aliases, outbox/recovery completions, and cross-activity
/// request returns). Unknown or misspelled event names never bypass deadlock detection.
fn is_external_wait_event(kind: &str) -> bool {
    if kind.starts_with("human_request:") || kind.starts_with('$') {
        return true;
    }
    matches!(
        kind,
        "user_message"
            | "user_acceptance"
            | "requirements_amended"
            | "explicit_resume"
            | "activity_reopened"
            | "human_request_progress"
            | "human_role_changed"
            | "tool_result"
            | "uncertain_effect"
            | "recovered_invocation"
            | "request_return"
            | "request_status"
            | "request_reply"
            | "request_delivery"
            | "request_joined"
            | "request_declined"
            | "request_left"
            | "requester_message"
            | "requester_review"
    )
}

fn is_inactive_participation(body: &Value) -> bool {
    body["declined"] == true
        || !body["departure"].is_null()
        || !body["closed_by_activity"].is_null()
}

fn is_stopped_participation(body: &Value) -> bool {
    (body["continuation"]["kind"] == "stop" && body["pending_resume"].is_null())
        || is_inactive_participation(body)
}

fn is_persona_retired_or_missing(db: &Connection, peer: &str) -> Result<bool> {
    let Some(rec) = store::head(db, "persona", peer)? else {
        return Ok(true);
    };
    Ok(rec.body["lifecycle"].as_str() == Some("retired"))
}

fn can_freshly_invite_peer(db: &Connection, work: &str, peer: &str) -> Result<bool> {
    if store::stopped(db, work, peer)?.is_some() || is_persona_retired_or_missing(db, peer)? {
        return Ok(false);
    }
    let key = format!("{work}/{peer}");
    let Some(head) = store::head(db, "participation", &key)? else {
        return Ok(true);
    };
    Ok(is_inactive_participation(&head.body))
}

fn peer_control_is_running(peer_entry: &Value) -> bool {
    peer_entry["execution"]["persona_control"]["state"]
        .as_str()
        .is_none_or(|state| state == "running")
}

fn peer_is_live_and_running(
    db: &Connection,
    work: &str,
    peer: &str,
    peer_entry: &Value,
) -> Result<bool> {
    if !peer_control_is_running(peer_entry) {
        return Ok(false);
    }
    if store::stopped(db, work, peer)?.is_some() {
        return Ok(false);
    }
    if is_persona_retired_or_missing(db, peer)? {
        return Ok(false);
    }
    Ok(true)
}

fn check_peer_cycle_state(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    peer: &str,
    visiting: &mut BTreeSet<String>,
) -> Result<CycleState> {
    if peer == snapshot.actor {
        return Ok(CycleState::Blocked {
            reaches_actor: true,
        });
    }
    if !visiting.insert(peer.to_owned()) {
        return Ok(CycleState::Blocked {
            reaches_actor: false,
        });
    }
    let result = (|| -> Result<CycleState> {
        if store::stopped(db, &snapshot.work, peer)?.is_some()
            || is_persona_retired_or_missing(db, peer)?
        {
            return Ok(CycleState::Blocked {
                reaches_actor: false,
            });
        }
        let key = format!("{}/{peer}", snapshot.work);
        let Some(head) = store::head(db, "participation", &key)? else {
            if ops
                .iter()
                .any(|op| op.tool == "peer.invite" && op.input["persona"] == peer)
            {
                return Ok(CycleState::Alive);
            }
            return Ok(CycleState::Blocked {
                reaches_actor: false,
            });
        };
        if is_inactive_participation(&head.body) {
            if ops
                .iter()
                .any(|op| op.tool == "peer.invite" && op.input["persona"] == peer)
            {
                return Ok(CycleState::Alive);
            }
            return Ok(CycleState::Blocked {
                reaches_actor: false,
            });
        }
        let part: Participation = serde_json::from_value(head.body.clone())?;
        if part.pending_resume.is_some() {
            return Ok(CycleState::Alive);
        }
        let Continuation::Wait {
            wake_at_unix,
            on_events,
            on_peer_settled,
            on_peer_publication,
            ..
        } = &part.continuation
        else {
            if matches!(part.continuation, Continuation::Stop { .. })
                && !has_live_invocation_or_outbox(db, &snapshot.work, peer)?
            {
                return Ok(CycleState::Blocked {
                    reaches_actor: false,
                });
            }
            return Ok(CycleState::Alive);
        };
        if wake_at_unix.is_some() && effective_wake_at_unix(db, &part)?.is_some() {
            return Ok(CycleState::Alive);
        }
        if has_live_invocation_or_outbox(db, &snapshot.work, peer)? {
            return Ok(CycleState::Alive);
        }
        if store::wait_signal(db, &part)?.is_some() {
            return Ok(CycleState::Alive);
        }
        if wakes_peer(
            db,
            ops,
            snapshot,
            peer,
            &head.body["continuation"],
            part.accepted,
        ) {
            return Ok(CycleState::Alive);
        }
        if on_events.iter().any(|ev| is_external_wait_event(ev)) {
            return Ok(CycleState::Alive);
        }
        let mut deps = BTreeSet::<String>::new();
        for watch in on_peer_publication {
            if !watch.peer.is_empty() && watch.peer != peer {
                deps.insert(watch.peer.clone());
            }
        }
        for basis in on_peer_settled {
            if let Some(target) = parse_settled_peer(&snapshot.work, basis) {
                if target != peer {
                    deps.insert(target.to_owned());
                }
            }
        }
        if !on_events.is_empty() {
            for record in store::in_work(db, "participation", &snapshot.work)? {
                if record.body["declined"] == true
                    || !record.body["departure"].is_null()
                    || !record.body["closed_by_activity"].is_null()
                {
                    continue;
                }
                if let Some(other) = record.body["persona"]
                    .as_str()
                    .filter(|who| !who.is_empty() && *who != peer)
                {
                    deps.insert(other.to_owned());
                }
            }
            for op in ops.iter().filter(|op| op.tool == "peer.invite") {
                if let Some(invited) = op.input["persona"]
                    .as_str()
                    .filter(|who| !who.is_empty() && *who != peer)
                {
                    deps.insert(invited.to_owned());
                }
            }
        }
        let genuinely_unfiltered =
            on_events.is_empty() && on_peer_settled.is_empty() && on_peer_publication.is_empty();
        if deps.is_empty() {
            return Ok(if genuinely_unfiltered {
                CycleState::Alive
            } else {
                CycleState::Blocked {
                    reaches_actor: false,
                }
            });
        }
        let mut reaches_actor = false;
        for dep in deps {
            match check_peer_cycle_state(db, snapshot, ops, &dep, visiting)? {
                CycleState::Alive => return Ok(CycleState::Alive),
                CycleState::Blocked {
                    reaches_actor: dep_reaches,
                } => {
                    reaches_actor |= dep_reaches;
                }
            }
        }
        Ok(CycleState::Blocked { reaches_actor })
    })();
    visiting.remove(peer);
    result
}

fn has_open_cross_activity_request(db: &Connection, work: &str, actor: &str) -> Result<bool> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM versions v
            JOIN invocations i ON i.id = v.invocation
            JOIN heads h ON h.kind = 'work' AND h.id = v.id
            JOIN objects o ON o.digest = h.digest
            WHERE v.kind = 'work' AND v.revision = 1 AND i.state = 'accepted'
              AND json_extract(CAST(o.bytes AS TEXT), '$.phase') = 'open'
              AND (v.id = ?1 OR (i.work = ?1 AND i.actor = ?2))
        )",
        params![work, actor],
        |r| r.get(0),
    )?;
    Ok(exists)
}

/// Bind choices to the roster in the input, not the roster at adoption.
/// A settlement follows a specific ready, explicitly resumed, or actively
/// executing / same-turn woken waiting edition. A publication follows an issuer
/// (accepted or already invited and running), whose next public notice need not
/// come from that edition, and rejects live circular or deadlocked peer-only
/// waits where watched/active peers are blocked with no active outbox/timer and
/// no operation in this turn waking them (unless this wait itself sets
/// `wake_at_unix` or a non-peer event wake in `on_events`).
#[allow(dead_code)]
pub(super) fn validate_with_ops(
    db: &Connection,
    snapshot: &Snapshot,
    on_peer_settled: &[String],
    on_peer_publication: &[PeerPublication],
    wake_at_unix: Option<i64>,
    on_events: &[String],
    operations: &[Operation],
) -> Result<()> {
    validate_with_ops_at(
        db,
        snapshot,
        on_peer_settled,
        on_peer_publication,
        wake_at_unix,
        on_events,
        operations,
        now(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_with_ops_at(
    db: &Connection,
    snapshot: &Snapshot,
    on_peer_settled: &[String],
    on_peer_publication: &[PeerPublication],
    wake_at_unix: Option<i64>,
    on_events: &[String],
    operations: &[Operation],
    adopt_now: i64,
) -> Result<()> {
    if !on_peer_publication.is_empty() {
        let actor_accepted = store::head(
            db,
            "participation",
            &format!("{}/{}", snapshot.work, snapshot.actor),
        )?
        .is_some_and(|r| r.body["accepted"] == true)
            || operations
                .iter()
                .any(|op| op.tool == "peer.respond" && op.input["accept"] == true);
        if !actor_accepted {
            return Err(failure(
                "Cannot wait on on_peer_publication before accepting your invitation (accepted: false). Call peer.respond({\"accept\": true, ...}) first, or wait on [\"user_message\", \"peer_message\"] if awaiting clarification.",
            ));
        }
    }
    let active_peers = || {
        tray::peers_or_participants(&snapshot.data)
            .iter()
            .filter(|p| {
                snapshot.model.is_some()
                    && p["persona"]
                        .as_str()
                        .is_some_and(|who| !who.is_empty() && who != snapshot.actor)
                    && p["participating"] != false
                    && p["declined"] == false
                    && p["departure"].is_null()
                    && p["closed_by_activity"].is_null()
            })
    };
    let accepted_peers = || active_peers().filter(|p| p["accepted"] == true);
    for basis in on_peer_settled {
        let mut matched = false;
        for p in accepted_peers() {
            let Some(peer) = p["persona"].as_str() else {
                continue;
            };
            if tray::peer_participation_ref(p) != Some(basis.as_str()) {
                continue;
            }
            if !peer_is_live_and_running(db, &snapshot.work, peer, p)? {
                continue;
            }
            let peer_accepted = p["accepted"] == true;
            if p["continuation"]["kind"] == "ready"
                || p["resume_requested"] == true
                || (p["continuation"]["kind"] == "wait"
                    && (has_active_execution(
                        &p["execution"],
                        &snapshot.work,
                        peer,
                        &p["continuation"],
                        peer_accepted,
                    ) || wakes_peer(
                        db,
                        operations,
                        snapshot,
                        peer,
                        &p["continuation"],
                        peer_accepted,
                    )))
            {
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(failure("Use the exact participation reference of a running (non-paused, non-canceled, non-retired) accepted peer who is ready, has resume_requested=true, or is waiting with active execution in this activity or a state-mutating/peer-visible operation in this decision that actually matches that peer's wait filters (on_events / on_peer_publication / on_peer_settled). An unresumed stopped, paused, canceled, or retired peer, or a waiting peer whose wait filter will not wake on your operations, has not undertaken another decision."));
        }
    }
    for publication in on_peer_publication {
        let invited_same_turn = !publication.peer.is_empty()
            && publication.peer != snapshot.actor
            && operations
                .iter()
                .any(|op| op.tool == "peer.invite" && op.input["persona"] == publication.peer)
            && can_freshly_invite_peer(db, &snapshot.work, &publication.peer)?;
        let mut viable = invited_same_turn;
        if !viable {
            for p in active_peers() {
                let Some(peer) = p["persona"].as_str() else {
                    continue;
                };
                if peer != publication.peer {
                    continue;
                }
                if !peer_is_live_and_running(db, &snapshot.work, peer, p)? {
                    continue;
                }
                if p["continuation"]["kind"] != "stop"
                    || p["resume_requested"] == true
                    || has_active_inference_or_outbox(&p["execution"], &snapshot.work)
                {
                    viable = true;
                    break;
                }
            }
        }
        if !viable {
            return Err(failure("For on_peer_publication, name a running (non-paused, non-canceled, non-retired) accepted or invited peer from this activity who is ready, waiting, has resume_requested=true, or has active execution (or invite them in this decision). A publication watch does not resume an unresumed stopped, paused, canceled, or retired peer."));
        }
    }
    let has_external_wake = wake_at_unix.is_some_and(|t| is_future_wake(t, snapshot, adopt_now))
        || on_events.iter().any(|ev| is_external_wait_event(ev));
    if !on_peer_publication.is_empty() && !has_external_wake {
        let watched: BTreeSet<&str> = on_peer_publication
            .iter()
            .map(|p| p.peer.as_str())
            .filter(|&peer| !peer.is_empty() && peer != snapshot.actor)
            .collect();
        if !watched.is_empty() {
            let mut all_blocked_in_cycle = true;
            let mut any_reaches_actor = false;
            for peer in &watched {
                let mut visiting = BTreeSet::new();
                match check_peer_cycle_state(db, snapshot, operations, peer, &mut visiting)? {
                    CycleState::Alive => {
                        all_blocked_in_cycle = false;
                        break;
                    }
                    CycleState::Blocked { reaches_actor } => {
                        any_reaches_actor |= reaches_actor;
                    }
                }
            }
            if all_blocked_in_cycle {
                let names: Vec<&str> = watched.into_iter().collect();
                let detail = if any_reaches_actor {
                    format!(
                        "watched peer(s) [{}] are already waiting in a live dependency cycle reaching {} with no active outbox/timer and no operation in this turn waking them",
                        names.join(", "),
                        snapshot.actor
                    )
                } else {
                    format!(
                        "watched peer(s) [{}] are all blocked, stopped, paused, or retired with no active outbox/timer and no operation in this turn waking them",
                        names.join(", ")
                    )
                };
                return Err(failure(format!(
                    "Peer publication wait rejected (deadlock): {detail}. Advance your own work, emit an operation that wakes a peer, add \"user_message\" to on_events, set wake_at_unix, or stop instead."
                )));
            }
        }
    }
    if !on_events.is_empty() && !has_external_wake {
        let cross_activity = operations
            .iter()
            .any(|op| matches!(op.tool.as_str(), "work.request" | "work.respond"))
            || has_open_cross_activity_request(db, &snapshot.work, &snapshot.actor)?;
        let already_has_arrival = store::has_arrival(
            db,
            &snapshot.work,
            &snapshot.actor,
            snapshot.cursor,
            on_events,
        )? || store::has_high_priority_arrival(
            db,
            &snapshot.work,
            &snapshot.actor,
            snapshot.cursor,
        )?;
        if !cross_activity && !already_has_arrival {
            let mut candidates = BTreeSet::<String>::new();
            for record in store::in_work(db, "participation", &snapshot.work)? {
                if is_inactive_participation(&record.body) {
                    continue;
                }
                if let Some(other) = record.body["persona"]
                    .as_str()
                    .filter(|who| !who.is_empty() && *who != snapshot.actor)
                {
                    candidates.insert(other.to_owned());
                }
            }
            for op in operations.iter().filter(|op| op.tool == "peer.invite") {
                if let Some(invited) = op.input["persona"]
                    .as_str()
                    .filter(|who| !who.is_empty() && *who != snapshot.actor)
                {
                    candidates.insert(invited.to_owned());
                }
            }
            let mut any_alive = false;
            let mut any_reaches_actor = false;
            for peer in &candidates {
                let mut visiting = BTreeSet::new();
                match check_peer_cycle_state(db, snapshot, operations, peer, &mut visiting)? {
                    CycleState::Alive => {
                        any_alive = true;
                        break;
                    }
                    CycleState::Blocked { reaches_actor } => {
                        any_reaches_actor |= reaches_actor;
                    }
                }
            }
            if !any_alive {
                let detail = if candidates.is_empty() {
                    "no other active or invited peer exists in this activity".to_owned()
                } else {
                    let names: Vec<&str> = candidates.iter().map(String::as_str).collect();
                    if any_reaches_actor {
                        format!(
                            "all other active peer(s) [{}] are already trapped in a mutual peer-only wait cycle reaching {} with no active outbox/timer and no operation in this turn waking them",
                            names.join(", "),
                            snapshot.actor
                        )
                    } else {
                        format!(
                            "no other active peer in [{}] is ready, executing, or woken by this turn's operations (all are stopped, paused, or blocked)",
                            names.join(", ")
                        )
                    }
                };
                return Err(failure(format!(
                    "Peer-only wait rejected (deadlock): waiting on {:?} with no wake_at_unix or external event, but {detail}. Add \"user_message\" to on_events, emit a peer.message / peer.invite that wakes a peer, set wake_at_unix, or choose continuation: stop instead.",
                    on_events
                )));
            }
        }
    }
    Ok(())
}

// A public notice names an exact edition written by the same decision. Check
// that binding without requiring an addressed copy, a current head, or files.
fn matches_issue(
    db: &Connection,
    watch: &PeerPublication,
    work: &str,
    call: &str,
    digest: &str,
) -> Result<bool> {
    let notice: Value = store::object(db, digest)?;
    let Some(reference) = notice["reference"].as_str() else {
        return Ok(false);
    };
    if !reference
        .split_once(':')
        .is_some_and(|(kind, _)| kind == watch.kind.event())
    {
        return Ok(false);
    }
    let issue = store::exact(db, reference)?;
    if issue.reference.handle() != reference
        || issue.body["work"] != work
        || !store::written_by(db, &issue, call)?
    {
        return Ok(false);
    }
    let b = &issue.body;
    let own = match watch.kind {
        PublicationKind::Delivery => b["owner"] == watch.peer,
        PublicationKind::PackageReview => {
            b["author"] == watch.peer
                && b["author_kind"] == "persona"
                && b["decision"] == call
                && b["reference"] == reference
        }
    };
    Ok(own && notice == watch.kind.notice(reference, b))
}

/// Match the unread public notice, not the current delivery library, a private
/// copy, or a promise in a message. Use the chooser's inbox cursor, so issues
/// committed while it was thinking are neither missed nor consumed here.
pub(super) fn publication_event(
    db: &Connection,
    part: &Participation,
    publications: &[PeerPublication],
) -> Result<Option<i64>> {
    if !part.accepted || publications.is_empty() {
        return Ok(None);
    }
    let Some(acceptance_seq) = store::latest_acceptance_seq(db, &part.work, &part.persona)? else {
        return Ok(None);
    };
    let mut query = db.prepare_cached(
        "SELECT e.digest,i.id,e.seq FROM events e JOIN invocations i ON i.id=e.invocation
        WHERE e.work=?1 AND e.seq>?2 AND e.seq>=?6 AND e.actor=?3 AND e.kind=?4 AND e.target='*'
          AND i.work=e.work AND i.actor=e.actor AND i.state='accepted'
          AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?5
                     AND j.kind='invitation' AND j.seq<=e.seq)
          AND NOT EXISTS(SELECT 1 FROM events old WHERE old.work=e.work AND old.target='*'
                     AND old.seq<e.seq AND old.kind=e.kind AND old.digest=e.digest
                     AND old.actor=e.actor AND old.invocation=e.invocation)",
    )?;
    for trigger in publications {
        if trigger.peer == part.persona {
            continue;
        }
        let mut rows = query.query(params![
            part.work,
            part.cursor,
            trigger.peer,
            trigger.kind.event(),
            part.persona,
            acceptance_seq
        ])?;
        while let Some(row) = rows.next()? {
            // A broken pointer is not evidence of a peer issue. Keep looking:
            // it needn't mask an intact notice or a different chosen condition.
            if matches_issue(
                db,
                trigger,
                &part.work,
                row.get_ref(1)?.as_str()?,
                row.get_ref(0)?.as_str()?,
            )
            .unwrap_or(false)
            {
                return Ok(Some(row.get(2)?));
            }
        }
    }
    Ok(None)
}

/// Wake a peer-publication wait cleanly if any watched peer has moved to stop,
/// departed, declined, or been closed at a participation revision strictly newer
/// than this wait's basis.
pub(super) fn publication_peer_stopped_ref(
    db: &Connection,
    part: &Participation,
) -> Result<Option<String>> {
    let Continuation::Wait {
        on_peer_publication, ..
    } = &part.continuation
    else {
        return Ok(None);
    };
    if on_peer_publication.is_empty() {
        return Ok(None);
    }
    let self_id = format!("{}/{}", part.work, part.persona);
    let wait_origin: Option<(i64, String)> = db
        .query_row(
            "SELECT v.rowid, i.snapshot FROM versions v JOIN invocations i ON i.id = v.invocation
             WHERE v.kind = 'participation' AND v.id = ?1 AND i.work = ?2 AND i.actor = ?3 AND i.state = 'accepted'
             ORDER BY v.revision DESC LIMIT 1",
            params![self_id, part.work, part.persona],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (wait_rowid, snapshot_peers) = match wait_origin {
        Some((rowid, digest)) => {
            let peers = store::object::<Value>(db, &digest)
                .ok()
                .map(|snap| tray::peers_or_participants(&snap["data"]).to_vec());
            (Some(rowid), peers)
        }
        None => {
            let rowid: Option<i64> = db
                .query_row(
                    "SELECT rowid FROM versions WHERE kind = 'participation' AND id = ?1 ORDER BY revision DESC LIMIT 1",
                    [&self_id],
                    |r| r.get(0),
                )
                .optional()?;
            (rowid, None)
        }
    };
    let mut watched_peers = BTreeSet::new();
    for watch in on_peer_publication {
        if watch.peer != part.persona {
            watched_peers.insert(watch.peer.as_str());
        }
    }
    for peer in watched_peers {
        let peer_id = format!("{}/{peer}", part.work);
        let Some(head) = store::head(db, "participation", &peer_id)? else {
            continue;
        };
        let peer_paused = store::stopped(db, &part.work, peer)?.is_some();
        let stopped = peer_paused || is_stopped_participation(&head.body);
        if !stopped {
            continue;
        }
        let basis_rev: Option<i64> = snapshot_peers
            .as_deref()
            .and_then(|arr| arr.iter().find(|p| p["persona"] == peer))
            .and_then(tray::peer_participation_ref)
            .and_then(|r| r.rsplit_once('@'))
            .and_then(|(_, rev)| rev.parse::<i64>().ok());
        let newer = if peer_paused {
            true
        } else {
            let candidates: Vec<(i64, String)> = {
                let mut stmt = db.prepare_cached(
                    "SELECT v.revision, v.digest
                     FROM versions v
                     LEFT JOIN invocations i ON i.id = v.invocation
                     WHERE v.kind = 'participation' AND v.id = ?1
                       AND ((?2 IS NOT NULL AND v.revision > ?2)
                            OR (?2 IS NULL AND ?3 IS NOT NULL AND v.rowid > ?3))
                       AND (v.invocation IS NULL OR (i.work = ?4 AND i.state = 'accepted'))
                     ORDER BY v.revision ASC",
                )?;
                let collected = stmt
                    .query_map(params![peer_id, basis_rev, wait_rowid, part.work], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            };
            let mut transitioned = false;
            for (rev, digest) in candidates {
                let Ok(body) = store::object::<Value>(db, &digest) else {
                    continue;
                };
                if !is_stopped_participation(&body) {
                    continue;
                }
                let prev = if rev > 1 {
                    db.query_row(
                        "SELECT digest FROM versions WHERE kind = 'participation' AND id = ?1 AND revision = ?2",
                        params![peer_id, rev - 1],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|d| store::object::<Value>(db, &d).ok())
                } else {
                    None
                };
                let prev_stopped = prev.as_ref().is_some_and(is_stopped_participation);
                let newly_closed = !body["closed_by_activity"].is_null()
                    && prev
                        .as_ref()
                        .is_none_or(|p| p["closed_by_activity"].is_null());
                let newly_departed = !body["departure"].is_null()
                    && prev.as_ref().is_none_or(|p| p["departure"].is_null());
                if !prev_stopped || newly_closed || newly_departed {
                    transitioned = true;
                    break;
                }
            }
            transitioned
        };
        if newer {
            return Ok(Some(head.reference.handle()));
        }
    }
    Ok(None)
}

/// Read the first subsequent wait/stop that this peer actually chose. The
/// history matters: it may have woken again before the follower's next call.
/// Expose no private inbox, working note, tool result or pending resume reason.
pub(super) fn changes(db: &Connection, part: &Participation) -> Result<Vec<Value>> {
    let Continuation::Wait {
        on_peer_settled, ..
    } = &part.continuation
    else {
        return Ok(vec![]);
    };
    let mut rows = Vec::new();
    for trigger in on_peer_settled.iter().collect::<BTreeSet<_>>() {
        let basis = store::exact(db, trigger)?;
        let peer = basis.body["persona"]
            .as_str()
            .ok_or_else(|| failure("Missing followed peer"))?;
        if basis.reference.kind != "participation"
            || basis.reference.handle() != *trigger
            || basis.reference.id != format!("{}/{peer}", part.work)
            || basis.body["work"] != part.work
            || peer == part.persona
            || basis.body["accepted"] != true
            || basis.body["declined"] != false
            || !basis.body["departure"].is_null()
            || !basis.body["closed_by_activity"].is_null()
            || (!matches!(
                basis.body["continuation"]["kind"].as_str(),
                Some("ready" | "wait")
            ) && !basis.body["pending_resume"].is_object())
        {
            return Err(failure(
                "Invalid ready, waiting, or explicitly resumed participation for the selected peer wake",
            ));
        }
        let next: Option<(i64, String)> = db.query_row(
            "SELECT v.revision,v.digest FROM versions v JOIN invocations i ON i.id=v.invocation
             JOIN objects o ON o.digest=v.digest WHERE v.kind='participation' AND v.id=?1 AND v.revision>?2
             AND i.work=?3 AND i.actor=?4 AND i.state='accepted'
             AND json_extract(CAST(o.bytes AS TEXT),'$.pending_resume') IS NULL
             AND json_extract(CAST(o.bytes AS TEXT),'$.continuation.kind') IN ('wait','stop')
             ORDER BY v.revision LIMIT 1", params![basis.reference.id, basis.reference.revision, part.work, peer],
             |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        if let Some((revision, digest)) = next {
            let b: Value = store::object(db, &digest)?;
            if b["work"] != part.work
                || b["persona"] != peer
                || !matches!(b["continuation"]["kind"].as_str(), Some("wait" | "stop"))
            {
                return Err(failure(
                    "The followed choice does not match its participation",
                ));
            }
            rows.push(json!({"peer":peer,"after":trigger,"choice_edition":format!("participation:{}@{revision}",basis.reference.id),"choice":b["continuation"]["kind"]}));
        } else if let Some(stopped) = store::stopped(db, &part.work, peer)? {
            let head_ref = store::head(db, "participation", &basis.reference.id)?
                .map(|r| r.reference.handle())
                .unwrap_or_else(|| trigger.clone());
            let choice = stopped["state"].as_str().unwrap_or("paused");
            rows.push(json!({"peer":peer,"after":trigger,"choice_edition":head_ref,"choice":choice}));
        }
    }
    Ok(rows)
}
