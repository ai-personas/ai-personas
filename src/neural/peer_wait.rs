//! Voluntary waits for a peer's change of continuation or a peer's public
//! issue in this activity. Neither assigns work nor changes the peer's state.
use super::{
    context::Snapshot,
    controls, failure,
    protocol::{Continuation, Operation, Participation, PeerPublication, PublicationKind},
    store, tray, Result,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Minimum lead time in seconds above `now_unix` required for
/// `Continuation::Wait.wake_at_unix` to be accepted or treated as a live future timer.
/// Rejecting `wake_at_unix <= now_unix + 10` (or `wake_at_unix <= adopt_now`)
/// prevents 0 ms spin loops when a model copies `now_unix` or when inference exceeds
/// a short requested timer.
pub(super) const MIN_FUTURE_WAKE_SECS: i64 = 10;

/// True iff `wake_at_unix` is strictly after `adopt_now` and strictly more than
/// `MIN_FUTURE_WAKE_SECS` seconds after `snapshot.data["now_unix"]` (falling back
/// to `adopt_now` if absent).
fn is_future_wake(wake_at_unix: i64, snapshot: &Snapshot, adopt_now: i64) -> bool {
    let snapshot_now = snapshot.data["now_unix"].as_i64().unwrap_or(adopt_now);
    wake_at_unix > adopt_now
        && wake_at_unix > snapshot_now.saturating_add(MIN_FUTURE_WAKE_SECS)
}

/// Check whether an event `(kind, target)` emitted in this activity will actually
/// wake a waiting peer under `store::wait_signal` / `store::matching_event_inner`.
/// Only checks inbox wake conditions (`on_events`, high-priority overrides, async
/// outbox `tool_result`, or completely unfiltered wait); `on_peer_publication` and
/// `on_peer_settled` are checked separately.
pub(super) fn wait_matches_inbox_event(
    continuation: &Value,
    peer: &str,
    kind: &str,
    target: &str,
    from_peer: bool,
) -> bool {
    wait_matches_inbox_event_for(continuation, peer, kind, target, from_peer, true, from_peer)
}

fn wait_matches_inbox_event_for(
    continuation: &Value,
    peer: &str,
    kind: &str,
    target: &str,
    from_peer: bool,
    peer_accepted: bool,
    has_invocation: bool,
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
    if continuation["kind"].as_str() != Some("wait") {
        return false;
    }
    let direct_to_actor = target == peer;
    let is_cross_work_return = matches!(
        kind,
        "request_reply"
            | "request_delivery"
            | "request_joined"
            | "request_declined"
            | "request_left"
            | "requester_message"
            | "requester_review"
    );
    let async_outbox_tool_result = kind == "tool_result" && direct_to_actor && !from_peer;
    if !from_peer && has_invocation && !is_cross_work_return && !async_outbox_tool_result {
        return false;
    }
    if store::is_high_priority_wait_event(kind, direct_to_actor, has_invocation)
        || async_outbox_tool_result
    {
        return true;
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
    if !has_events {
        return !store::is_runtime_bookkeeping_kind(kind);
    }
    // Restrict "peer_message" and "result_review" aliases strictly to direct peer
    // events addressed to `peer`.
    let incoming_peer_message =
        from_peer && direct_to_actor && store::is_direct_peer_message_kind(kind);
    let incoming_room_update = from_peer
        && (direct_to_actor || target == "*")
        && store::is_room_coordination_kind(kind);
    let targeted_package_review = from_peer && direct_to_actor && kind == "package_review";
    on_events
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|requested| {
            store::wait_event_matches(
                requested,
                kind,
                incoming_peer_message,
                incoming_room_update,
                targeted_package_review,
            )
        })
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

/// True when a peer's execution state (`has_inference`, `has_outbox`) can still
/// cause the peer to take another turn under `continuation_kind`:
/// - Live inference can always produce a new decision regardless of continuation.
/// - Pending/dispatched outbox effects wake `Wait` (via async outbox `tool_result`)
///   or accompany `Ready`, but NEVER wake `Stop` (stopped peers stay asleep after
///   outbox completion).
fn execution_keeps_peer_alive(
    has_inference: bool,
    has_outbox: bool,
    continuation_kind: Option<&str>,
) -> bool {
    has_inference || (has_outbox && matches!(continuation_kind, Some("wait" | "ready")))
}

fn snapshot_execution_keeps_peer_alive(
    exec: &Value,
    work: &str,
    continuation: &Value,
) -> bool {
    let has_inference = exec["inference"].as_array().is_some_and(|a| {
        a.iter()
            .any(|item| item["work"].as_str().is_none_or(|w| w == work))
    });
    let has_outbox = exec["unfinished_effects"].as_array().is_some_and(|a| {
        a.iter().any(|item| {
            item["work"].as_str().is_none_or(|w| w == work) && item["state"] != "uncertain"
        })
    });
    execution_keeps_peer_alive(has_inference, has_outbox, continuation["kind"].as_str())
}

/// True when `op` mutates shared/workspace/persona state or emits a peer-visible
/// effect, rather than being a pure read-only query (`tools.search`, `asset.list`,
/// `work.outcomes`, `experience.search`, etc.).
fn is_mutating_or_peer_visible_op(op: &Operation) -> bool {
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
            | "document.render_pdf"
            | "image.read"
            | "image.render_svg"
            | "workcell.dispatch"
            | "workcell.answer_consultation"
            | "workcell.cancel"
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
        .map(str::to_owned)
}

fn asset_ref_authored_by_peer(
    db: &Connection,
    actor: &str,
    preceding_ops: &[Operation],
    reference: &str,
    peer: &str,
) -> bool {
    if let Some(alias) = reference.strip_prefix('$') {
        let Some(pos) = preceding_ops.iter().rposition(|o| o.id == alias) else {
            return false;
        };
        let producer = &preceding_ops[pos];
        return match producer.tool.as_str() {
            "asset.save" | "asset.register" | "asset.import" => actor == peer,
            "asset.organize" => producer.input["reference"]
                .as_str()
                .is_some_and(|inner| {
                    asset_ref_authored_by_peer(db, actor, &preceding_ops[..pos], inner, peer)
                }),
            _ => false,
        };
    }
    store::exact(db, reference).ok().is_some_and(|asset| {
        asset.reference.kind == "asset"
            && asset.body["last_content_author"].as_str() == Some(peer)
    })
}

fn package_review_targets_peer(
    db: &Connection,
    actor: &str,
    preceding_ops: &[Operation],
    op: &Operation,
    peer: &str,
) -> bool {
    let Some(subject_val) = op.input.get("subject") else {
        return false;
    };
    let Ok(subject) = serde_json::from_value::<super::package_review::Subject>(subject_val.clone())
    else {
        return false;
    };
    if let Some(delivery_ref) = subject.delivery.as_deref() {
        if !subject.artifacts.is_empty() || !subject.inputs.is_empty() {
            return false;
        }
        if let Some(alias) = delivery_ref.strip_prefix('$') {
            let Some(pos) = preceding_ops
                .iter()
                .rposition(|o| o.id == alias && o.tool == "result.deliver")
            else {
                return false;
            };
            if actor == peer {
                return true;
            }
            let deliver_op = &preceding_ops[pos];
            return deliver_op.input["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|artifact_ref| {
                    asset_ref_authored_by_peer(
                        db,
                        actor,
                        &preceding_ops[..pos],
                        artifact_ref,
                        peer,
                    )
                });
        }
        let Ok(delivery) = store::exact(db, delivery_ref) else {
            return false;
        };
        if delivery.reference.kind != "delivery" {
            return false;
        }
        if delivery.body["owner"].as_str() == Some(peer) {
            return true;
        }
        return delivery.body["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|artifact_ref| {
                asset_ref_authored_by_peer(db, actor, preceding_ops, artifact_ref, peer)
            });
    }
    subject
        .artifacts
        .iter()
        .any(|reference| asset_ref_authored_by_peer(db, actor, preceding_ops, reference, peer))
}

#[cfg(test)]
fn op_event_for_peer(
    db: &Connection,
    op: &Operation,
    peer: &str,
) -> Option<(&'static str, String, Option<&'static str>)> {
    op_event_for_peer_with_ops(db, "", &[], op, peer)
}

