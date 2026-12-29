//! Voluntary departure and acceptance of released work. Each ownership change
//! and its originating decision commit together with the participation change.
use super::{
    context::{self, Snapshot},
    failure, handoff, id,
    protocol::{Continuation, Operation, Participation, PendingResume, Persona},
    store, Result,
};
mod resume_all;
pub use resume_all::ResumePlan;
pub(super) use resume_all::request_all;

use rusqlite::{params, Connection};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Leave {
    /// Why you are ending your participation in this activity.
    reason: String,
    /// Remaining duties outside your recorded unfinished outcomes. Empty means none declared.
    #[serde(default)]
    additional_remaining: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TakeResponsibility {
    /// An exact current unowned or follow_through_gap outcome in this activity that was supplied to you.
    outcome: String,
    /// Your reason for accepting the remaining duties.
    reason: String,
}

fn unsettled(db: &Connection, work: &str, actor: Option<&str>) -> Result<Vec<Value>> {
    let rows = {
        let mut query = db.prepare_cached(
            "SELECT id,actor,state,invocation,operation,result FROM outbox
             WHERE work=?1 AND (?2 IS NULL OR actor=?2) AND state IN ('pending','dispatched','uncertain') ORDER BY rowid",
        )?;
        let collected = query
            .query_map(params![work, actor], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    rows.into_iter()
        .map(|(id, actor, state, invocation, operation, result)| {
            let op: Operation = store::object(db, &operation)?;
            Ok(json!({"id":id,"actor":actor,"state":state,"invocation":invocation,"operation":op.id,"tool":op.tool,
                "request":format!("object:{operation}"),"result":result.map(|r|format!("object:{r}"))}))
        })
        .collect()
}

struct Released {
    outcomes: Vec<Value>,
    unfinished_outcomes: Vec<String>,
    offers: Vec<Value>,
    effects: Vec<Value>,
}

/// A voluntary departure releases one participant. Ending the activity releases
/// every unfinished owned outcome. The original owner and mandate remain readable.
fn release_work(
    db: &Connection,
    work: &str,
    actor: Option<&str>,
    proof: &str,
    call: Option<&str>,
) -> Result<Released> {
    let (cause, field, offer_state, reason) = match actor {
        Some(_) => (
            "departure",
            "released_by_departure",
            "closed_on_departure",
            "The participant left before dispatch",
        ),
        None => (
            "dissolution",
            "released_by_dissolution",
            "closed_on_dissolution",
            "The activity ended before dispatch",
        ),
    };
    let mut outcomes = Vec::new();
    let mut unfinished_outcomes = Vec::new();
    for outcome in store::in_work(db, "outcome", work)? {
        if !handoff::unfinished(&outcome.body) {
            continue;
        }
        let Some(owner) = outcome.body["owner"].as_str() else {
            unfinished_outcomes.push(outcome.reference.handle());
            continue;
        };
        if actor.is_some_and(|member| member != owner) {
            unfinished_outcomes.push(outcome.reference.handle());
            continue;
        }
        let prior = outcome.reference.handle();
        let mut body = outcome.body;
        body["original_author"] = body
            .get("original_author")
            .unwrap_or(&body["owner"])
            .clone();
        body["owner"] = Value::Null;
        // Prior versions retain earlier releases and acceptances.
        let fields = body
            .as_object_mut()
            .ok_or_else(|| failure("Invalid outcome body"))?;
        fields.remove("released_by_departure");
        fields.remove("released_by_dissolution");
        fields.remove("accepted_responsibility");
        fields.remove("accepted_handoff");
        body[field] = json!(proof);
        body["prior_outcome"] = json!(prior);
        let next = store::write(
            db,
            "outcome",
            &outcome.reference.id,
            outcome.reference.revision,
            &body,
            call,
        )?;
        let next_handle = next.handle();
        unfinished_outcomes.push(next_handle.clone());
        outcomes.push(json!({"prior_outcome":prior,"outcome":next_handle}));
    }
    let mut offers = Vec::new();
    for mut offer in store::in_work(db, "handoff", work)? {
        if offer.body["state"] != "offered"
            || actor
                .is_some_and(|member| offer.body["from"] != member && offer.body["to"] != member)
        {
            continue;
        }
        let prior = offer.reference.handle();
        offer.body["state"] = json!(offer_state);
        offer.body[cause] = json!(proof);
        let next = store::write(
            db,
            "handoff",
            &offer.reference.id,
            offer.reference.revision,
            &offer.body,
            call,
        )?;
        offers.push(json!({"prior_offer":prior,"reference":next.handle()}));
    }
    let mut effects = unsettled(db, work, actor)?;
    for effect in &mut effects {
        if effect["state"] != "pending" {
            continue;
        }
        let effect_id = effect["id"]
            .as_str()
            .ok_or_else(|| failure("Missing pending effect ID"))?;
        let receipt = store::put(
            db,
            &json!({(cause):proof,"effect":effect_id,"dispatched":false,
            "success":false,"reason":reason}),
        )?;
        let updated = {
            let mut stmt = db.prepare_cached(
                "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
            )?;
            stmt.execute(params![effect_id, receipt])?
        };
        if updated != 1 {
            return Err(failure("Pending effect changed during release"));
        }
        store::clear_outbox_claims_for(db, effect_id)?;
        let result = format!("object:{receipt}");
        let who = effect["actor"]
            .as_str()
            .ok_or_else(|| failure("Missing effect author"))?;
        store::event(
            db,
            work,
            who,
            who,
            "tool_result",
            &json!({"effect":effect_id,"operation":effect["operation"],
            "tool":effect["tool"],"result":result,"context":"complete",(cause):proof}),
            effect["invocation"].as_str(),
        )?;
        effect["state"] = json!("superseded");
        effect["result"] = json!(result);
    }
    Ok(Released {
        outcomes,
        unfinished_outcomes,
        offers,
        effects,
    })
}

pub(super) fn leave(
    db: &Connection,
    snapshot: &Snapshot,
    part: &mut Participation,
    action: Leave,
) -> Result<Value> {
    let work = &snapshot.work;
    let actor = &snapshot.actor;
    let call = &snapshot.invocation;
    if !part.accepted
        || part.declined
        || part.departure.is_some()
        || part.closed_by_activity.is_some()
        || action.reason.trim().is_empty()
        || action
            .additional_remaining
            .iter()
            .any(|s| s.trim().is_empty())
    {
        return Err(failure(
            "An active participant can leave with a reason and nonblank additional duties",
        ));
    }
    let departure = format!("departure:{call}@1");
    let commitment = context::commitment(db, work, actor)?;
    let Released {
        outcomes: mut released,
        offers: closed,
        effects,
        ..
    } = release_work(db, work, Some(actor), &departure, Some(call))?;
    if !action.additional_remaining.is_empty() {
        let description = commitment
            .as_ref()
            .and_then(|c| c["record"]["commitment"].as_str())
            .unwrap_or("Remaining commitment");
        let body = json!({"work":work,"owner":null,"original_author":actor,"description":description,"state":"open",
            "remaining":action.additional_remaining,"artifacts":[],"assumptions":[],"dependencies":[],"evidence":[departure],
            "released_by_departure":departure});
        let outcome = store::write(db, "outcome", &id("outcome")?, 0, &body, Some(call))?;
        released.push(json!({"prior_outcome":null,"outcome":outcome.handle()}));
    }
    let body = json!({"actor":actor,"work":work,"decision":call,"brief":snapshot.data["work"]["reference"],
        "prior_participation":format!("participation:{work}/{actor}@{}",snapshot.participation_revision),
        "reason":action.reason,"commitment_at_departure":commitment,"additional_remaining":action.additional_remaining,
        "released_outcomes":released,"closed_offers":closed,"effect_observations":effects,"at_unix":super::now()});
    store::write(db, "departure", call, 0, &body, Some(call))?;
    let notice=json!({"departure":departure,"actor":actor,"reason":action.reason,
        "released_outcomes":released,"closed_offers":closed});
    let source=store::event(db,work,actor,"*","participation_left",&notice,Some(call))?;
    super::activity_requests::return_participation(db,snapshot,source,"request_left",&notice)?;
    part.accepted = false;
    part.departure = Some(departure.clone());
    part.peer_request_cursors.clear();
    part.peer_publication_bases.clear();
    Ok(
        json!({"departure":departure,"released_outcomes":released,"closed_offers":closed,"effect_observations":effects}),
    )
}

pub(super) fn assume(
    db: &Connection,
    snapshot: &Snapshot,
    part: &Participation,
    action: TakeResponsibility,
) -> Result<Value> {
    if !part.accepted
        || part.declined
        || part.departure.is_some()
        || part.closed_by_activity.is_some()
        || action.reason.trim().is_empty()
        || !snapshot.supplied_references.contains(&action.outcome)
    {
        return Err(failure(
            "Accept an observed unowned or follow_through_gap outcome as a current participant and explain why",
        ));
    }
    let record = store::exact(db, &action.outcome)?;
    if record.reference.kind != "outcome"
        || record.reference.handle() != action.outcome
        || record.body["work"] != snapshot.work
        || !handoff::unfinished(&record.body)
        || store::required(db, "outcome", &record.reference.id)?.reference != record.reference
    {
        return Err(failure(
            "This exact outcome is no longer current unfinished work in this activity",
        ));
    }
    let explicitly_unowned = record.body["owner"].is_null()
        && (record.body["released_by_departure"].is_string()
            || record.body["released_by_dissolution"].is_string());
    let gap_previous_owner: Option<String> = if explicitly_unowned {
        None
    } else {
        let Some(prev_owner) = record.body["owner"].as_str() else {
            return Err(failure(
                "This exact outcome is no longer the current unowned work in this activity",
            ));
        };
        if prev_owner == snapshot.actor {
            return Err(failure(
                "You already own this outcome; update or complete it directly instead of assuming it",
            ));
        }
        let ownership = handoff::ownership(db, std::slice::from_ref(&record))?;
        let is_gap = ownership
            .get(&action.outcome)
            .and_then(|row| row["state"].as_str())
            == Some("follow_through_gap");
        if !is_gap {
            return Err(failure(
                "This exact outcome is actively owned (not unowned or in a follow_through_gap state); use work.handoff instead",
            ));
        }
        if decision_in_flight(db, &snapshot.work, prev_owner)? {
            return Err(failure(
                "The previous owner still has a decision in flight in this activity; wait for it to finish before assuming this outcome",
            ));
        }
        Some(prev_owner.to_owned())
    };
    let key = id("acceptance")?;
    let proof = format!("responsibility_acceptance:{key}@1");
    let mut body = record.body;
    body["original_author"] = body
        .get("original_author")
        .filter(|v| !v.is_null())
        .unwrap_or(&body["owner"])
        .clone();
    body["owner"] = json!(snapshot.actor);
    body["prior_outcome"] = json!(action.outcome);
    body["accepted_responsibility"] = json!(proof);
    body.as_object_mut()
        .ok_or_else(|| failure("Invalid outcome body"))?
        .remove("accepted_handoff");
    let next = store::write(
        db,
        "outcome",
        &record.reference.id,
        record.reference.revision,
        &body,
        Some(&snapshot.invocation),
    )?;
    let mut closed_offers = Vec::new();
    for mut offer in store::in_work(db, "handoff", &snapshot.work)? {
        if offer.body["state"] != "offered"
            || offer.body["outcome_id"].as_str() != Some(record.reference.id.as_str())
        {
            continue;
        }
        let prior = offer.reference.handle();
        offer.body["state"] = json!("closed_on_assumption");
        offer.body["responsibility_acceptance"] = json!(proof);
        let closed = store::write(
            db,
            "handoff",
            &offer.reference.id,
            offer.reference.revision,
            &offer.body,
            Some(&snapshot.invocation),
        )?;
        closed_offers.push(json!({"prior_offer": prior, "reference": closed.handle()}));
    }
    let release = if gap_previous_owner.is_none() {
        body["released_by_dissolution"]
            .as_str()
            .or(body["released_by_departure"].as_str())
    } else {
        None
    };
    let mut evidence = json!({
        "work": snapshot.work,
        "actor": snapshot.actor,
        "decision": snapshot.invocation,
        "reason": action.reason,
        "brief": snapshot.data["work"]["reference"],
        "release": release,
        "unowned_outcome": action.outcome,
        "accepted_outcome": next.handle(),
    });
    if let Some(prev_owner) = gap_previous_owner.as_deref() {
        evidence["previous_owner"] = json!(prev_owner);
        evidence["gap_state"] = json!("follow_through_gap");
    }
    if !closed_offers.is_empty() {
        evidence["closed_offers"] = json!(closed_offers);
    }
    store::write(
        db,
        "responsibility_acceptance",
        &key,
        0,
        &evidence,
        Some(&snapshot.invocation),
    )?;
    let mut notice = json!({
        "reference": proof,
        "unowned_outcome": action.outcome,
        "accepted_outcome": next.handle(),
        "reason": action.reason,
    });
    if let Some(prev_owner) = gap_previous_owner.as_deref() {
        notice["previous_owner"] = json!(prev_owner);
        notice["gap_state"] = json!("follow_through_gap");
    }
    if !closed_offers.is_empty() {
        notice["closed_offers"] = json!(closed_offers);
    }
    store::event(
        db,
        &snapshot.work,
        &snapshot.actor,
        "*",
        "responsibility_accepted",
        &notice,
        Some(&snapshot.invocation),
    )?;
    let mut receipt = json!({
        "reference": proof,
        "outcome": next.handle(),
        "responsible": snapshot.actor,
    });
    if let Some(prev_owner) = gap_previous_owner.as_deref() {
        receipt["previous_owner"] = json!(prev_owner);
        receipt["gap_state"] = json!("follow_through_gap");
    }
    if !closed_offers.is_empty() {
        receipt["closed_offers"] = json!(closed_offers);
    }
    Ok(receipt)
}

fn unsettled_inference(db: &Connection, work: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare_cached(
        "SELECT id,actor,state,receipt FROM invocations WHERE work=?1 AND state IN
        ('prepared','dispatched','responded','probe_prepared','probe_dispatched','uncertain') ORDER BY rowid",
    )?;
    let rows=query.query_map([work], |r| Ok(json!({"invocation":r.get::<_,String>(0)?,
        "actor":r.get::<_,String>(1)?,"state":r.get::<_,String>(2)?,"receipt":r.get::<_,Option<String>>(3)?.map(|digest|format!("object:{digest}"))})))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn resume_block(part: &Participation) -> Option<&'static str> {
    if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
        Some("Send a fresh invitation after a decline, departure or dissolution. The persona decides whether to rejoin.")
    } else if part.pending_resume.is_some() || matches!(part.continuation, Continuation::Ready { .. }) {
        Some("The participation is already ready or has a pending resume. No second resume was recorded.")
    } else {
        None
    }
}

fn decision_in_flight(db: &Connection, work: &str, actor: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM invocations WHERE work=?1 AND actor=?2
        AND state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched'))",
    )?;
    Ok(stmt.query_row(params![work, actor], |r| r.get(0))?)
}

/// Admit one more decision without replacing the last continuation or treating
/// the operator's reason as the participant's own purpose or commitment.
/// The caller holds the same write transaction used for operator request IDs.
pub(super) fn request_resume(
    db: &Connection, work: &str, actor: &str, operator: &str, reason: &str, expected: &str,
) -> Result<Value> {
    let activity = store::open_activity(db, work)?;
    let person = store::required(db, "persona", actor)?;
    if person.body["lifecycle"].as_str() == Some("retired") {
        return Err(failure(format!("Cannot resume retired persona {actor}.")));
    }
    let prior = store::required(db, "participation", &format!("{work}/{actor}"))?;
    if expected != prior.reference.handle() {
        return Err(failure("The participation changed or belongs to someone else. Inspect the current wait or stop first."));
    }
    let mut part: Participation = serde_json::from_value(prior.body)?;
    if part.work != work || part.persona != actor {
        return Err(failure("Participation does not match this activity and persona."));
    }
    if let Some(reason) = resume_block(&part) { return Err(failure(reason)); }
    if operator.trim().is_empty() { return Err(failure("An operator name is required for attribution.")); }
    if reason.trim().is_empty() { return Err(failure("Give an attributed reason to resume.")); }
    // A timer or arrival can already have admitted a waiting participant even
    // though its last accepted continuation is still wait. Do not stale that call.
    if decision_in_flight(db, work, actor)? { return Err(failure("A decision on this activity is already in flight. Inspect its result before resuming.")); }
    let event = store::event(db, work, operator, actor, "explicit_resume", &json!({
        "reason":reason, "previous_participation":expected, "brief":activity.reference.handle()
    }), None)?;
    part.pending_resume = Some(PendingResume { requested_by: operator.into(), event: format!("experience:event-{event}@1") });
    let next = store::write(db, "participation", &prior.reference.id, prior.reference.revision, &part, None)?;
    Ok(json!({"resumed":actor,"work":work,"previous_participation":expected,"participation":next.handle(),
        "pending_resume":part.pending_resume,"preserved_continuation":part.continuation,
        "scheduling_controls":super::controls::relevant(db,work,actor)?}))
}

/// End or reopen the local activity as its named operator. A closure records
/// the prior commitments and outside state before releasing anything.
pub(super) fn change_activity(
    db: &Connection,
    work: &str,
    operator: &str,
    reason: &str,
    expected: Option<&str>,
    reopen: bool,
) -> Result<Value> {
    let mut activity = store::required(db, "work", work)?;
    let prior = activity.reference.handle();
    if expected.is_some_and(|seen| seen != prior) {
        return Err(failure(
            "The activity changed. Inspect its current revision first",
        ));
    }
    if operator.trim().is_empty() {
        return Err(failure("An operator name is required for attribution"));
    }
    if reason.trim().is_empty() {
        return Err(failure("Give a reason for changing this activity"));
    }
    let dissolved = activity.body["phase"] == "dissolved";
    if dissolved != reopen {
        return Err(failure(if dissolved {
            "This activity has already ended"
        } else {
            "This activity is already open"
        }));
    }
    if reopen {
        let dissolution = activity.body["last_dissolution"].clone();
        activity.body["phase"] = json!("open");
        let next = store::write(
            db,
            "work",
            work,
            activity.reference.revision,
            &activity.body,
            None,
        )?;
        let change = json!({"work":work,"operator":operator,"reason":reason,"prior_brief":prior,
            "brief":next.handle(),"dissolution":dissolution,"participations_resumed":false});
        store::event(db, work, operator, "*", "activity_reopened", &change, None)?;
        return Ok(change);
    }
    let key = id("dissolution")?;
    let proof = format!("dissolution:{key}@1");
    let mut members = Vec::new();
    for row in store::in_work(db, "participation", work)? {
        let mut part: Participation = serde_json::from_value(row.body)?;
        let prior = row.reference.handle();
        let commitment = context::commitment(db, work, &part.persona)?;
        let mut member = json!({"actor":part.persona,"participation":prior,"accepted":part.accepted,
            "commitment":commitment,"last_judgment":part.last_judgment,"continuation":part.continuation});
        if !part.declined && part.departure.is_none() && part.closed_by_activity.is_none() {
            part.accepted = false;
            part.pending_resume = None;
            part.closed_by_activity = Some(proof.clone());
            part.peer_request_cursors.clear();
            part.peer_publication_bases.clear();
            part.continuation = super::protocol::Continuation::Stop {
                reason: format!("Activity ended by {operator}: {reason}"),
            };
            let next = store::write(
                db,
                "participation",
                &row.reference.id,
                row.reference.revision,
                &part,
                None,
            )?;
            member["closed_participation"] = json!(next.handle());
        }
        members.push(member);
    }
    let Released {
        outcomes,
        unfinished_outcomes: unfinished,
        offers,
        effects,
    } = release_work(db, work, None, &proof, None)?;
    activity.body["phase"] = json!("dissolved");
    activity.body["last_dissolution"] = json!(proof);
    let next = store::write(
        db,
        "work",
        work,
        activity.reference.revision,
        &activity.body,
        None,
    )?;
    let human_roles = super::task_roles::at_closure(db, work, &proof)?;
    let outside = super::human_requests::register::observations(db, work)?;
    let body = json!({"work":work,"operator":operator,"reason":reason,"at_unix":super::now(),"prior_brief":prior,
        "brief":next.handle(),"human_roles_at_closure":human_roles,"outside_steps_at_closure":outside,"members":members,"released_outcomes":outcomes,"unfinished_outcomes":unfinished,
        "closed_offers":offers,"effect_observations":effects,"inference_observations":unsettled_inference(db,work)?,
        "retention_scope":"immutable_sqlite_history_retained","local_only_not_deleted":true});
    store::write(db, "dissolution", &key, 0, &body, None)?;
    let change = json!({"work":work,"dissolution":proof,"operator":operator,"reason":reason,"brief":next.handle(),
        "unfinished_outcomes":unfinished,"retention_scope":"immutable_sqlite_history_retained","local_only_not_deleted":true});
    store::event(db, work, operator, "*", "activity_dissolved", &change, None)?;
    Ok(change)
}

/// Current membership and exact transitions in a single operator-selected activity.
pub fn responsibilities(db: &Connection, work: &str) -> Result<Value> {
    let activity = store::required(db, "work", work)?;
    let outcomes = store::in_work(db, "outcome", work)?;
    let ownership = handoff::ownership(db, &outcomes)?;
    let mut closures = store::in_work(db, "dissolution", work)?;
    closures.sort_by_key(|c| {
        c.body["brief"]
            .as_str()
            .and_then(|b| b.rsplit_once('@'))
            .and_then(|(_, rev)| rev.parse::<i64>().ok())
            .unwrap_or(0)
    });
    let mut members = Vec::new();
    for p in store::in_work(db, "participation", work)? {
        let actor = p.body["persona"]
            .as_str()
            .ok_or_else(|| failure("Missing participant"))?;
        let state = if p.body["closed_by_activity"].is_string() {
            "activity ended"
        } else if p.body["departure"].is_string() {
            "departed"
        } else if p.body["declined"] == true {
            "declined"
        } else if p.body["accepted"] == true {
            "accepted"
        } else {
            "invited"
        };
        members.push(json!({"actor":actor,"label":store::required(db,"persona",actor)?.body["label"],"state":state,"participation":p.reference.handle(),"continuation":p.body["continuation"],"pending_resume":p.body["pending_resume"],
            "current_commitment":context::commitment(db,work,actor)?,"departure":p.body["departure"],"closed_by_activity":p.body["closed_by_activity"]}));
    }
    let outside_steps = super::human_requests::register::observations(db, work)?;
    let mut departures = store::in_work(db, "departure", work)?;
    departures.sort_by_key(|d| d.body["at_unix"].as_i64().unwrap_or(0));
    Ok(
        json!({"work":work,"brief":activity.reference.handle(),"phase":activity.body["phase"],
        "kind":activity.body["kind"],"human_roles":super::task_roles::entries(db,work)?,
        "brief_requester":activity.body["requester"],"outside_steps":outside_steps,"dissolutions":closures,"members":members,"outcomes":outcomes,"ownership":ownership,
        "offers":handoff::offers(db,Some(work))?,"departures":departures,
        "responsibility_acceptances":store::in_work(db,"responsibility_acceptance",work)?,
        "unsettled_effects":unsettled(db,work,None)?,"unsettled_inference":unsettled_inference(db,work)?}),
    )
}

/// Collect blocking duties that must be resolved before retiring a persona:
/// active participations in open activities, unfinished owned outcomes,
/// unsettled outbox effects, in-flight decision invocations, open human
/// requests, active delegated workcells, and open consultations. Also returns
/// all works where the persona has a participation record so `retire_persona`
/// avoids rescanning `participation` heads.
fn retirement_blockers(db: &Connection, persona: &str) -> Result<(Vec<Value>, Vec<String>)> {
    let mut blockers = Vec::new();
    let mut participated_works = Vec::new();
    for part_rec in store::list(db, "participation")? {
        if part_rec.body["persona"] != persona {
            continue;
        }
        let part: Participation = serde_json::from_value(part_rec.body)?;
        participated_works.push(part.work.clone());
        if !part.declined && part.departure.is_none() && part.closed_by_activity.is_none() {
            let open = store::head(db, "work", &part.work)?
                .is_some_and(|w| w.body["phase"] != "dissolved");
            if open {
                blockers.push(json!({
                    "kind": "active_participation",
                    "work": part.work,
                    "participation": part_rec.reference.handle(),
                    "reason": "active participation requires voluntary departure or activity dissolution before retirement",
                }));
            }
        }
    }
    for outcome in store::list(db, "outcome")? {
        if outcome.body["owner"].as_str() == Some(persona) && handoff::unfinished(&outcome.body) {
            blockers.push(json!({
                "kind": "unfinished_outcome",
                "work": outcome.body["work"],
                "outcome": outcome.reference.handle(),
                "reason": "unfinished owned outcome requires handoff, completion, or release before retirement",
            }));
        }
    }
    {
        let mut outbox_stmt = db.prepare_cached(
            "SELECT id, work, state FROM outbox
             WHERE actor = ?1 AND state IN ('pending', 'dispatched', 'uncertain')
             ORDER BY rowid",
        )?;
        for row in outbox_stmt.query_map(params![persona], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })? {
            let (effect_id, work, state) = row?;
            blockers.push(json!({
                "kind": "unsettled_effect",
                "work": work,
                "effect": effect_id,
                "state": state,
                "reason": "unsettled effect requires settlement or reconciliation before retirement",
            }));
        }
    }
    {
        let mut inv_stmt = db.prepare_cached(
            "SELECT id, work, state FROM invocations
             WHERE actor = ?1 AND state IN ('prepared', 'dispatched', 'responded', 'probe_prepared', 'probe_dispatched', 'uncertain')
             ORDER BY created",
        )?;
        for row in inv_stmt.query_map(params![persona], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })? {
            let (invocation_id, work, state) = row?;
            blockers.push(json!({
                "kind": "inflight_invocation",
                "work": work,
                "invocation": invocation_id,
                "state": state,
                "reason": "in-flight decision invocation requires completion or cancellation before retirement",
            }));
        }
    }
    for req in store::list(db, "human_request")? {
        if req.body["requester"].as_str() == Some(persona)
            && matches!(req.body["state"].as_str(), Some("open" | "in_progress"))
        {
            blockers.push(json!({
                "kind": "open_human_request",
                "work": req.body["work"],
                "human_request": req.reference.handle(),
                "state": req.body["state"],
                "reason": "open human request requires completion, resolution, or withdrawal before retirement",
            }));
        }
    }
    {
        let mut task_stmt = db.prepare_cached(
            "SELECT task_id, work, surface, status FROM delegated_tasks
             WHERE actor = ?1 AND status IN ('queued', 'running', 'waiting_consultation')
             ORDER BY created",
        )?;
        for row in task_stmt.query_map(params![persona], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })? {
            let (task_id, work, surface, status) = row?;
            blockers.push(json!({
                "kind": "active_workcell",
                "work": work,
                "task_id": task_id,
                "surface": surface,
                "state": status,
                "reason": "active delegated workcell task requires completion or cancellation before retirement",
            }));
        }
    }
    {
        let mut consult_stmt = db.prepare_cached(
            "SELECT consultation_id, task_id, work, status FROM delegated_consultations
             WHERE target_actor = ?1 AND status = 'pending'
             ORDER BY created",
        )?;
        for row in consult_stmt.query_map(params![persona], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })? {
            let (consultation_id, task_id, work, status) = row?;
            blockers.push(json!({
                "kind": "open_consultation",
                "work": work,
                "consultation_id": consultation_id,
                "task_id": task_id,
                "state": status,
                "reason": "open delegated consultation requires an answer or expiration before retirement",
            }));
        }
    }
    Ok((blockers, participated_works))
}