fn op_event_for_peer_with_ops(
    db: &Connection,
    actor: &str,
    preceding_ops: &[Operation],
    op: &Operation,
    peer: &str,
) -> Option<(&'static str, String, Option<&'static str>)> {
    match op.tool.as_str() {
        "peer.message" => {
            let targets_peer = op.input["to"].as_str() == Some(peer)
                || op.input["cc"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(peer)));
            targets_peer.then(|| ("message", peer.to_owned(), None))
        }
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
        "result.review" => {
            let target = if package_review_targets_peer(db, actor, preceding_ops, op, peer) {
                peer.to_owned()
            } else {
                "*".to_owned()
            };
            Some(("package_review", target, Some("package_review")))
        }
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
    ops.iter().enumerate().any(|(idx, op)| {
        let Some((kind, target, pub_kind)) =
            op_event_for_peer_with_ops(db, &snapshot.actor, &ops[..idx], op, peer)
        else {
            return false;
        };
        let target = if kind == "package_review" && !peer_accepted {
            "*".to_owned()
        } else {
            target
        };
        wait_matches_inbox_event_for(continuation, peer, kind, &target, true, peer_accepted, true)
            || (peer_accepted
                && pub_kind
                    .is_some_and(|pk| wait_matches_publication(continuation, &snapshot.actor, pk)))
    })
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

/// Unconditional non-peer external wait triggers (operator amendments/resumes and
/// outbox/recovery completions). `"user_message"` and `"user_acceptance"` are gated
/// on actual human-facing signals or deliveries, while cross-activity
/// `request_*`/`requester_*` events and `human_request:` handles are gated on
/// actual open request state.
fn is_unconditional_external_wait_event(kind: &str) -> bool {
    matches!(
        kind,
        "requirements_amended"
            | "explicit_resume"
            | "activity_reopened"
            | "human_request_progress"
            | "human_role_changed"
            | "uncertain_effect"
            | "recovered_invocation"
    )
}

fn ops_include_deliver(ops: &[Operation]) -> bool {
    ops.iter().any(|op| op.tool == "result.deliver")
}

fn ops_signal_user(ops: &[Operation]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op.tool.as_str(),
            "result.deliver" | "human.request" | "human.issue_packet"
        ) || (op.tool == "peer.message"
            && op.input["to"].as_str().map(str::trim) == Some("user"))
    })
}

fn is_cross_activity_request_event(kind: &str) -> bool {
    matches!(
        kind,
        "request_return"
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

fn peer_control_is_running(peer_entry: &Value) -> bool {
    peer_entry["execution"]["persona_control"]["state"]
        .as_str()
        .is_none_or(|state| state == "running")
}

fn persona_control_stopped(db: &Connection, peer: &str) -> Result<Option<Value>> {
    let scope = format!("persona:{peer}");
    let Some(control) = controls::current(db, &scope)? else {
        return Ok(None);
    };
    if control["state"].as_str().is_some_and(|s| s != "running") {
        Ok(Some(control))
    } else {
        Ok(None)
    }
}

enum PeerCycleNode {
    Alive,
    BlockedDeadEnd,
    Waiting { deps: Vec<String> },
}

struct OpenCrossActivity {
    work_is_open_child: bool,
    requesters_with_open_child: HashSet<String>,
}

#[derive(Default)]
struct PeerCycleCache {
    work_loaded: bool,
    is_social: bool,
    actor_signals_user_this_turn: bool,
    human_liveness_loaded: bool,
    work_awaiting_human_response: bool,
    work_has_delivery: bool,
    participations: HashMap<String, store::Record>,
    active_inference_actors: HashSet<String>,
    active_outbox_actors: HashSet<String>,
    work_or_global_stopped: bool,
    stopped_personas: HashSet<String>,
    active_personas: HashSet<String>,
    open_cross_activity: Option<OpenCrossActivity>,
    human_request_open: HashMap<String, bool>,
    nodes: HashMap<String, PeerCycleNode>,
    /// Lazily built union of active participants in `snapshot.work` and `peer.invite` targets.
    active_event_peers: Option<Vec<String>>,
}

impl PeerCycleCache {
    fn new(is_social: bool, actor_signals_user_this_turn: bool) -> Self {
        Self {
            is_social,
            actor_signals_user_this_turn,
            ..Self::default()
        }
    }

    fn ensure_human_liveness_loaded(&mut self, db: &Connection, work: &str) -> Result<()> {
        if self.human_liveness_loaded {
            return Ok(());
        }
        let has_delivery: i64 = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
                    WHERE h.kind = 'delivery'
                      AND json_valid(CAST(o.bytes AS TEXT))
                      AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.work') END = ?1
                )",
            )?;
            stmt.query_row([work], |r| r.get(0))?
        };
        self.work_has_delivery = has_delivery != 0;
        self.work_awaiting_human_response = if self.is_social {
            true
        } else {
            let awaiting: i64 = {
                let mut stmt = db.prepare_cached(
                    "SELECT EXISTS(
                        SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
                        WHERE h.kind = 'human_request'
                          AND json_valid(CAST(o.bytes AS TEXT))
                          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.work') END = ?1
                          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.state') END IN ('open', 'in_progress')
                    ) OR EXISTS(
                        SELECT 1 FROM events e
                        WHERE e.work = ?1
                          AND (e.kind IN ('reply', 'delivery') OR (e.kind = 'message' AND e.target = 'user'))
                          AND e.seq > COALESCE((
                              SELECT MAX(op.seq) FROM events op
                              WHERE op.work = ?1
                                AND op.invocation IS NULL
                                AND op.kind IN ('user_message', 'requirements_amended', 'user_acceptance')
                          ), 0)
                    )",
                )?;
                stmt.query_row([work], |r| r.get(0))?
            };
            awaiting != 0
        };
        self.human_liveness_loaded = true;
        Ok(())
    }

    fn ensure_work_loaded(&mut self, db: &Connection, work: &str) -> Result<()> {
        if self.work_loaded {
            return Ok(());
        }
        let prefix = format!("{work}/");
        for record in store::in_work(db, "participation", work)? {
            let persona = record.body["persona"]
                .as_str()
                .filter(|who| !who.is_empty())
                .map(str::to_owned)
                .or_else(|| record.reference.id.strip_prefix(&prefix).map(str::to_owned));
            if let Some(persona) = persona {
                self.participations.insert(persona, record);
            }
        }
        {
            let mut stmt = db.prepare_cached(
                "SELECT 0, actor FROM invocations
                  WHERE work = ?1 AND state IN ('prepared', 'dispatched', 'responded')
                 UNION ALL
                 SELECT 1, actor FROM outbox
                  WHERE work = ?1 AND state IN ('pending', 'dispatched')",
            )?;
            let mut rows = stmt.query([work])?;
            while let Some(row) = rows.next()? {
                let kind: i64 = row.get(0)?;
                let actor: String = row.get(1)?;
                if kind == 0 {
                    self.active_inference_actors.insert(actor);
                } else {
                    self.active_outbox_actors.insert(actor);
                }
            }
        }
        {
            let work_scope = format!("work:{work}");
            let mut stmt = db.prepare_cached(
                "SELECT 'work_dissolved' FROM heads h JOIN objects o ON o.digest = h.digest
                  WHERE h.kind = 'work' AND h.id = ?1
                    AND json_valid(CAST(o.bytes AS TEXT))
                    AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.phase') END = 'dissolved'
                 UNION ALL
                 SELECT scope FROM controls
                  WHERE scope IN ('global', ?2) AND state != 'running'
                 UNION ALL
                 SELECT scope FROM controls
                  WHERE scope >= 'persona:' AND scope < 'persona;' AND state != 'running'",
            )?;
            let mut rows = stmt.query(params![work, work_scope])?;
            while let Some(row) = rows.next()? {
                let scope: String = row.get(0)?;
                if let Some(persona) = scope.strip_prefix("persona:") {
                    self.stopped_personas.insert(persona.to_owned());
                } else {
                    self.work_or_global_stopped = true;
                }
            }
        }
        {
            let mut stmt = db.prepare_cached(
                "SELECT h.id FROM heads h JOIN objects o ON o.digest = h.digest
                  WHERE h.kind = 'persona'
                    AND (NOT json_valid(CAST(o.bytes AS TEXT))
                         OR COALESCE(CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.lifecycle') END, '') != 'retired')",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                self.active_personas.insert(row.get(0)?);
            }
        }
        self.work_loaded = true;
        Ok(())
    }

    fn is_stopped(&self, peer: &str) -> bool {
        self.work_or_global_stopped || self.stopped_personas.contains(peer)
    }

    fn is_persona_retired_or_missing(&self, peer: &str) -> bool {
        !self.active_personas.contains(peer)
    }

    fn can_freshly_invite_peer(&self, peer: &str) -> bool {
        if self.is_stopped(peer) || self.is_persona_retired_or_missing(peer) {
            return false;
        }
        self.participations
            .get(peer)
            .is_none_or(|head| is_inactive_participation(&head.body))
    }

    fn peer_is_live_and_running(&self, peer: &str, peer_entry: &Value) -> bool {
        peer_control_is_running(peer_entry)
            && !self.is_stopped(peer)
            && !self.is_persona_retired_or_missing(peer)
    }

    fn db_execution_keeps_peer_alive(&self, peer: &str, continuation_kind: &str) -> bool {
        execution_keeps_peer_alive(
            self.active_inference_actors.contains(peer),
            self.active_outbox_actors.contains(peer),
            Some(continuation_kind),
        )
    }

    fn has_open_cross_activity_request(
        &mut self,
        db: &Connection,
        work: &str,
        actor: &str,
    ) -> Result<bool> {
        if let Some(state) = self.open_cross_activity.as_ref() {
            return Ok(state.work_is_open_child || state.requesters_with_open_child.contains(actor));
        }
        let mut stmt = db.prepare_cached(
            "SELECT ''
             FROM versions v
             JOIN invocations i ON i.id = v.invocation
             JOIN heads h ON h.kind = 'work' AND h.id = v.id
             JOIN objects o ON o.digest = h.digest
             WHERE v.kind = 'work' AND v.id = ?1 AND v.revision = 1
               AND i.state = 'accepted'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.phase') END = 'open'
             UNION ALL
             SELECT i.actor
             FROM invocations i
             JOIN versions v ON v.invocation = i.id AND v.kind = 'work' AND v.revision = 1
             JOIN heads h ON h.kind = 'work' AND h.id = v.id
             JOIN objects o ON o.digest = h.digest
             WHERE i.work = ?1 AND i.state = 'accepted' AND v.id != ?1
               AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.phase') END = 'open'",
        )?;
        let mut work_is_open_child = false;
        let mut requesters_with_open_child = HashSet::new();
        let mut rows = stmt.query([work])?;
        while let Some(row) = rows.next()? {
            let who: String = row.get(0)?;
            if who.is_empty() {
                work_is_open_child = true;
            } else {
                requesters_with_open_child.insert(who);
            }
        }
        let state = self.open_cross_activity.insert(OpenCrossActivity {
            work_is_open_child,
            requesters_with_open_child,
        });
        Ok(state.work_is_open_child || state.requesters_with_open_child.contains(actor))
    }

    fn is_open_human_request_handle(
        &mut self,
        db: &Connection,
        work: &str,
        trigger: &str,
    ) -> Result<bool> {
        let Some((id, _rev)) = trigger
            .strip_prefix("human_request:")
            .and_then(|rest| rest.rsplit_once('@'))
            .filter(|(id, rev)| !id.is_empty() && rev.parse::<i64>().is_ok_and(|r| r > 0))
        else {
            return Ok(false);
        };
        if let Some(&open) = self.human_request_open.get(id) {
            return Ok(open);
        }
        let open = store::head(db, "human_request", id)?.is_some_and(|head| {
            head.body["work"] == work
                && matches!(head.body["state"].as_str(), Some("open" | "in_progress"))
        });
        self.human_request_open.insert(id.to_owned(), open);
        Ok(open)
    }
}

fn has_live_workcell_for(db: &Connection, work: &str, who: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1 FROM delegated_tasks
            WHERE work=?1 AND actor=?2 AND status IN ('queued','running','waiting_consultation')
        ) OR EXISTS(
            SELECT 1 FROM delegated_consultations
            WHERE work=?1 AND target_actor=?2 AND status='pending'
        )",
    )?;
    let exists: i64 = stmt.query_row(params![work, who], |r| r.get(0))?;
    Ok(exists != 0)
}

fn has_active_delegated_task(db: &Connection, work: &str, who: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1 FROM delegated_tasks
            WHERE work=?1 AND actor=?2 AND status IN ('queued','running','waiting_consultation')
        )",
    )?;
    let exists: i64 = stmt.query_row(params![work, who], |r| r.get(0))?;
    Ok(exists != 0)
}

fn has_live_unfiltered_external_wake(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    who: &str,
    cache: &mut PeerCycleCache,
) -> Result<bool> {
    let is_actor = who == snapshot.actor;
    cache.ensure_work_loaded(db, &snapshot.work)?;
    cache.ensure_human_liveness_loaded(db, &snapshot.work)?;
    if cache.work_awaiting_human_response
        || cache.work_has_delivery
        || (is_actor
            && (cache.actor_signals_user_this_turn
                || ops_signal_user(ops)
                || ops_include_deliver(ops)))
    {
        return Ok(true);
    }
    let actor_queues_external =
        is_actor && ops.iter().any(|op| super::tools::is_external(&op.tool));
    if actor_queues_external || cache.active_outbox_actors.contains(who) {
        return Ok(true);
    }
    let actor_dispatches =
        is_actor && ops.iter().any(|op| op.tool == "workcell.dispatch");
    if actor_dispatches || has_live_workcell_for(db, &snapshot.work, who)? {
        return Ok(true);
    }
    let actor_opens = is_actor
        && ops
            .iter()
            .any(|op| matches!(op.tool.as_str(), "work.request" | "work.respond"));
    if actor_opens || cache.has_open_cross_activity_request(db, &snapshot.work, who)? {
        return Ok(true);
    }
    Ok(false)
}

fn has_live_external_wait_event(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    who: &str,
    on_events: &[String],
    cache: &mut PeerCycleCache,
) -> Result<bool> {
    let is_actor = who == snapshot.actor;
    for ev in on_events {
        if is_unconditional_external_wait_event(ev) {
            return Ok(true);
        }
        if ev == "user_message" {
            cache.ensure_human_liveness_loaded(db, &snapshot.work)?;
            if cache.work_awaiting_human_response
                || (is_actor && (cache.actor_signals_user_this_turn || ops_signal_user(ops)))
            {
                return Ok(true);
            }
            continue;
        }
        if ev == "user_acceptance" {
            cache.ensure_human_liveness_loaded(db, &snapshot.work)?;
            if cache.work_has_delivery || (is_actor && ops_include_deliver(ops)) {
                return Ok(true);
            }
            continue;
        }
        if ev == "tool_result" {
            let actor_queues_external =
                is_actor && ops.iter().any(|op| super::tools::is_external(&op.tool));
            if actor_queues_external || cache.active_outbox_actors.contains(who) {
                return Ok(true);
            }
            continue;
        }
        if matches!(ev.as_str(), "delegated_task_completed" | "delegated_consultation") {
            let actor_dispatches =
                is_actor && ops.iter().any(|op| op.tool == "workcell.dispatch");
            if actor_dispatches || has_live_workcell_for(db, &snapshot.work, who)? {
                return Ok(true);
            }
            continue;
        }
        if let Some(alias) = ev.strip_prefix('$') {
            if is_actor
                && ops.iter().any(|op| {
                    matches!(op.tool.as_str(), "human.request" | "human.issue_packet")
                        && op.id == alias
                })
            {
                return Ok(true);
            }
        } else if ev.starts_with("human_request:") {
            if cache.is_open_human_request_handle(db, &snapshot.work, ev)? {
                return Ok(true);
            }
        } else if is_cross_activity_request_event(ev) {
            let actor_opens = is_actor
                && ops
                    .iter()
                    .any(|op| matches!(op.tool.as_str(), "work.request" | "work.respond"));
            if actor_opens || cache.has_open_cross_activity_request(db, &snapshot.work, who)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn resolve_active_event_peers<'a>(
    ops: &[Operation],
    cache: &'a mut PeerCycleCache,
) -> &'a [String] {
    if cache.active_event_peers.is_none() {
        let mut peers = BTreeSet::<String>::new();
        for (persona, record) in &cache.participations {
            if !is_inactive_participation(&record.body) && !persona.is_empty() {
                peers.insert(persona.clone());
            }
        }
        for op in ops.iter().filter(|op| op.tool == "peer.invite") {
            if let Some(invited) = op.input["persona"].as_str().filter(|who| !who.is_empty()) {
                peers.insert(invited.to_owned());
            }
        }
        cache.active_event_peers = Some(peers.into_iter().collect());
    }
    cache.active_event_peers.as_deref().unwrap_or(&[])
}

fn ensure_peer_cycle_node<'a>(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    peer: &str,
    cache: &'a mut PeerCycleCache,
) -> Result<&'a PeerCycleNode> {
    if !cache.nodes.contains_key(peer) {
        let node = classify_peer_cycle_node(db, snapshot, ops, peer, cache)?;
        cache.nodes.insert(peer.to_owned(), node);
    }
    Ok(&cache.nodes[peer])
}