/// Permanently retire a persona once all active participations, unfinished owned
/// outcomes, unsettled effects, in-flight invocations, active workcells, and
/// open consultations are resolved.
/// Preserves the persona's immutable history and character packages.
pub(super) fn retire_persona(
    db: &Connection,
    persona_id: &str,
    operator: &str,
    reason: &str,
    expected: Option<&str>,
) -> Result<Value> {
    if operator.trim().is_empty() {
        return Err(failure("An operator name is required for attribution."));
    }
    if reason.trim().is_empty() {
        return Err(failure("Give an attributed reason to retire this persona."));
    }
    let active = store::required(db, "persona", persona_id)?;
    if expected.is_some_and(|r| r != active.reference.handle()) {
        return Err(failure(
            "This persona revision has changed. Inspect its current state before retiring.",
        ));
    }
    let mut person: Persona = serde_json::from_value(active.body)?;
    if person.lifecycle == "retired" {
        return Err(failure(format!("Persona {persona_id} is already retired.")));
    }
    let (blockers, participated_works) = retirement_blockers(db, persona_id)?;
    if !blockers.is_empty() {
        let summary: Vec<String> = blockers
            .iter()
            .map(|b| {
                format!(
                    "{} on {}: {}",
                    b["kind"].as_str().unwrap_or("blocker"),
                    b["work"].as_str().unwrap_or("unknown"),
                    b["reason"].as_str().unwrap_or("unresolved")
                )
            })
            .collect();
        return Err(failure(format!(
            "Cannot retire persona {persona_id} with {} unresolved blocker(s): {}",
            blockers.len(),
            summary.join("; ")
        )));
    }
    let prior_lifecycle = person.lifecycle.clone();
    person.lifecycle = "retired".into();
    let next = store::write(
        db,
        "persona",
        persona_id,
        active.reference.revision,
        &person,
        None,
    )?;
    let record_body = json!({
        "persona": persona_id,
        "operator": operator,
        "reason": reason,
        "prior_lifecycle": prior_lifecycle,
        "lifecycle": "retired",
        "prior_persona": active.reference.handle(),
        "persona_reference": next.handle(),
        "character_epoch": person.epoch,
        "character_package": person.model,
        "inference_started": false,
        "retention_scope": "immutable_sqlite_history_retained",
        "local_only_not_deleted": true,
    });
    let receipt = store::write(db, "persona_retirement", &id("retirement")?, 0, &record_body, None)?;
    let mut emitted_event = false;
    for work in participated_works {
        store::event(db, &work, operator, persona_id, "persona_retired", &record_body, None)?;
        emitted_event = true;
    }
    if !emitted_event {
        store::event(db, "", operator, persona_id, "persona_retired", &record_body, None)?;
    }
    let mut result = record_body;
    result["record"] = json!(receipt.handle());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_participation(work: &str, persona: &str, continuation: Continuation) -> Participation {
        Participation {
            persona: persona.to_owned(),
            work: work.to_owned(),
            accepted: true,
            declined: false,
            departure: None,
            closed_by_activity: None,
            continuation,
            peer_request_cursors: BTreeMap::new(),
            peer_publication_bases: BTreeMap::new(),
            pending_resume: None,
            cursor: 0,
            turn: 1,
            context: Vec::new(),
            tools: Vec::new(),
            last_judgment: None,
            last_evaluation: None,
            appraisal_use: None,
        }
    }

    fn test_snapshot(work: &str, actor: &str, invocation: &str, supplied: Vec<String>) -> Snapshot {
        Snapshot {
            contract_object: "object:contract".to_owned(),
            invocation: invocation.to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: work.to_owned(),
            actor: actor.to_owned(),
            epoch: 1,
            model: Some("model-1".to_owned()),
            cursor: 0,
            observation_through: 0,
            work_delivery_head: None,
            data: json!({"work": {"reference": format!("work:{work}@1")}}),
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: supplied,
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        }
    }

    #[test]
    fn assume_takes_over_follow_through_gap_preserves_author_and_closes_stale_handoff() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let alice_part = test_participation(
            "w1",
            "alice",
            Continuation::Stop {
                reason: "done for now".to_owned(),
            },
        );
        let bob_part = test_participation(
            "w1",
            "bob",
            Continuation::Ready {
                purpose: "continuing".to_owned(),
            },
        );
        store::write(db, "participation", "w1/alice", 0, &alice_part, Some("inv-a1"))
            .expect("alice part");
        store::write(db, "participation", "w1/bob", 0, &bob_part, Some("inv-b1"))
            .expect("bob part");

        store::write(
            db,
            "outcome",
            "out-1",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "description": "finish integration",
                "state": "open",
                "remaining": ["verify"],
                "artifacts": []
            }),
            Some("inv-a1"),
        )
        .expect("outcome 1");
        store::write(
            db,
            "handoff",
            "offer-1",
            0,
            &json!({
                "work": "w1",
                "brief": "work:w1@1",
                "state": "offered",
                "outcome": "outcome:out-1@1",
                "outcome_id": "out-1",
                "from": "alice",
                "to": "carol",
                "reason": "please take"
            }),
            Some("inv-a1"),
        )
        .expect("offer 1");
        store::write(
            db,
            "handoff",
            "offer-other",
            0,
            &json!({
                "work": "w1",
                "brief": "work:w1@1",
                "state": "offered",
                "outcome": "outcome:out-2@1",
                "outcome_id": "out-2",
                "from": "alice",
                "to": "carol",
                "reason": "other outcome"
            }),
            Some("inv-a1"),
        )
        .expect("offer other");

        let snap = test_snapshot("w1", "bob", "inv-b2", vec!["outcome:out-1@1".to_owned()]);
        let receipt = assume(
            db,
            &snap,
            &bob_part,
            TakeResponsibility {
                outcome: "outcome:out-1@1".to_owned(),
                reason: "alice stopped with unfinished work".to_owned(),
            },
        )
        .expect("assume follow_through_gap");

        let proof = receipt["reference"].as_str().expect("proof ref");
        assert_eq!(receipt["outcome"], json!("outcome:out-1@2"));
        assert_eq!(receipt["responsible"], json!("bob"));
        assert_eq!(receipt["previous_owner"], json!("alice"));
        assert_eq!(receipt["gap_state"], json!("follow_through_gap"));

        let updated = store::required(db, "outcome", "out-1").expect("updated outcome");
        assert_eq!(updated.reference.revision, 2);
        assert_eq!(updated.body["owner"], json!("bob"));
        assert_eq!(updated.body["original_author"], json!("alice"));
        assert_eq!(updated.body["accepted_responsibility"], json!(proof));

        let acceptance = store::exact(db, proof).expect("acceptance record");
        assert_eq!(acceptance.body["unowned_outcome"], json!("outcome:out-1@1"));
        assert!(acceptance.body["release"].is_null());
        assert_eq!(acceptance.body["previous_owner"], json!("alice"));
        assert_eq!(acceptance.body["gap_state"], json!("follow_through_gap"));

        let closed_offer = store::required(db, "handoff", "offer-1").expect("closed offer");
        assert_eq!(closed_offer.reference.revision, 2);
        assert_eq!(closed_offer.body["state"], json!("closed_on_assumption"));
        assert_eq!(closed_offer.body["responsibility_acceptance"], json!(proof));

        let untouched_offer =
            store::required(db, "handoff", "offer-other").expect("untouched offer");
        assert_eq!(untouched_offer.reference.revision, 1);
        assert_eq!(untouched_offer.body["state"], json!("offered"));
    }

    #[test]
    fn assume_rejects_active_owner_self_owner_and_inflight_decision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let alice_waiting = test_participation(
            "w1",
            "alice",
            Continuation::Wait {
                reason: "waiting".to_owned(),
                wake_at_unix: None,
                on_events: vec!["peer_message".to_owned()],
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            },
        );
        let bob_part = test_participation(
            "w1",
            "bob",
            Continuation::Ready {
                purpose: "working".to_owned(),
            },
        );
        store::write(db, "participation", "w1/alice", 0, &alice_waiting, Some("inv-a1"))
            .expect("alice waiting");
        store::write(db, "participation", "w1/bob", 0, &bob_part, Some("inv-b1"))
            .expect("bob ready");
        store::write(
            db,
            "outcome",
            "out-1",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "description": "active slice",
                "state": "open",
                "remaining": ["step 1"]
            }),
            Some("inv-a1"),
        )
        .expect("outcome");

        let bob_snap = test_snapshot("w1", "bob", "inv-b2", vec!["outcome:out-1@1".to_owned()]);
        assert!(
            assume(
                db,
                &bob_snap,
                &bob_part,
                TakeResponsibility {
                    outcome: "outcome:out-1@1".to_owned(),
                    reason: "try taking active outcome".to_owned(),
                },
            )
            .is_err(),
            "waiting_owner outcome must not be assumable"
        );

        // Transition alice to Stop (follow_through_gap), but place an in-flight decision for alice.
        let alice_stopped = test_participation(
            "w1",
            "alice",
            Continuation::Stop {
                reason: "stopped".to_owned(),
            },
        );
        store::write(db, "participation", "w1/alice", 1, &alice_stopped, Some("inv-a2"))
            .expect("alice stopped");
        let snap_digest = store::put(db, &json!({"work": "w1"})).expect("snap digest");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-a-live','w1','alice','dispatched',?1,1,1)",
            params![snap_digest],
        )
        .expect("inflight inv");

        assert!(
            assume(
                db,
                &bob_snap,
                &bob_part,
                TakeResponsibility {
                    outcome: "outcome:out-1@1".to_owned(),
                    reason: "alice still running".to_owned(),
                },
            )
            .is_err(),
            "follow_through_gap with in-flight decision must not be assumable"
        );

        // Owner cannot assume their own outcome even if follow_through_gap.
        let alice_snap =
            test_snapshot("w1", "alice", "inv-a3", vec!["outcome:out-1@1".to_owned()]);
        assert!(
            assume(
                db,
                &alice_snap,
                &alice_stopped,
                TakeResponsibility {
                    outcome: "outcome:out-1@1".to_owned(),
                    reason: "self assume".to_owned(),
                },
            )
            .is_err(),
            "owner cannot assume their own outcome"
        );
    }

    #[test]
    fn assume_chained_follow_through_gap_does_not_copy_stale_departure_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let bob_ready = test_participation(
            "w1",
            "bob",
            Continuation::Ready {
                purpose: "continuing".to_owned(),
            },
        );
        let carol_ready = test_participation(
            "w1",
            "carol",
            Continuation::Ready {
                purpose: "continuing".to_owned(),
            },
        );
        store::write(db, "participation", "w1/bob", 0, &bob_ready, Some("inv-b1"))
            .expect("bob ready");
        store::write(db, "participation", "w1/carol", 0, &carol_ready, Some("inv-c1"))
            .expect("carol ready");

        // Outcome released by Alice's departure (unowned).
        store::write(
            db,
            "outcome",
            "out-1",
            0,
            &json!({
                "work": "w1",
                "owner": null,
                "original_author": "alice",
                "description": "finish integration",
                "state": "open",
                "remaining": ["verify"],
                "artifacts": [],
                "released_by_departure": "departure:call-a1@1"
            }),
            Some("inv-a1"),
        )
        .expect("released outcome");

        // Step 1: Bob assumes the unowned outcome from Alice's departure.
        let bob_snap = test_snapshot("w1", "bob", "inv-b2", vec!["outcome:out-1@1".to_owned()]);
        let bob_receipt = assume(
            db,
            &bob_snap,
            &bob_ready,
            TakeResponsibility {
                outcome: "outcome:out-1@1".to_owned(),
                reason: "taking over after alice departed".to_owned(),
            },
        )
        .expect("bob assumes departed outcome");
        let bob_proof = bob_receipt["reference"].as_str().expect("bob proof");
        let bob_acceptance = store::exact(db, bob_proof).expect("bob acceptance");
        assert_eq!(bob_acceptance.body["release"], json!("departure:call-a1@1"));
        assert!(bob_acceptance.body.get("gap_state").is_none());

        // Step 2: Bob later stops without finishing, leaving a follow_through_gap.
        let bob_stopped = test_participation(
            "w1",
            "bob",
            Continuation::Stop {
                reason: "done for now".to_owned(),
            },
        );
        store::write(db, "participation", "w1/bob", 1, &bob_stopped, Some("inv-b3"))
            .expect("bob stopped");

        // Step 3: Carol assumes the follow_through_gap outcome from Bob.
        let carol_snap =
            test_snapshot("w1", "carol", "inv-c2", vec!["outcome:out-1@2".to_owned()]);
        let carol_receipt = assume(
            db,
            &carol_snap,
            &carol_ready,
            TakeResponsibility {
                outcome: "outcome:out-1@2".to_owned(),
                reason: "bob stopped with unfinished work".to_owned(),
            },
        )
        .expect("carol assumes follow_through_gap outcome");
        let carol_proof = carol_receipt["reference"].as_str().expect("carol proof");
        assert_eq!(carol_receipt["outcome"], json!("outcome:out-1@3"));
        assert_eq!(carol_receipt["responsible"], json!("carol"));
        assert_eq!(carol_receipt["previous_owner"], json!("bob"));
        assert_eq!(carol_receipt["gap_state"], json!("follow_through_gap"));

        let carol_acceptance = store::exact(db, carol_proof).expect("carol acceptance");
        assert!(
            carol_acceptance.body["release"].is_null(),
            "follow_through_gap takeover must not copy stale prior departure/dissolution release handle"
        );
        assert_eq!(carol_acceptance.body["previous_owner"], json!("bob"));
        assert_eq!(carol_acceptance.body["gap_state"], json!("follow_through_gap"));

        let updated = store::required(db, "outcome", "out-1").expect("updated outcome");
        assert_eq!(updated.reference.revision, 3);
        assert_eq!(updated.body["owner"], json!("carol"));
        assert_eq!(updated.body["original_author"], json!("alice"));
    }

    #[test]
    fn retire_persona_blocks_on_active_workcells_and_open_consultations() {
        let make_persona = |id: &str, label: &str| Persona {
            id: id.to_owned(),
            label: label.to_owned(),
            seed: "seed".to_owned(),
            seed_author: "operator".to_owned(),
            origin: crate::neural::protocol::PersonaOrigin::FreshSeed,
            model: None,
            epoch: 0,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings {
                mode: crate::provider::AccessMode::AnthropicApiKey,
                model: "claude-sonnet-4-5".to_owned(),
                effort: "default".to_owned(),
                max_output_tokens: Some(8192),
                endpoint_url: None,
                custom_headers: Default::default(),
                acp_agent: None,
                credentials: crate::provider::CredentialReference::ApiKey {
                    key_env: crate::provider::SecretReference {
                        env: "TEST_API_KEY".to_owned(),
                    },
                    account_env: crate::provider::SecretReference {
                        env: "TEST_API_KEY".to_owned(),
                    },
                },
                evidence: crate::provider::CapabilityEvidence {
                    mode: crate::provider::AccessMode::AnthropicApiKey,
                    model: "claude-sonnet-4-5".to_owned(),
                    efforts: Default::default(),
                    account_env: crate::provider::AccountBindingReference::Environment(
                        crate::provider::SecretReference {
                            env: "TEST_API_KEY".to_owned(),
                        },
                    ),
                    account_sha256: "a".repeat(64),
                    transport_profile: crate::provider::AccessMode::AnthropicApiKey
                        .profile()
                        .to_owned(),
                    catalog_evidence_sha256: None,
                    structured_output_evidence_sha256: None,
                },
            },
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            store::write(tx, "persona", "alice", 0, &make_persona("alice", "Alice"), None)?;
            store::write(tx, "persona", "bob", 0, &make_persona("bob", "Bob"), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let snap_digest = store::put(db, &json!({"work": "w1"})).expect("snap");
        let brief_digest = store::put(db, &json!({"brief": "run task"})).expect("brief");
        let question_digest = store::put(db, &json!({"question": "check?"})).expect("question");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-a1','w1','alice','accepted',?1,1,1)",
            params![snap_digest],
        )
        .expect("inv");
        db.execute(
            "INSERT INTO delegated_tasks(task_id,work,actor,invocation,outbox_id,surface,status,brief_digest,result_digest,lease_token_hash,lease_expires_at,pid,proc_start_ticks,revision,created,updated)
             VALUES('wc-1','w1','alice','inv-a1',NULL,'antigravity','running',?1,NULL,'hash',9999999999,NULL,NULL,1,10,10)",
            params![brief_digest],
        )
        .expect("insert delegated_task");
        db.execute(
            "INSERT INTO delegated_consultations(consultation_id,task_id,work,target_actor,question_digest,question_event_seq,answer_digest,answer_invocation,status,created,answered_at,expires_at)
             VALUES('cons-1','wc-1','w1','bob',?1,NULL,NULL,NULL,'pending',11,NULL,9999999999)",
            params![question_digest],
        )
        .expect("insert delegated_consultation");

        // Alice is blocked by her active delegated workcell task.
        let (alice_blockers, _) = retirement_blockers(db, "alice").expect("alice blockers");
        assert!(
            alice_blockers.iter().any(|b| b["kind"] == "active_workcell" && b["task_id"] == "wc-1"),
            "expected active_workcell blocker for alice, got: {alice_blockers:?}"
        );
        let alice_err = retire_persona(db, "alice", "operator", "retiring", None)
            .expect_err("retire_persona must reject persona with active workcell");
        assert!(alice_err.to_string().contains("active_workcell"));

        // Bob is blocked by his open pending consultation.
        let (bob_blockers, _) = retirement_blockers(db, "bob").expect("bob blockers");
        assert!(
            bob_blockers
                .iter()
                .any(|b| b["kind"] == "open_consultation" && b["consultation_id"] == "cons-1"),
            "expected open_consultation blocker for bob, got: {bob_blockers:?}"
        );
        let bob_err = retire_persona(db, "bob", "operator", "retiring", None)
            .expect_err("retire_persona must reject persona with pending consultation");
        assert!(bob_err.to_string().contains("open_consultation"));

        // Completing the workcell and answering the consultation clears both blockers.
        db.execute(
            "UPDATE delegated_tasks SET status='completed' WHERE task_id='wc-1'",
            [],
        )
        .expect("complete task");
        db.execute(
            "UPDATE delegated_consultations SET status='answered' WHERE consultation_id='cons-1'",
            [],
        )
        .expect("answer consultation");

        assert!(retire_persona(db, "alice", "operator", "all done", None).is_ok());
        assert!(retire_persona(db, "bob", "operator", "all done", None).is_ok());
    }
}