fn classify_peer_cycle_node(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    peer: &str,
    cache: &mut PeerCycleCache,
) -> Result<PeerCycleNode> {
    cache.ensure_work_loaded(db, &snapshot.work)?;
    if cache.is_stopped(peer) || cache.is_persona_retired_or_missing(peer) {
        return Ok(PeerCycleNode::BlockedDeadEnd);
    }
    let Some(head) = cache.participations.get(peer) else {
        return Ok(
            if ops
                .iter()
                .any(|op| op.tool == "peer.invite" && op.input["persona"] == peer)
            {
                PeerCycleNode::Alive
            } else {
                PeerCycleNode::BlockedDeadEnd
            },
        );
    };
    if is_inactive_participation(&head.body) {
        return Ok(
            if ops
                .iter()
                .any(|op| op.tool == "peer.invite" && op.input["persona"] == peer)
            {
                PeerCycleNode::Alive
            } else {
                PeerCycleNode::BlockedDeadEnd
            },
        );
    }
    let head_body = head.body.clone();
    let part: Participation = serde_json::from_value(head_body.clone())?;
    if part.pending_resume.is_some() {
        return Ok(PeerCycleNode::Alive);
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
            && !cache.db_execution_keeps_peer_alive(peer, "stop")
        {
            return Ok(PeerCycleNode::BlockedDeadEnd);
        }
        return Ok(PeerCycleNode::Alive);
    };
    let genuinely_unfiltered =
        on_events.is_empty() && on_peer_settled.is_empty() && on_peer_publication.is_empty();
    if wake_at_unix.is_some()
        || cache.db_execution_keeps_peer_alive(peer, "wait")
        || store::wait_signal(db, &part)?.is_some()
        || wakes_peer(
            db,
            ops,
            snapshot,
            peer,
            &head_body["continuation"],
            part.accepted,
        )
        || has_live_external_wait_event(db, snapshot, ops, peer, on_events, cache)?
        || (genuinely_unfiltered
            && has_live_unfiltered_external_wake(db, snapshot, ops, peer, cache)?)
    {
        return Ok(PeerCycleNode::Alive);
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
    if !on_events.is_empty() || genuinely_unfiltered {
        for other in resolve_active_event_peers(ops, cache) {
            if other != peer {
                deps.insert(other.clone());
            }
        }
    }
    if deps.is_empty() {
        return Ok(PeerCycleNode::BlockedDeadEnd);
    }
    Ok(PeerCycleNode::Waiting {
        deps: deps.into_iter().collect(),
    })
}

fn check_peers_cycle_state<'a>(
    db: &Connection,
    snapshot: &Snapshot,
    ops: &[Operation],
    roots: impl IntoIterator<Item = &'a str>,
    cache: &mut PeerCycleCache,
) -> Result<CycleState> {
    let mut visited = HashSet::<String>::new();
    let mut initial: Vec<String> = roots
        .into_iter()
        .filter(|p| visited.insert((*p).to_owned()))
        .map(str::to_owned)
        .collect();
    initial.reverse(); // preserve lexicographical DFS pop order
    let mut stack = initial;
    let mut reaches_actor = false;
    while let Some(peer) = stack.pop() {
        if peer == snapshot.actor {
            reaches_actor = true;
            continue;
        }
        match ensure_peer_cycle_node(db, snapshot, ops, &peer, cache)? {
            PeerCycleNode::Alive => return Ok(CycleState::Alive),
            PeerCycleNode::BlockedDeadEnd => {}
            PeerCycleNode::Waiting { deps } => {
                for dep in deps.iter().rev() {
                    if visited.insert(dep.clone()) {
                        stack.push(dep.clone());
                    }
                }
            }
        }
    }
    Ok(CycleState::Blocked { reaches_actor })
}

/// Bind choices to the roster in the input, not the roster at adoption.
/// A settlement follows a specific ready, explicitly resumed, or actively
/// executing / same-turn woken waiting edition. A publication follows an issuer
/// (accepted or already invited and running), whose next public notice need not
/// come from that edition, and rejects live circular or deadlocked peer-only
/// waits where watched/active peers are blocked with no active outbox/timer and
/// no operation in this turn waking them (unless this wait itself sets
/// `wake_at_unix` or a live non-peer event wake in `on_events`).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn validate_with_ops_at(
    db: &Connection,
    snapshot: &Snapshot,
    on_peer_settled: &[String],
    on_peer_publication: &[PeerPublication],
    wake_at_unix: Option<i64>,
    on_events: &[String],
    operations: &[Operation],
    adopt_now: i64,
) -> Result<()> {
    let is_social = store::head(db, "work", &snapshot.work)?
        .is_some_and(|w| w.body["kind"] == "social");
    validate_with_ops_context(
        db,
        snapshot,
        on_peer_settled,
        on_peer_publication,
        wake_at_unix,
        on_events,
        operations,
        adopt_now,
        is_social,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_with_ops_context(
    db: &Connection,
    snapshot: &Snapshot,
    on_peer_settled: &[String],
    on_peer_publication: &[PeerPublication],
    wake_at_unix: Option<i64>,
    on_events: &[String],
    operations: &[Operation],
    adopt_now: i64,
    is_social: bool,
    actor_signals_user_this_turn: bool,
) -> Result<()> {
    if let Some(t) = wake_at_unix {
        if !is_future_wake(t, snapshot, adopt_now) {
            let snapshot_now = snapshot.data["now_unix"].as_i64().unwrap_or(adopt_now);
            return Err(failure(format!(
                "continuation.wake_at_unix must be omitted or null (to wait for peer/user events), or a future Unix timestamp strictly after both now_unix + {MIN_FUTURE_WAKE_SECS} and current time ({adopt_now}) so timers do not immediately spin-wake (got wake_at_unix={t}, now_unix={snapshot_now})"
            )));
        }
    }
    for kind in on_events {
        if kind.trim().is_empty() {
            return Err(failure("Use nonblank event kinds for wait.on_events"));
        }
        if kind.starts_with("human_request:") || kind.starts_with('$') {
            continue;
        }
        if !store::is_known_wait_event_filter(kind) {
            return Err(failure(format!(
                "Unknown wait.on_events filter {kind:?}. Use known event filters such as \"user_message\", \"peer_message\", \"room_update\", \"delivery\", \"package_review\", \"result_review\", \"outcome_changed\", \"agreement\", \"tool_result\", \"human_request_progress\", \"request_return\", \"request_status\", or a human_request:<id>@<rev> handle (for peer publications use continuation.on_peer_publication; for peer settlement use continuation.on_peer_settled)."
            )));
        }
    }

    let mut cycle_cache = PeerCycleCache::new(is_social, actor_signals_user_this_turn);
    let mut actor_already_accepted = false;
    if !on_peer_publication.is_empty() {
        cycle_cache.ensure_work_loaded(db, &snapshot.work)?;
        actor_already_accepted = cycle_cache
            .participations
            .get(&snapshot.actor)
            .is_some_and(|r| r.body["accepted"] == true);
        let actor_accepted = actor_already_accepted
            || operations
                .iter()
                .any(|op| op.tool == "peer.respond" && op.input["accept"] == true);
        if !actor_accepted {
            return Err(failure(
                "Cannot wait on on_peer_publication before accepting your invitation (accepted: false). Call peer.respond({\"accept\": true, ...}) first, or claim a distinct work.outcome slice and launch provisional work.",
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
                    && p["declined"].as_bool() != Some(true)
                    && p["departure"].is_null()
                    && p["closed_by_activity"].is_null()
            })
    };
    let accepted_peers = || active_peers().filter(|p| p["accepted"] == true);

    if !on_peer_settled.is_empty() {
        cycle_cache.ensure_work_loaded(db, &snapshot.work)?;
        for basis in on_peer_settled {
            let mut matched = false;
            for p in accepted_peers() {
                let Some(peer) = p["persona"].as_str() else {
                    continue;
                };
                if tray::peer_participation_ref(p) != Some(basis.as_str()) {
                    continue;
                }
                if !cycle_cache.peer_is_live_and_running(peer, p) {
                    continue;
                }
                let peer_accepted = p["accepted"] == true;
                if p["continuation"]["kind"] == "ready"
                    || p["resume_requested"] == true
                    || (p["continuation"]["kind"] == "wait"
                        && (snapshot_execution_keeps_peer_alive(
                            &p["execution"],
                            &snapshot.work,
                            &p["continuation"],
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
    }

    if !on_peer_publication.is_empty() {
        cycle_cache.ensure_work_loaded(db, &snapshot.work)?;
        for publication in on_peer_publication {
            let invited_same_turn = !publication.peer.is_empty()
                && publication.peer != snapshot.actor
                && operations
                    .iter()
                    .any(|op| op.tool == "peer.invite" && op.input["persona"] == publication.peer)
                && cycle_cache.can_freshly_invite_peer(&publication.peer);
            let mut viable = invited_same_turn;
            if !viable {
                for p in active_peers() {
                    let Some(peer) = p["persona"].as_str() else {
                        continue;
                    };
                    if peer != publication.peer {
                        continue;
                    }
                    if !cycle_cache.peer_is_live_and_running(peer, p) {
                        continue;
                    }
                    if matches!(p["continuation"]["kind"].as_str(), Some("ready" | "wait"))
                        || p["resume_requested"] == true
                        || snapshot_execution_keeps_peer_alive(
                            &p["execution"],
                            &snapshot.work,
                            &p["continuation"],
                        )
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
    }

    let genuinely_unfiltered =
        on_events.is_empty() && on_peer_settled.is_empty() && on_peer_publication.is_empty();
    let has_external_wake = wake_at_unix.is_some_and(|t| is_future_wake(t, snapshot, adopt_now))
        || has_live_external_wait_event(
            db,
            snapshot,
            operations,
            &snapshot.actor,
            on_events,
            &mut cycle_cache,
        )?
        || (genuinely_unfiltered
            && has_live_unfiltered_external_wake(
                db,
                snapshot,
                operations,
                &snapshot.actor,
                &mut cycle_cache,
            )?)
        || operations.iter().any(|op| op.tool == "workcell.dispatch")
        || has_active_delegated_task(db, &snapshot.work, &snapshot.actor)?;

    let mut cached_hp_arrival: Option<bool> = None;
    let mut cached_events_arrival: Option<bool> = None;
    let mut get_hp_arrival = || -> Result<bool> {
        if let Some(v) = cached_hp_arrival {
            return Ok(v);
        }
        let v = store::has_high_priority_arrival(
            db,
            &snapshot.work,
            &snapshot.actor,
            snapshot.cursor,
        )?;
        cached_hp_arrival = Some(v);
        Ok(v)
    };
    let mut get_events_arrival = || -> Result<bool> {
        if let Some(v) = cached_events_arrival {
            return Ok(v);
        }
        let v = store::has_arrival(
            db,
            &snapshot.work,
            &snapshot.actor,
            snapshot.cursor,
            on_events,
        )?;
        cached_events_arrival = Some(v);
        Ok(v)
    };

    if !on_peer_publication.is_empty() && !has_external_wake {
        let watched: BTreeSet<&str> = on_peer_publication
            .iter()
            .map(|p| p.peer.as_str())
            .filter(|&peer| !peer.is_empty() && peer != snapshot.actor)
            .collect();
        if !watched.is_empty() {
            let already_has_arrival = publication_event_for(
                db,
                &snapshot.work,
                &snapshot.actor,
                actor_already_accepted,
                snapshot.cursor,
                on_peer_publication,
            )?
            .is_some()
                || get_hp_arrival()?
                || (!on_events.is_empty() && get_events_arrival()?);
            if !already_has_arrival {
                if let CycleState::Blocked {
                    reaches_actor: any_reaches_actor,
                } = check_peers_cycle_state(
                    db,
                    snapshot,
                    operations,
                    watched.iter().copied(),
                    &mut cycle_cache,
                )? {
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
                        "Peer publication wait rejected (deadlock): {detail}. Advance your own work (continuation: ready), emit an operation that wakes a peer, send a user reply / result.deliver / human.request (with \"user_message\" in on_events), set wake_at_unix, or stop instead."
                    )));
                }
            }
        }
    }

    if (!on_events.is_empty() || genuinely_unfiltered) && !has_external_wake {
        let cross_activity = operations
            .iter()
            .any(|op| matches!(op.tool.as_str(), "work.request" | "work.respond"))
            || cycle_cache.has_open_cross_activity_request(db, &snapshot.work, &snapshot.actor)?;
        let already_has_arrival = get_events_arrival()? || get_hp_arrival()?;
        if !cross_activity && !already_has_arrival {
            cycle_cache.ensure_work_loaded(db, &snapshot.work)?;
            let mut candidates = BTreeSet::<String>::new();
            for (other, record) in &cycle_cache.participations {
                if is_inactive_participation(&record.body)
                    || other.is_empty()
                    || *other == snapshot.actor
                {
                    continue;
                }
                candidates.insert(other.clone());
            }
            for op in operations.iter().filter(|op| op.tool == "peer.invite") {
                if let Some(invited) = op.input["persona"]
                    .as_str()
                    .filter(|who| !who.is_empty() && *who != snapshot.actor)
                {
                    candidates.insert(invited.to_owned());
                }
            }
            if let CycleState::Blocked {
                reaches_actor: any_reaches_actor,
            } = check_peers_cycle_state(
                db,
                snapshot,
                operations,
                candidates.iter().map(String::as_str),
                &mut cycle_cache,
            )? {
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
                    "Peer-only wait rejected (deadlock): waiting on {:?} with no live external wake or wake_at_unix, but {detail}. Advance work with continuation: ready, emit a peer.message / peer.invite that wakes a peer, send a user reply / result.deliver / human.request (with \"user_message\" in on_events), set wake_at_unix, or choose continuation: stop instead.",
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
    if reference
        .split_once(':')
        .is_none_or(|(kind, _)| kind != watch.kind.event())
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

fn publication_event_for(
    db: &Connection,
    work: &str,
    persona: &str,
    accepted: bool,
    cursor: i64,
    publications: &[PeerPublication],
) -> Result<Option<i64>> {
    if !accepted || publications.is_empty() {
        return Ok(None);
    }
    let Some(acceptance_seq) = store::latest_acceptance_seq(db, work, persona)? else {
        return Ok(None);
    };
    let mut query = db.prepare_cached(
        "SELECT e.digest,i.id,e.seq FROM events e JOIN invocations i ON i.id=e.invocation
        WHERE e.work=?1 AND e.seq>?2 AND e.seq>=?6 AND e.actor=?3 AND e.kind=?4 AND e.target='*'
          AND i.work=e.work AND i.actor=e.actor AND i.state='accepted'
          AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?5
                     AND j.kind='invitation' AND j.seq<=e.seq)
        ORDER BY e.seq ASC",
    )?;
    for trigger in publications {
        if trigger.peer == persona {
            continue;
        }
        let mut rows = query.query(params![
            work,
            cursor,
            trigger.peer,
            trigger.kind.event(),
            persona,
            acceptance_seq
        ])?;
        while let Some(row) = rows.next()? {
            // A broken pointer is not evidence of a peer issue. Keep looking:
            // it needn't mask an intact notice or a different chosen condition.
            if matches_issue(
                db,
                trigger,
                work,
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

/// Match the unread public notice, not the current delivery library, a private
/// copy, or a promise in a message. Use the chooser's inbox cursor, so issues
/// committed while it was thinking are neither missed nor consumed here.
pub(super) fn publication_event(
    db: &Connection,
    part: &Participation,
    publications: &[PeerPublication],
) -> Result<Option<i64>> {
    publication_event_for(
        db,
        &part.work,
        &part.persona,
        part.accepted,
        part.cursor,
        publications,
    )
}

/// Record each watched peer's observed participation revision from `snapshot`
/// so `publication_peer_stopped_ref` avoids deserializing `Snapshot` during
/// wait-signal polling. Freshly invited peers absent from `snapshot` are omitted
/// so `publication_peer_stopped_ref` falls back cleanly to the wait write rowid.
pub(super) fn publication_basis_revisions(
    snapshot: &Snapshot,
    on_peer_publication: &[PeerPublication],
) -> BTreeMap<String, i64> {
    let watched: BTreeSet<&str> = on_peer_publication
        .iter()
        .map(|w| w.peer.as_str())
        .filter(|&p| !p.is_empty() && p != snapshot.actor)
        .collect();
    let mut bases = BTreeMap::new();
    if watched.is_empty() {
        return bases;
    }
    for entry in tray::peers_or_participants(&snapshot.data) {
        let Some(peer) = entry["persona"].as_str() else {
            continue;
        };
        if !watched.contains(peer) {
            continue;
        }
        let rev = tray::peer_participation_ref(entry)
            .and_then(|r| r.rsplit_once('@'))
            .and_then(|(_, rev)| rev.parse::<i64>().ok())
            .or_else(|| entry["participation_revision"].as_i64())
            .filter(|&rev| rev > 0);
        if let Some(rev) = rev {
            bases.insert(peer.to_owned(), rev);
        }
    }
    bases
}

#[derive(Clone, Copy)]
struct StopFlags {
    stopped: bool,
    closed: bool,
    departed: bool,
}

impl StopFlags {
    fn from_body(body: &Value) -> Self {
        Self {
            stopped: is_stopped_participation(body),
            closed: !body["closed_by_activity"].is_null(),
            departed: !body["departure"].is_null(),
        }
    }

    fn initial() -> Self {
        Self {
            stopped: false,
            closed: false,
            departed: false,
        }
    }
}

fn load_stop_flags_at_revision(
    db: &Connection,
    peer_id: &str,
    revision: i64,
) -> Result<StopFlags> {
    if revision < 1 {
        return Ok(StopFlags::initial());
    }
    let digest: Option<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT digest FROM versions WHERE kind = 'participation' AND id = ?1 AND revision = ?2",
        )?;
        stmt.query_row(params![peer_id, revision], |r| r.get(0))
            .optional()?
    };
    Ok(digest
        .and_then(|d| store::object::<Value>(db, &d).ok())
        .map(|b| StopFlags::from_body(&b))
        .unwrap_or_else(StopFlags::initial))
}

struct WaitOriginFallback {
    wait_rowid: Option<i64>,
    snapshot_revs: Option<BTreeMap<String, i64>>,
}

/// Wake a peer-publication wait cleanly if any watched peer has moved to stop,
/// departed, declined, been closed, or had its own `persona:{peer}` control paused/canceled
/// (never triggering falsely on `global` or `work:{work}` pauses).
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
    let mut watched_peers = BTreeSet::new();
    for watch in on_peer_publication {
        if !watch.peer.is_empty() && watch.peer != part.persona {
            watched_peers.insert(watch.peer.as_str());
        }
    }
    if watched_peers.is_empty() {
        return Ok(None);
    }
    let mut fallback_origin: Option<WaitOriginFallback> = None;
    for peer in watched_peers {
        let peer_id = format!("{}/{peer}", part.work);
        let Some(head) = store::head(db, "participation", &peer_id)? else {
            continue;
        };
        if persona_control_stopped(db, peer)?.is_some() {
            return Ok(Some(head.reference.handle()));
        }
        if !is_stopped_participation(&head.body) {
            continue;
        }
        let (basis_rev, wait_rowid) =
            if let Some(rev) = part.peer_publication_bases.get(peer).copied() {
                (Some(rev), None)
            } else if let Some(origin) = fallback_origin.as_ref() {
                (
                    origin
                        .snapshot_revs
                        .as_ref()
                        .and_then(|map| map.get(peer).copied()),
                    origin.wait_rowid,
                )
            } else {
                let self_id = format!("{}/{}", part.work, part.persona);
                let mut origin_stmt = db.prepare_cached(
                    "SELECT v.rowid, i.snapshot FROM versions v JOIN invocations i ON i.id = v.invocation
                     WHERE v.kind = 'participation' AND v.id = ?1 AND i.work = ?2 AND i.actor = ?3 AND i.state = 'accepted'
                     ORDER BY v.revision DESC LIMIT 1",
                )?;
                let wait_origin: Option<(i64, String)> = origin_stmt
                    .query_row(params![self_id, part.work, part.persona], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()?;
                let loaded = match wait_origin {
                    Some((rowid, digest)) => WaitOriginFallback {
                        wait_rowid: Some(rowid),
                        snapshot_revs: store::snapshot_peer_revisions(db, &digest).ok(),
                    },
                    None => {
                        let mut rowid_stmt = db.prepare_cached(
                            "SELECT rowid FROM versions WHERE kind = 'participation' AND id = ?1 ORDER BY revision DESC LIMIT 1",
                        )?;
                        let rowid: Option<i64> = rowid_stmt
                            .query_row([&self_id], |r| r.get(0))
                            .optional()?;
                        WaitOriginFallback {
                            wait_rowid: rowid,
                            snapshot_revs: None,
                        }
                    }
                };
                let origin = fallback_origin.insert(loaded);
                (
                    origin
                        .snapshot_revs
                        .as_ref()
                        .and_then(|map| map.get(peer).copied()),
                    origin.wait_rowid,
                )
            };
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
        let Some(&(first_rev, _)) = candidates.first() else {
            continue;
        };
        let mut prev_flags = load_stop_flags_at_revision(db, &peer_id, first_rev - 1)?;
        let mut prev_rev = first_rev - 1;
        let mut transitioned = false;
        for (rev, digest) in candidates {
            if rev > prev_rev + 1 {
                prev_flags = load_stop_flags_at_revision(db, &peer_id, rev - 1)?;
            }
            let Ok(body) = store::object::<Value>(db, &digest) else {
                prev_flags = StopFlags::initial();
                prev_rev = rev;
                continue;
            };
            let cur = StopFlags::from_body(&body);
            if cur.stopped {
                let newly_closed = cur.closed && !prev_flags.closed;
                let newly_departed = cur.departed && !prev_flags.departed;
                if !prev_flags.stopped || newly_closed || newly_departed {
                    transitioned = true;
                    break;
                }
            }
            prev_flags = cur;
            prev_rev = rev;
        }
        if transitioned {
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
    if on_peer_settled.is_empty() {
        return Ok(vec![]);
    }
    let mut next_stmt = db.prepare_cached(
        "SELECT v.revision,v.digest FROM versions v JOIN invocations i ON i.id=v.invocation
         JOIN objects o ON o.digest=v.digest WHERE v.kind='participation' AND v.id=?1 AND v.revision>?2
         AND i.work=?3 AND i.actor=?4 AND i.state='accepted'
         AND json_valid(CAST(o.bytes AS TEXT))
         AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.pending_resume') END IS NULL
         AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.continuation.kind') END IN ('wait','stop')
         ORDER BY v.revision LIMIT 1",
    )?;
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
        let next: Option<(i64, String)> = next_stmt
            .query_row(
                params![basis.reference.id, basis.reference.revision, part.work, peer],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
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
        } else if let Some(stopped) = persona_control_stopped(db, peer)? {
            let head_ref = store::head(db, "participation", &basis.reference.id)?
                .map(|r| r.reference.handle())
                .unwrap_or_else(|| trigger.clone());
            let choice = stopped["state"].as_str().unwrap_or("paused");
            rows.push(json!({"peer":peer,"after":trigger,"choice_edition":head_ref,"choice":choice}));
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_authored_non_outbox_events_do_not_match_wait() {
        let unfiltered = json!({"kind": "wait", "reason": "idle"});
        let delivery_wait = json!({"kind": "wait", "reason": "d", "on_events": ["delivery"]});
        let return_wait = json!({"kind": "wait", "reason": "r", "on_events": ["request_return"]});

        assert!(!wait_matches_inbox_event_for(
            &unfiltered,
            "alice",
            "delivery",
            "*",
            false,
            true,
            true,
        ));
        assert!(!wait_matches_inbox_event_for(
            &delivery_wait,
            "alice",
            "delivery",
            "*",
            false,
            true,
            true,
        ));
        assert!(wait_matches_inbox_event_for(
            &delivery_wait,
            "alice",
            "tool_result",
            "alice",
            false,
            true,
            true,
        ));
        assert!(wait_matches_inbox_event_for(
            &return_wait,
            "alice",
            "request_reply",
            "alice",
            false,
            true,
            true,
        ));
    }

    #[test]
    fn result_review_op_targets_owner_and_artifact_author_for_object_and_shorthand_subjects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let blob = store::put(db, &json!({"body": "ok"})).expect("blob");
        store::write(
            db,
            "asset",
            "a-1",
            0,
            &json!({
                "work": "w1",
                "path": "notes.md",
                "blob": blob,
                "last_content_author": "bob"
            }),
            Some("inv-bob"),
        )
        .expect("asset");
        store::write(
            db,
            "delivery",
            "d-1",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "title": "Package",
                "artifacts": ["asset:a-1@1"]
            }),
            Some("inv-alice"),
        )
        .expect("delivery");

        let peer_wait = json!({"kind": "wait", "reason": "await", "on_events": ["peer_message", "user_message"]});
        let result_review_wait = json!({"kind": "wait", "reason": "await", "on_events": ["result_review"]});
        let explicit_package_review_wait = json!({"kind": "wait", "reason": "await", "on_events": ["package_review"]});

        for subject in [
            json!({"delivery": "delivery:d-1@1"}),
            json!("delivery:d-1@1"),
        ] {
            let op = Operation {
                id: "rev1".to_owned(),
                tool: "result.review".to_owned(),
                input: json!({
                    "subject": subject,
                    "criterion": "quality",
                    "finding": "needs tweak",
                    "verdict": "concern"
                }),
            };
            let (kind_a, target_a, _) = op_event_for_peer(db, &op, "alice").expect("alice");
            assert_eq!((kind_a, target_a.as_str()), ("package_review", "alice"));
            assert!(wait_matches_inbox_event_for(
                &peer_wait, "alice", kind_a, &target_a, true, true, true
            ));
            assert!(wait_matches_inbox_event_for(
                &result_review_wait,
                "alice",
                kind_a,
                &target_a,
                true,
                true,
                true
            ));

            let (kind_b, target_b, _) = op_event_for_peer(db, &op, "bob").expect("bob");
            assert_eq!((kind_b, target_b.as_str()), ("package_review", "bob"));
            assert!(wait_matches_inbox_event_for(
                &peer_wait, "bob", kind_b, &target_b, true, true, true
            ));
            assert!(wait_matches_inbox_event_for(
                &result_review_wait,
                "bob",
                kind_b,
                &target_b,
                true,
                true,
                true
            ));

            let (kind_d, target_d, _) = op_event_for_peer(db, &op, "dave").expect("dave");
            assert_eq!((kind_d, target_d.as_str()), ("package_review", "*"));
            assert!(!wait_matches_inbox_event_for(
                &peer_wait, "dave", kind_d, &target_d, true, true, true
            ));
            assert!(!wait_matches_inbox_event_for(
                &result_review_wait,
                "dave",
                kind_d,
                &target_d,
                true,
                true,
                true
            ));
            assert!(wait_matches_inbox_event_for(
                &explicit_package_review_wait,
                "dave",
                kind_d,
                &target_d,
                true,
                true,
                true
            ));
        }

        for subject in [
            json!({"artifacts": ["asset:a-1@1"]}),
            json!("asset:a-1@1"),
            json!(["asset:a-1@1"]),
        ] {
            let op = Operation {
                id: "rev2".to_owned(),
                tool: "result.review".to_owned(),
                input: json!({
                    "subject": subject,
                    "criterion": "quality",
                    "finding": "looks good",
                    "verdict": "supported"
                }),
            };
            let (_, target_b, _) = op_event_for_peer(db, &op, "bob").expect("bob");
            assert_eq!(target_b, "bob");
            let (_, target_a, _) = op_event_for_peer(db, &op, "alice").expect("alice");
            assert_eq!(target_a, "*");
        }
    }

    #[test]
    fn peer_message_cc_wakes_peer_and_breaks_peer_only_wait_deadlock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "kind": "task"}),
                None,
            )?;
            for persona in ["alice", "bob", "carol"] {
                store::write(
                    tx,
                    "persona",
                    persona,
                    0,
                    &json!({"id": persona, "lifecycle": "active"}),
                    None,
                )?;
            }
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &json!({
                    "persona": "alice",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "ready", "purpose": "coordinate"},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &json!({
                    "persona": "bob",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "wait", "reason": "await peer", "on_events": ["peer_message"]},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/carol",
                0,
                &json!({
                    "persona": "carol",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "stop", "reason": "done"},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let op_with_cc = Operation {
            id: "m1".to_owned(),
            tool: "peer.message".to_owned(),
            input: json!({
                "to": "carol",
                "cc": ["bob"],
                "text": "FYI bob, please check this",
                "references": []
            }),
        };
        assert_eq!(
            op_event_for_peer(db, &op_with_cc, "carol"),
            Some(("message", "carol".to_owned(), None))
        );
        assert_eq!(
            op_event_for_peer(db, &op_with_cc, "bob"),
            Some(("message", "bob".to_owned(), None))
        );
        assert_eq!(op_event_for_peer(db, &op_with_cc, "dave"), None);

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
        let on_events = vec!["peer_message".to_owned()];

        // Carol is stopped and Bob is waiting on peer_message; CC'ing Bob wakes Bob and breaks deadlock.
        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &on_events,
            std::slice::from_ref(&op_with_cc),
            1_000,
        )
        .is_ok());

        // Without CC'ing Bob, only stopped Carol is messaged, so peer-only wait deadlocks.
        let op_without_cc = Operation {
            id: "m1".to_owned(),
            tool: "peer.message".to_owned(),
            input: json!({
                "to": "carol",
                "text": "Note to stopped carol only",
                "references": []
            }),
        };
        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &on_events,
            std::slice::from_ref(&op_without_cc),
            1_000,
        )
        .is_err());
    }

    fn make_two_peer_wait_store(work_kind: &str) -> (tempfile::TempDir, store::Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "kind": work_kind}),
                None,
            )?;
            for persona in ["alice", "bob"] {
                store::write(
                    tx,
                    "persona",
                    persona,
                    0,
                    &json!({"id": persona, "lifecycle": "active"}),
                    None,
                )?;
            }
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &json!({
                    "persona": "alice",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {
                        "kind": "wait",
                        "reason": "await peer or user",
                        "on_events": ["user_message", "peer_message"]
                    },
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &json!({
                    "persona": "bob",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "ready", "purpose": "work"},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        (dir, s)
    }

    fn make_test_snapshot(actor: &str, cursor: i64) -> Snapshot {
        Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: "call-1".to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: "w1".to_owned(),
            actor: actor.to_owned(),
            epoch: 1,
            model: Some("m1".to_owned()),
            cursor,
            observation_through: cursor,
            work_delivery_head: None,
            data: json!({"now_unix": 1_000}),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        }
    }

    #[test]
    fn user_message_wait_deadlocks_between_two_task_peers_until_human_signal_or_delivery() {
        let (_dir, s) = make_two_peer_wait_store("task");
        let db = &s.db;
        let snapshot = make_test_snapshot("bob", 0);
        let user_and_peer = vec!["user_message".to_owned(), "peer_message".to_owned()];
        let acceptance_and_peer = vec!["user_acceptance".to_owned(), "peer_message".to_owned()];

        // Two accepted task peers with 0 replies and 0 deliveries:
        // Peer A (alice) sleeps on ["user_message", "peer_message"],
        // Peer B (bob) tries ["user_message", "peer_message"] -> REJECTED as deadlock!
        let err = validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &user_and_peer,
            &[],
            1_000,
        )
        .expect_err("phantom user_message must not mask mutual peer deadlock");
        assert!(
            err.to_string().contains("deadlock"),
            "expected deadlock rejection, got: {err}"
        );

        // Waiting on user_acceptance with 0 deliveries also deadlocks.
        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &acceptance_and_peer,
            &[],
            1_000,
        )
        .is_err());

        // Same-turn reply from actor makes user_message live.
        assert!(validate_with_ops_context(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &user_and_peer,
            &[],
            1_000,
            false,
            true,
        )
        .is_ok());

        // Same-turn result.deliver makes both user_message and user_acceptance live.
        let deliver_op = Operation {
            id: "d1".to_owned(),
            tool: "result.deliver".to_owned(),
            input: json!({
                "title": "Final",
                "artifacts": ["asset:a-1@1"],
                "scope": "claimed_complete",
                "supported_use": "ready",
                "evidence": [],
                "remaining": []
            }),
        };
        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &user_and_peer,
            std::slice::from_ref(&deliver_op),
            1_000,
        )
        .is_ok());
        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &acceptance_and_peer,
            std::slice::from_ref(&deliver_op),
            1_000,
        )
        .is_ok());

        // Once Peer A (alice) sends a reply, ["user_message", "peer_message"] succeeds!
        let reply_seq = store::event(
            db,
            "w1",
            "alice",
            "user",
            "reply",
            &json!({"text": "Clarifying question for operator"}),
            Some("inv-alice-1"),
        )
        .expect("reply event");
        let snapshot_after_reply = make_test_snapshot("bob", reply_seq);
        assert!(validate_with_ops_at(
            db,
            &snapshot_after_reply,
            &[],
            &[],
            None,
            &user_and_peer,
            &[],
            1_000,
        )
        .is_ok());

        // Once the operator answers with a newer user_message (invocation IS NULL) and both
        // peers have observed it, the awaiting-human-response window closes and deadlock
        // detection re-engages.
        let op_msg_seq = store::event(
            db,
            "w1",
            "operator",
            "*",
            "user_message",
            &json!({"text": "Go ahead with option A"}),
            None,
        )
        .expect("operator message");
        store::write(
            db,
            "participation",
            "w1/alice",
            1,
            &json!({
                "persona": "alice",
                "work": "w1",
                "accepted": true,
                "declined": false,
                "continuation": {
                    "kind": "wait",
                    "reason": "await peer or user",
                    "on_events": ["user_message", "peer_message"]
                },
                "cursor": op_msg_seq,
                "turn": 2,
                "context": [],
                "tools": [],
                "last_judgment": null,
                "last_evaluation": null
            }),
            None,
        )
        .expect("advance alice cursor");
        let snapshot_after_op = make_test_snapshot("bob", op_msg_seq);
        assert!(validate_with_ops_at(
            db,
            &snapshot_after_op,
            &[],
            &[],
            None,
            &user_and_peer,
            &[],
            1_000,
        )
        .is_err());

        // Once a delivery head exists, user_acceptance becomes live.
        store::write(
            db,
            "delivery",
            "d-1",
            0,
            &json!({"work": "w1", "owner": "alice", "title": "Final", "artifacts": []}),
            Some("inv-alice-2"),
        )
        .expect("delivery head");
        assert!(validate_with_ops_at(
            db,
            &snapshot_after_op,
            &[],
            &[],
            None,
            &acceptance_and_peer,
            &[],
            1_000,
        )
        .is_ok());
    }

    #[test]
    fn social_room_allows_user_message_wait_with_zero_replies_and_deliveries() {
        let (_dir, s) = make_two_peer_wait_store("social");
        let db = &s.db;
        let snapshot = make_test_snapshot("bob", 0);
        let user_and_peer = vec!["user_message".to_owned(), "peer_message".to_owned()];

        assert!(validate_with_ops_at(
            db,
            &snapshot,
            &[],
            &[],
            None,
            &user_and_peer,
            &[],
            1_000,
        )
        .is_ok());
    }

    #[test]
    fn result_review_resolves_same_turn_delivery_and_organize_aliases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "kind": "task"}),
                None,
            )?;
            for persona in ["alice", "bob"] {
                store::write(
                    tx,
                    "persona",
                    persona,
                    0,
                    &json!({"id": persona, "lifecycle": "active"}),
                    None,
                )?;
            }
            let blob = store::put(tx, &json!({"body": "bob artifact"}))?;
            store::write(
                tx,
                "asset",
                "a-bob",
                0,
                &json!({
                    "work": "w1",
                    "path": "drafts/report.md",
                    "blob": blob,
                    "last_content_author": "bob"
                }),
                Some("inv-bob-1"),
            )?;
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &json!({
                    "persona": "alice",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "ready", "purpose": "deliver and review"},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            // Bob is waiting ONLY on result_review (not delivery).
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &json!({
                    "persona": "bob",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {
                        "kind": "wait",
                        "reason": "await review of my artifact",
                        "on_events": ["result_review"]
                    },
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let snapshot = make_test_snapshot("alice", 0);
        let peer_only = vec!["peer_message".to_owned()];

        // 1. Chained result.deliver(id:"d1") + result.review(subject:{"delivery":"$d1"})
        //    resolves "$d1" to Bob's authored artifact and wakes Bob (no false deadlock).
        let chained_deliver_review = vec![
            Operation {
                id: "d1".to_owned(),
                tool: "result.deliver".to_owned(),
                input: json!({
                    "title": "Combined package",
                    "artifacts": ["asset:a-bob@1"],
                    "scope": "partial",
                    "supported_use": "review",
                    "evidence": [],
                    "remaining": ["address review"]
                }),
            },
            Operation {
                id: "r1".to_owned(),
                tool: "result.review".to_owned(),
                input: json!({
                    "subject": {"delivery": "$d1"},
                    "criterion": "accuracy",
                    "finding": "verify figures",
                    "verdict": "concern"
                }),
            },
        ];
        assert!(
            validate_with_ops_at(
                db,
                &snapshot,
                &[],
                &[],
                None,
                &peer_only,
                &chained_deliver_review,
                1_000,
            )
            .is_ok(),
            "same-turn $d1 delivery alias in result.review must recognize Bob's artifact and break deadlock"
        );

        // 2. Preceding asset.organize preserves last_content_author="bob" across "$org1".
        let chained_org_review = vec![
            Operation {
                id: "org1".to_owned(),
                tool: "asset.organize".to_owned(),
                input: json!({
                    "reference": "asset:a-bob@1",
                    "path": "final/report.md",
                    "cues": ["report"],
                    "retired": false,
                    "reason": "move to final folder"
                }),
            },
            Operation {
                id: "r2".to_owned(),
                tool: "result.review".to_owned(),
                input: json!({
                    "subject": {"artifacts": ["$org1"]},
                    "criterion": "accuracy",
                    "finding": "verify moved draft",
                    "verdict": "concern"
                }),
            },
        ];
        assert!(
            validate_with_ops_at(
                db,
                &snapshot,
                &[],
                &[],
                None,
                &peer_only,
                &chained_org_review,
                1_000,
            )
            .is_ok(),
            "same-turn $org1 organize alias in result.review must preserve Bob's last_content_author"
        );

        // 3. Preceding asset.save authored by Alice does NOT falsely target Bob.
        let alice_only_ops = vec![
            Operation {
                id: "s1".to_owned(),
                tool: "asset.save".to_owned(),
                input: json!({
                    "path": "notes/alice.md",
                    "text": "alice content",
                    "cues": ["alice"]
                }),
            },
            Operation {
                id: "d2".to_owned(),
                tool: "result.deliver".to_owned(),
                input: json!({
                    "title": "Alice-only package",
                    "artifacts": ["$s1"],
                    "scope": "partial",
                    "supported_use": "review",
                    "evidence": [],
                    "remaining": []
                }),
            },
            Operation {
                id: "r3".to_owned(),
                tool: "result.review".to_owned(),
                input: json!({
                    "subject": {"delivery": "$d2"},
                    "criterion": "accuracy",
                    "finding": "self-check",
                    "verdict": "supported"
                }),
            },
        ];
        assert!(
            validate_with_ops_at(
                db,
                &snapshot,
                &[],
                &[],
                None,
                &peer_only,
                &alice_only_ops,
                1_000,
            )
            .is_err(),
            "Alice-only asset.save + deliver + review must NOT falsely claim to wake Bob on result_review"
        );
    }

    #[test]
    fn mutating_tool_classifier_includes_workcell_image_and_pdf_tools() {
        for tool in [
            "workcell.dispatch",
            "workcell.answer_consultation",
            "workcell.cancel",
            "document.render_pdf",
            "image.read",
            "image.render_svg",
        ] {
            let op = Operation {
                id: "op1".to_owned(),
                tool: tool.to_owned(),
                input: json!({}),
            };
            assert!(
                is_mutating_or_peer_visible_op(&op),
                "{tool} must be classified as mutating/peer-visible"
            );
        }
        for tool in ["workcell.status", "asset.list", "tools.search", "work.outcomes"] {
            let op = Operation {
                id: "op1".to_owned(),
                tool: tool.to_owned(),
                input: json!({}),
            };
            assert!(
                !is_mutating_or_peer_visible_op(&op),
                "read-only tool {tool} must not be classified as mutating"
            );
        }
    }

    #[test]
    fn unfiltered_wait_detects_mutual_and_solo_deadlocks_without_external_wake() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "kind": "task"}),
                None,
            )?;
            for persona in ["alice", "bob"] {
                store::write(
                    tx,
                    "persona",
                    persona,
                    0,
                    &json!({"id": persona, "lifecycle": "active"}),
                    None,
                )?;
            }
            // Alice is in a completely unfiltered wait (on_events: [], on_peer_settled: [], on_peer_publication: []).
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &json!({
                    "persona": "alice",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {
                        "kind": "wait",
                        "reason": "unfiltered idle",
                        "on_events": []
                    },
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &json!({
                    "persona": "bob",
                    "work": "w1",
                    "accepted": true,
                    "declined": false,
                    "continuation": {"kind": "ready", "purpose": "working"},
                    "cursor": 0,
                    "turn": 1,
                    "context": [],
                    "tools": [],
                    "last_judgment": null,
                    "last_evaluation": null
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let bob_snap = make_test_snapshot("bob", 0);

        // 1. Bob choosing an unfiltered wait while Alice is also unfiltered -> mutual deadlock rejected!
        let err = validate_with_ops_at(db, &bob_snap, &[], &[], None, &[], &[], 1_000)
            .expect_err("unfiltered wait must not bypass mutual deadlock detection");
        assert!(
            err.to_string().contains("deadlock"),
            "expected deadlock rejection, got: {err}"
        );

        // 2. Bob choosing filtered peer_message wait while Alice is unfiltered -> ALSO rejected (Alice is not alive without external wake)!
        let peer_only = vec!["peer_message".to_owned()];
        assert!(
            validate_with_ops_at(db, &bob_snap, &[], &[], None, &peer_only, &[], 1_000).is_err(),
            "peer in unfiltered wait without human/external wake must not mask deadlock"
        );

        // 3. Bob waking Alice with peer.message makes Bob's unfiltered wait valid.
        let wake_alice = Operation {
            id: "m1".to_owned(),
            tool: "peer.message".to_owned(),
            input: json!({"to": "alice", "text": "over to you", "references": []}),
        };
        assert!(validate_with_ops_at(
            db,
            &bob_snap,
            &[],
            &[],
            None,
            &[],
            std::slice::from_ref(&wake_alice),
            1_000,
        )
        .is_ok());

        // 4. Once an unanswered user reply exists, unfiltered wait becomes live and succeeds.
        let reply_seq = store::event(
            db,
            "w1",
            "alice",
            "user",
            "reply",
            &json!({"text": "Need operator decision"}),
            Some("inv-alice-1"),
        )
        .expect("reply event");
        let bob_after_reply = make_test_snapshot("bob", reply_seq);
        assert!(validate_with_ops_at(db, &bob_after_reply, &[], &[], None, &[], &[], 1_000).is_ok());
    }
}
