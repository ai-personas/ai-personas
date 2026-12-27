//! Deliberate discovery across the work and social life of one continuing identity.
use super::{failure, store, tools::ExperienceQuery, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) mod action;
mod outcome_sources;
mod receiving;
pub(super) mod prior_checks;
pub(super) mod recall;

const EVENTS: &str = "SELECT 'event-' || e.seq AS id, e.work,e.actor,e.target,e.kind,e.digest,
                      e.invocation,e.created FROM events e";
pub(super) const VISIBLE: &str = "((e.actor=?1 AND e.invocation IS NOT NULL) OR e.target=?1 OR (e.target='*' AND EXISTS
    (SELECT 1 FROM events invitation WHERE invitation.work=e.work AND invitation.target=?1
     AND invitation.kind='invitation' AND invitation.seq<=e.seq)
    AND (e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
     OR EXISTS (SELECT 1 FROM events accepted JOIN objects accept_body ON accept_body.digest=accepted.digest
      WHERE accepted.work=e.work AND accepted.actor=?1 AND accepted.kind='invitation_response'
      AND accepted.seq<=e.seq
      AND json_valid(CAST(accept_body.bytes AS TEXT))
      AND json_type(CAST(accept_body.bytes AS TEXT),'$.accept')='true'
      AND NOT EXISTS (SELECT 1 FROM events ended WHERE ended.work=e.work AND ended.actor=?1
       AND ended.kind IN ('participation_left','invitation_response')
       AND ended.seq>accepted.seq AND ended.seq<=e.seq)
      AND NOT EXISTS (SELECT 1 FROM events ended WHERE ended.work=e.work AND ended.target=?1
       AND ended.kind IN ('invitation','persona_retired')
       AND ended.seq>accepted.seq AND ended.seq<=e.seq)
      AND NOT EXISTS (SELECT 1 FROM events ended WHERE ended.work=e.work AND ended.kind='activity_dissolved'
       AND ended.seq>accepted.seq AND ended.seq<=e.seq))))
  OR (e.target='user' AND e.kind IN ('reply','message') AND e.invocation IS NOT NULL AND EXISTS
    (SELECT 1 FROM events inv WHERE inv.work=e.work AND inv.target=?1 AND inv.kind='invitation'))
  OR (e.target='*' AND e.kind IN ('invitation_response','participation_left') AND EXISTS
    (SELECT 1 FROM events notice JOIN objects body ON body.digest=notice.digest
     WHERE notice.target=?1 AND notice.actor=e.actor AND notice.invocation=e.invocation
     AND notice.kind IN ('request_joined','request_declined','request_left')
     AND json_valid(CAST(body.bytes AS TEXT))
     AND json_extract(CAST(body.bytes AS TEXT),'$.source')='experience:event-'||e.seq||'@1')))";
const DECISIONS: &str =
    "SELECT i.id,i.work,i.actor,i.actor,'accepted_decision',i.response,i.id,i.created
    FROM invocations i WHERE i.state='accepted'";

struct Experience {
    id: String,
    work: String,
    actor: String,
    target: String,
    kind: String,
    digest: String,
    invocation: Option<String>,
    created: i64,
}
impl Experience {
    fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            work: row.get(1)?,
            actor: row.get(2)?,
            target: row.get(3)?,
            kind: row.get(4)?,
            digest: row.get(5)?,
            invocation: row.get(6)?,
            created: row.get(7)?,
        })
    }
    fn classify(&self, viewer: Option<&str>, body: Option<&Value>) -> (&'static str, &'static str) {
        let is_own = match viewer {
            Some(v) => self.actor == v && self.invocation.is_some(),
            None => self.invocation.is_some() && self.actor == self.target,
        };
        let is_runtime = self.actor == "runtime";
        let default_origin = if is_own {
            "firsthand"
        } else if is_runtime {
            "system_receipt"
        } else {
            "received_testimony"
        };
        if body.is_some_and(|b| {
            b["imported"] == true || b["origin"].as_str() == Some("import")
        }) {
            return ("import", default_origin);
        }
        match self.kind.as_str() {
            "tool_result" => {
                let origin = if is_own { "firsthand" } else { "system_receipt" };
                let source = match body.and_then(|b| b["tool"].as_str()) {
                    Some("asset.import") => "import",
                    Some("persona.assess" | "asset.compare_zips") => "comparison",
                    Some(
                        "development.update"
                        | "development.close"
                        | "relationship.record"
                        | "relationship.retire",
                    ) => "interpretation",
                    _ => "observed_outcome",
                };
                (source, origin)
            }
            "delivery_check" => (
                "observed_outcome",
                if is_own {
                    "firsthand"
                } else {
                    "received_testimony"
                },
            ),
            "operator_render" => ("observed_outcome", "system_receipt"),
            "accepted_decision" => ("interpretation", "firsthand"),
            "development"
            | "development_updated"
            | "development_closed"
            | "relationship"
            | "relationship_recorded"
            | "relationship_retired"
            | "appraisal_selected"
            | "character_initialized"
            | "character_updated" => ("interpretation", default_origin),
            "assessment"
            | "character_assessment"
            | "isolated_character_assessment"
            | "comparison" => ("comparison", default_origin),
            "import" | "imported" | "asset_imported" | "file_imported" => {
                ("import", default_origin)
            }
            "decision_rejected"
            | "provider_failure"
            | "inference_recovery_scheduled"
            | "context_recovery_scheduled"
            | "output_recovery_scheduled"
            | "character_input_unverified"
            | "recovered_invocation"
            | "runner_failure"
            | "control_changed"
            | "activity_dissolved"
            | "activity_reopened"
            | "activity_execution_ended"
            | "uncertain_effect"
            | "uncertain_reconciled"
            | "persona_retired"
            | "configuration_changed"
            | "workspace_connection_changed" => ("observed_outcome", "system_receipt"),
            "message"
            | "reply"
            | "user_message"
            | "package_review"
            | "asset_feedback"
            | "contribution_proposal"
            | "request_reply"
            | "requester_message"
            | "requester_review"
            | "agreement_proposed"
            | "agreement_response"
            | "commitment_changed"
            | "outcome_changed"
            | "delivery"
            | "request_delivery"
            | "handoff_offered"
            | "handoff_resolved"
            | "user_acceptance"
            | "requirements_amended"
            | "human_request"
            | "human_request_progress"
            | "responsibility_accepted"
            | "invitation"
            | "invitation_response"
            | "participation_left"
            | "request_joined"
            | "request_declined"
            | "request_left"
            | "explicit_resume" => ("claim", default_origin),
            "model_changed" => ("interpretation", default_origin),
            other => {
                if other.contains("import") {
                    ("import", default_origin)
                } else if other.contains("assessment") || other.contains("comparison") {
                    ("comparison", default_origin)
                } else if other.contains("development") || other.contains("relationship") {
                    ("interpretation", default_origin)
                } else if is_runtime {
                    ("observed_outcome", "system_receipt")
                } else {
                    ("claim", default_origin)
                }
            }
        }
    }
    fn metadata_for(&self, viewer: Option<&str>, body: Option<&Value>) -> Value {
        let (epistemic_source, testimony_origin) = self.classify(viewer, body);
        json!({"reference":format!("experience:{}@1",self.id),"work":self.work,"actor":self.actor,
               "target":self.target,"kind":self.kind,"invocation":self.invocation,"time":self.created,
               "source":format!("object:{}",self.digest),
               "epistemic_source":epistemic_source,"testimony_origin":testimony_origin})
    }
    fn metadata(&self) -> Value {
        self.metadata_for(None, None)
    }
}

pub(super) fn search(db: &Connection, actor: &str, query: &ExperienceQuery) -> Result<Value> {
    if query.considered { return recall::search(db, actor, query); }
    let sql = format!(
        "SELECT * FROM (
            {EVENTS} WHERE {VISIBLE}
              AND (?2 IS NULL OR e.work=?2)
              AND (?3 IS NULL OR e.actor=?3)
              AND (?4 IS NULL OR e.kind=?4)
            UNION ALL
            {DECISIONS} AND i.actor=?1
              AND (?2 IS NULL OR i.work=?2)
              AND (?3 IS NULL OR i.actor=?3)
              AND (?4 IS NULL OR ?4='accepted_decision')
        ) ORDER BY 8 DESC,1"
    );
    let regex = query.expression()?;
    let literal = query.query.to_lowercase();
    let mut statement = db.prepare_cached(&sql)?;
    let mut count = 0;
    let mut scanned_bytes: u64 = 0;
    let mut items = Vec::new();
    for row in statement.query_map(params![actor, query.work, query.author, query.kind], Experience::row)? {
        let experience = row?;
        let body: Value = store::object(db, &experience.digest)?;
        let metadata = experience.metadata_for(Some(actor), Some(&body));
        let searchable = format!("{metadata} {body}");
        scanned_bytes = scanned_bytes.saturating_add(searchable.len() as u64);
        let matched = match &regex {
            Some(expression) => expression.is_match(&searchable),
            None => searchable.to_lowercase().contains(&literal),
        };
        if matched {
            if count >= query.offset && items.len() < query.page_size {
                items.push(metadata);
            }
            count += 1;
        }
    }
    Ok(
        json!({"items":items,"total":count,"offset":query.offset,"body_supplied":false,"scanned_bytes":scanned_bytes,
        "scope":"Your accepted decisions and authored or received events across your participations"}),
    )
}

fn lookup(db: &Connection, actor: Option<&str>, reference: &str) -> Result<Option<Experience>> {
    let id = reference
        .strip_prefix("experience:")
        .and_then(|r| r.strip_suffix("@1"))
        .ok_or_else(|| failure("Use an exact experience reference from discovery or your inbox"))?;
    let item = if let Some(sequence) = id.strip_prefix("event-") {
        let sql = format!("{EVENTS} WHERE e.seq=?2 AND (?1 IS NULL OR {VISIBLE})");
        let mut stmt = db.prepare_cached(&sql)?;
        stmt.query_row(
            params![actor, sequence.parse::<i64>()?],
            Experience::row,
        )
        .optional()?
    } else {
        let sql = format!("{DECISIONS} AND i.id=?2 AND (?1 IS NULL OR i.actor=?1)");
        let mut stmt = db.prepare_cached(&sql)?;
        stmt.query_row(params![actor, id], Experience::row).optional()?
    };
    if item.as_ref().is_some_and(|item| item.id != id) {
        return Err(failure("Noncanonical experience identity"));
    }
    Ok(item)
}

/// Lightweight indexed existence and visibility check for an `experience:*@1` handle
/// without loading bodies, running `character::verified_supply`, or scanning `responses_to_call`.
#[allow(dead_code)]
pub(super) fn exists(db: &Connection, actor: Option<&str>, reference: &str) -> Result<bool> {
    let Some(id) = reference
        .strip_prefix("experience:")
        .and_then(|r| r.strip_suffix("@1"))
    else {
        return Ok(false);
    };
    if let Some(sequence) = id.strip_prefix("event-") {
        let Ok(seq) = sequence.parse::<i64>() else {
            return Ok(false);
        };
        if format!("event-{seq}") != id {
            return Ok(false);
        }
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM events e WHERE e.seq=?2 AND (?1 IS NULL OR {VISIBLE}))"
        );
        let mut stmt = db.prepare_cached(&sql)?;
        Ok(stmt.query_row(params![actor, seq], |r| r.get(0))?)
    } else {
        let mut stmt = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM invocations i WHERE i.state='accepted' AND i.id=?2 AND (?1 IS NULL OR i.actor=?1))",
        )?;
        Ok(stmt.query_row(params![actor, id], |r| r.get(0))?)
    }
}

fn locate(db: &Connection, actor: Option<&str>, reference: &str) -> Result<Experience> {
    // Missing and inaccessible records must remain indistinguishable.
    lookup(db, actor, reference)?.ok_or_else(|| failure(format!(
        "Experience {reference} is unavailable in this read scope. Use experience.search or history.search to discover an accessible handle, or ask a peer to share the relevant evidence."
    )))
}

/// Only classify experience addresses actually attached to the message. Use
/// the recipient's ordinary discovery scope, never open the linked bodies.
/// Other resource kinds (including explicitly shared notes) have their own rules.
pub(super) fn linked_history(
    db: &Connection,
    recipient: &str,
    body: &Value,
) -> Result<Option<Value>> {
    let mut links = serde_json::Map::new();
    for r in body["references"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|r| r.starts_with("experience:"))
    {
        if !links.contains_key(r) {
            let visible = lookup(db, Some(recipient), r)?.is_some();
            links.insert(r.into(), json!(if visible { "in_history" } else { "unavailable" }));
        }
    }
    Ok((!links.is_empty()).then_some(Value::Object(links)))
}

pub(super) fn incoming_links(db: &Connection, reader: &str, event: &Value) -> Result<Option<Value>> {
    let addressed = event["target"] == reader || (event["target"] == "*" && event["kind"] == "message");
    if addressed
        && event["actor"] != reader
        && event["invocation"].is_string()
        && matches!(event["kind"].as_str(), Some("message" | "request_reply" | "requester_message" | "requester_review"))
    {
        return linked_history(db, reader, &event["body"]);
    }
    Ok(None)
}

pub(super) fn metadata(db: &Connection, actor: Option<&str>, reference: &str) -> Result<Value> {
    let item = locate(db, actor, reference)?;
    let body = (item.kind == "tool_result")
        .then(|| store::object::<Value>(db, &item.digest))
        .transpose()?;
    Ok(item.metadata_for(actor, body.as_ref()))
}

fn reply_recipient<'a>(exchange: &'a Experience, actor: &str) -> Option<&'a str> {
    let addressed = exchange.target == actor;
    match exchange.kind.as_str() {
        "user_message" | "user_acceptance" | "requirements_amended" | "explicit_resume" | "human_request_progress" if addressed || exchange.target == "*" => Some("user"),
        "invitation" if addressed && exchange.invocation.is_none() => Some("user"),
        "message" if (addressed || exchange.target == "*") && exchange.actor != actor && exchange.invocation.is_some() => Some(&exchange.actor),
        "request_reply" | "request_delivery" | "requester_message" | "requester_review" | "request_joined" | "request_declined" | "request_left"
            if addressed && exchange.invocation.is_some() => Some(&exchange.actor),
        "invitation" | "contribution_proposal" if addressed && exchange.actor != "user" && exchange.invocation.is_some() => Some(&exchange.actor),
        _ => None,
    }
}

/// Keep a reply address for the latest received exchange from each correspondent.
/// The event's text remains available through an exact read.
pub(super) fn reply_targets(db: &Connection, actor: &str, work: &str) -> Result<Vec<Value>> {
    reply_targets_since(db,actor,work,0)
}

pub(super) fn reply_targets_since(db: &Connection, actor: &str, work: &str, after:i64) -> Result<Vec<Value>> {
    let latest_own_user_reply_seq: i64 = {
        let mut stmt = db.prepare_cached(
            "SELECT COALESCE(MAX(seq), 0) FROM events
             WHERE work=?1 AND actor=?2 AND target='user' AND kind IN ('reply','message')",
        )?;
        stmt.query_row(params![work, actor], |r| r.get(0))?
    };
    let sql = format!("{EVENTS} WHERE {VISIBLE} AND e.work=?2 AND e.seq>?3 AND e.kind IN
        ('user_message','user_acceptance','requirements_amended','explicit_resume','human_request_progress','invitation','message','contribution_proposal','request_reply','request_delivery','requester_message','requester_review','request_joined','request_declined','request_left') ORDER BY e.seq DESC");
    let mut statement = db.prepare_cached(&sql)?;
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    for row in statement.query_map(params![actor, work,after], Experience::row)? {
        let exchange = row?;
        if let Some(recipient) = reply_recipient(&exchange, actor) {
            let route = if matches!(exchange.kind.as_str(),"request_reply"|"request_delivery") {
                let body:Value=store::object(db,&exchange.digest)?;
                format!("{}/{}",body["request"].as_str().unwrap_or(""),exchange.kind)
            } else { String::new() };
            if seen.insert((exchange.actor.clone(), recipient.to_owned(), route)) {
                let mut target = json!({"experience":format!("experience:{}@1",exchange.id),"author":exchange.actor,
                    "recipient_for_reply":recipient,"kind":exchange.kind,"received_at":exchange.created});
                if recipient == "user" {
                    let event_seq = exchange
                        .id
                        .strip_prefix("event-")
                        .and_then(|s| s.parse::<i64>().ok());
                    target["already_replied_by_you"] =
                        json!(event_seq.is_some_and(|seq| latest_own_user_reply_seq > seq));
                }
                if exchange.kind == "user_message" {
                    let body: Value = store::object(db, &exchange.digest)?;
                    if let Some(reference) = body.get("delivery") {
                        target["delivery"] = reference.clone();
                    }
                }
                targets.push(target);
            }
        }
    }
    Ok(targets)
}

/// A reply names an exchange the sender received and addresses its original
/// author. Named local human operators share the user-facing inbox.
pub(super) fn check_reply(
    db: &Connection,
    work: &str,
    sender: Option<&str>,
    to: &str,
    reference: &str,
) -> Result<()> {
    let original = locate(db, sender, reference)?;
    let reciprocal = match sender {
        None => {
            original.actor == to
                && original.target == "user"
                && matches!(original.kind.as_str(), "message" | "reply")
        }
        Some(actor) => reply_recipient(&original, actor) == Some(to),
    };
    if original.work != work || !reciprocal {
        const BASE_ERROR: &str =
            "Reply to an exchange you received from this recipient in the same activity";
        if original.work == work {
            if let Some(actor) = sender {
                match reply_recipient(&original, actor) {
                    Some(peer) if peer != "user" => {
                        if to == "user" {
                            return Err(failure(format!(
                                "{BASE_ERROR} ({reference} was authored by peer persona {peer:?}, not \"user\"; use peer.message(to: {peer:?}, reply_to: {reference:?}) to reply to peers, and reserve top-level reply + reply_to for the user's exchange or set reply_to: null)."
                            )));
                        }
                        return Err(failure(format!(
                            "{BASE_ERROR} ({reference} was authored by peer persona {peer:?}, not {to:?}; use peer.message(to: {peer:?}, reply_to: {reference:?}) to reply to {peer:?}, or omit reply_to when messaging {to:?})."
                        )));
                    }
                    Some("user") => {
                        return Err(failure(format!(
                            "{BASE_ERROR} ({reference} is a user exchange, not from {to:?}; reserve top-level reply + reply_to for the user's exchange, and use peer.message without that reply_to when messaging peers)."
                        )));
                    }
                    None if original.invocation.is_some()
                        && original.actor != actor
                        && original.actor != "user"
                        && original.actor != to =>
                    {
                        return Err(failure(format!(
                            "{BASE_ERROR} ({reference} was authored by peer persona {:?}, not {to:?}; use peer.message to reply to peers, and reserve top-level reply + reply_to for the user's exchange or set reply_to: null).",
                            original.actor
                        )));
                    }
                    _ => {}
                }
            }
        }
        return Err(failure(BASE_ERROR));
    }
    Ok(())
}

fn event_sequence(id: &str) -> Result<i64> {
    id.strip_prefix("event-")
        .ok_or_else(|| failure(format!("Expected event experience id, got {id:?}")))?
        .parse::<i64>()
        .map_err(|_| failure(format!("Invalid event sequence in experience id {id:?}")))
}

/// Link addressed replies, exact delivery reviews and published feedback on
/// an authored or delivered asset. A general later message has no such link.
pub(super) fn responses_to_call(
    db: &Connection,
    actor: &str,
    work: &str,
    call: &str,
) -> Result<Vec<Value>> {
    // Build the small set of addresses produced by this call once, not by
    // rescanning the activity's events for each possible reply.
    let sql = format!("{EVENTS} JOIN objects b ON b.digest=e.digest
        WHERE {VISIBLE} AND e.work=?2 AND (e.actor<>?1 OR e.invocation IS NULL) AND (
          (e.kind IN ('message','reply','user_message','request_reply','requester_message','requester_review') AND
            CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.reply_to') END IN (SELECT 'experience:event-'||parent.seq||'@1'
            FROM events parent WHERE parent.work=?2 AND parent.invocation=?3 AND (parent.kind<>'human_request'
            OR (e.kind='user_message' AND e.invocation IS NULL AND CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_type(CAST(b.bytes AS TEXT),'$.human_request') END='text'))))
          OR (e.kind='user_message' AND e.invocation IS NULL AND e.target=?1 AND EXISTS (
            SELECT 1 FROM versions v WHERE v.kind='delivery' AND v.invocation=?3
            AND 'delivery:'||v.id||'@'||v.revision=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.delivery') END))
          OR (e.kind='user_acceptance' AND EXISTS (
            SELECT 1 FROM versions v WHERE v.kind='delivery' AND v.invocation=?3
            AND 'delivery:'||v.id||'@'||v.revision=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.decision.delivery') END)))
        ORDER BY e.seq");
    let mut statement = db.prepare_cached(&sql)?;
    let mut replies = Vec::new();
    for row in statement.query_map(params![actor, work, call], Experience::row)? {
        let e = row?;
        let body: Value = store::object(db, &e.digest)?;
        if e.kind == "user_message" && e.invocation.is_none() && body["human_request"].is_string() {
            let experience = format!("experience:{}@1", e.id);
            if let Ok((source, action)) = super::human_requests::report_source(db, actor, work, &experience, &body) {
                if source == call {
                    replies.push(json!({"experience":experience,"sequence":event_sequence(&e.id)?,"author":e.actor,"kind":e.kind,
                        "relation":"outside_report","target":action["publication"],"request":action["request"],"response_base":action["response_base"],"reported_request":action["reported_request"],"operator_action":action["operator_action"]}));
                }
            }
            continue;
        }
        let package = if e.kind=="user_message" && e.invocation.is_none() {
            body["delivery"].as_str().map(|r| super::delivery_feedback::issued(db,r)).transpose()?
        } else { None };
        let seq = event_sequence(&e.id)?;
        let (relation, target) = if let Some(issue)=package.filter(|d| d.invocation == call) {
            issue.check_message(&body,work,actor,seq)?;
            ("delivery_feedback",&body["delivery"])
        } else if e.kind == "user_acceptance" {
            ("delivery_review", &body["decision"]["delivery"])
        } else if e.kind == "requester_review" {
            ("requester_review", &body["review"]["delivery"])
        } else {
            ("direct_reply", &body["reply_to"])
        };
        replies.push(json!({"experience":e.metadata()["reference"],"sequence":seq,"author":e.actor,"kind":e.kind,
            "relation":relation,"target":target}));
    }
    // Unlike a reply, the checker can also be the issuer exercising their own edition.
    let sql = format!("{EVENTS} JOIN objects b ON e.digest=b.digest WHERE e.kind='delivery_check'
        AND e.work=?1 AND e.target IN ('*', ?2) AND EXISTS (SELECT 1 FROM versions v WHERE v.kind='delivery'
        AND v.invocation=?3 AND 'delivery:'||v.id||'@'||v.revision=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.delivery') END)");
    let mut checks = db.prepare_cached(&sql)?;
    for row in checks.query_map(params![work,actor,call], Experience::row)? {
        let event = row?;
        let body: Value = store::object(db, &event.digest)?;
        let Ok(linked) = receiving::link(db, &event, &body) else { continue };
        if linked.call == call && linked.issuer == actor {
            replies.push(json!({"experience":event.metadata()["reference"],"sequence":event_sequence(&event.id)?,
                "author":event.actor,"kind":"delivery_check","relation":"receiving_check","target":linked.edition,
                "checking_work":body["checking_work"],"receipt":body["receipt"]}));
        }
    }
    // Multiple reviews or deliveries from one decision still name separate editions.
    // Locate candidate notices by review address. Operators publish without an
    // invocation; NULL is not an identity linking all operator findings together.
    let sql = format!("{EVENTS} JOIN objects n ON n.digest=e.digest WHERE {VISIBLE} AND e.work=?2
        AND e.kind='package_review' AND e.target IN ('*',?1) AND (e.invocation IS NULL OR e.actor<>?1)
        AND CASE WHEN json_valid(CAST(n.bytes AS TEXT)) THEN json_extract(CAST(n.bytes AS TEXT),'$.reference') END IN (
        SELECT 'package_review:'||v.id||'@'||v.revision FROM versions v JOIN objects r ON r.digest=v.digest
        WHERE v.kind='package_review' AND CASE WHEN json_valid(CAST(r.bytes AS TEXT)) THEN json_extract(CAST(r.bytes AS TEXT),'$.subject.delivery') END IN (
        SELECT 'delivery:'||d.id||'@'||d.revision FROM versions d WHERE d.kind='delivery' AND d.invocation=?3))");
    let mut reviews = db.prepare_cached(&sql)?;
    for row in reviews.query_map(params![actor, work, call], Experience::row)? {
        let e = row?;
        if let Ok(Some(link)) = finding_on_issue(db, actor, &e) {
            if link.edition.issue.invocation == call {
                replies.push(json!({"experience":e.metadata()["reference"],"sequence":event_sequence(&e.id)?,
                    "author":e.actor,"kind":e.kind,"relation":link.relation,"target":link.edition.issue.record.reference.handle(),"review":link.review}));
            }
        }
    }
    replies.extend(super::asset_feedback::responses(db, actor, call)?);
    replies.sort_by_key(|r|r["sequence"].as_i64());
    Ok(replies)
}

fn finding_notice(db: &Connection, event: &Experience) -> Result<super::package_review::FindingNotice> {
    let seq = event.id.strip_prefix("event-").ok_or_else(|| failure("Missing finding notice"))?.parse()?;
    super::package_review::FindingNotice::at(db, &event.work, seq, &event.digest)
}

struct FindingLink {
    edition: super::activity_sources::delivery::Edition,
    review: String,
    relation: &'static str,
}

fn finding_on_issue(
    db: &Connection,
    owner: &str,
    event: &Experience,
) -> Result<Option<FindingLink>> {
    if event.kind != "package_review"
        || !(event.target == "*" || event.target == owner)
        || (event.invocation.is_some() && event.actor == owner)
    {
        return Ok(None);
    }
    let notice = finding_notice(db, event)?;
    let relation = match notice.record.body["author_kind"].as_str() {
        Some("operator") => "operator_package_review",
        Some("persona") => "peer_package_review",
        _ => return Err(failure("Unknown finding author kind")),
    };
    let review = notice.record.reference.handle();
    Ok(notice.reviewed_issue(Some(owner), &event.work).map(|edition| FindingLink {
        edition,
        review,
        relation,
    }))
}

pub(super) fn read(db: &Connection, actor: Option<&str>, reference: &str) -> Result<Value> {
    let item = locate(db, actor, reference)?;
    let body: Value = store::object(db, &item.digest)?;
    let mut event = item.metadata_for(actor, Some(&body));
    let epistemic_source = event["epistemic_source"].clone();
    let testimony_origin = event["testimony_origin"].clone();
    event["body"] = body;
    let mut result = json!({
        "reference": reference,
        "epistemic_source": epistemic_source,
        "testimony_origin": testimony_origin,
    });
    if let Some(reader) = actor {
        if let Some(links) = incoming_links(db, reader, &event)? {
            result["linked_experience_scope"] = links;
        }
    }
    if item.kind == "tool_result" {
        if let Some(digest) = event["body"]["result"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
        {
            if let Ok(receipt) = store::object::<Value>(db, digest) {
                let mut retained_refs = serde_json::Map::new();
                let mut add_ref = |key: String, val: Option<&str>| {
                    if let Some(r) = val.filter(|s| s.starts_with("object:")) {
                        retained_refs.entry(key).or_insert_with(|| json!(r));
                    }
                };
                for scope in [Some(&receipt), receipt.get("result")].into_iter().flatten() {
                    add_ref("reference".to_owned(), scope["reference"].as_str());
                    add_ref("object".to_owned(), scope["object"].as_str());
                    add_ref("stdout".to_owned(), scope["stdout"]["object"].as_str());
                    add_ref("stderr".to_owned(), scope["stderr"]["object"].as_str());
                    add_ref(
                        "links_reference".to_owned(),
                        scope["links_reference"].as_str(),
                    );
                    add_ref(
                        "screenshot_reference".to_owned(),
                        scope["screenshot_reference"].as_str(),
                    );
                    if let Some(outputs) = scope["outputs"].as_object() {
                        for (name, out_val) in outputs {
                            add_ref(format!("outputs.{name}"), out_val["object"].as_str());
                        }
                    }
                }
                if !retained_refs.is_empty() {
                    let primary = [
                        "reference",
                        "object",
                        "stdout",
                        "stderr",
                        "screenshot_reference",
                        "links_reference",
                    ]
                    .iter()
                    .find_map(|k| retained_refs.get(*k).and_then(Value::as_str))
                    .or_else(|| retained_refs.values().next().and_then(Value::as_str))
                    .map(str::to_owned);
                    result["envelope_only"] = json!(true);
                    if let Some(body_ref) = primary {
                        result["retained_body_reference"] = json!(body_ref);
                    }
                    if let Some(links_ref) = retained_refs
                        .get("links_reference")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                    {
                        result["links_reference"] = json!(links_ref);
                    }
                    result["retained_body_references"] = Value::Object(retained_refs);
                    result["read_full_content_via"] = json!(
                        "Call asset.read on retained_body_reference or any entry in retained_body_references (not this experience:event-* envelope) to read the full content bytes."
                    );
                }
            }
        }
    }
    if item.kind == "delivery_check" {
        match receiving::link(db, &item, &event["body"]) {
            Ok(linked) => result["issuance_checked"] = json!({"decision":format!("experience:{}@1",linked.call),
                "issuer":linked.issuer,"operation":linked.operation,"delivery":linked.edition,"checking_call":item.invocation}),
            Err(_) => result["issuance_link_status"] = json!("unavailable"),
        }
    }
    if item.kind == "package_review" {
        let finding = finding_notice(db, &item);
        result["reviewed_subject_now"] = finding.as_ref().map(|f| f.subject()).unwrap_or_else(|_| json!({"status":"unavailable"}));
        // A broadcast can link back to the reader's own issue, but seeing it
        // does not make another participant's decision part of their history.
        if let Ok(f) = finding {
            let reporting_work = f.record.body["work"].clone();
            if let Some(edition) = f.reviewed_issue(actor, &item.work) {
                result["issuance_reviewed"] = json!({"delivery":edition.issue.record.reference.handle(),
                    "issuer":edition.issue.record.body["owner"],"decision":format!("experience:{}@1",edition.issue.invocation),
                    "operation":edition.operation,"review":event["body"]["reference"],"reporting_work":reporting_work});
            }
        } else if item.target != "*" {
            result["issuance_link_status"] = json!("unavailable");
        }
    }
    if item.kind == "accepted_decision" {
        let (snapshot, receipt): (String, Option<String>) = {
            let mut stmt = db.prepare_cached("SELECT snapshot,receipt FROM invocations WHERE id=?1")?;
            stmt.query_row([&item.id], |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        event["snapshot"] = json!(format!("object:{snapshot}"));
        event["provider_receipt"] = json!(receipt.as_ref().map(|d| format!("object:{d}")));
        let usage = receipt.as_deref().map_or(Ok(None), |r| {
            let Some(input) = super::character::verified_supply(db, &item.id, r, &item.digest)? else {
                return Ok(None);
            };
            if input["owner"] != item.actor || input["work"] != item.work {
                return Err(failure("The character input belongs to a different decision"));
            }
            super::character::original_use(db, &item.id, &input)
        });
        event["character_use"] = json!(usage.as_ref().ok().and_then(Option::as_ref));
        if let Err(error) = usage {
            event["character_use_error"] = json!(error.to_string());
        }
        let mut statement = db.prepare_cached(
            "SELECT seq,kind,target FROM events WHERE work=?1 AND invocation=?2
            AND kind IN ('reply','message','delivery','asset_feedback','request_message_sent','request_review_sent') ORDER BY seq",
        )?;
        event["outgoing"] = json!(statement
            .query_map([&item.work, &item.id], |r| Ok(json!({
            "experience":format!("experience:event-{}@1",r.get::<_,i64>(0)?),
            "kind":r.get::<_,String>(1)?,"target":r.get::<_,String>(2)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?);
        result["linked_responses_now"] =
            json!(responses_to_call(db, &item.actor, &item.work, &item.id)?);
        if let Some(index) = outcome_sources::index(db, &item)? {
            result["outcome_sources_now"] = index;
        }
    }
    result["record"] = event;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_reply_preserves_prefix_and_adds_peer_vs_user_channel_guidance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut user_seq = 0i64;
        let mut peer_msg_seq = 0i64;
        let mut peer_reply_seq = 0i64;
        let mut other_work_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            // Invite alice so peer replies to "user" in w1 are visible in alice's scope.
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "collaborate"}),
                None,
            )?;
            user_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Please review the plan"}),
                None,
            )?;
            peer_msg_seq = store::event(
                tx,
                "w1",
                "bob",
                "alice",
                "message",
                &json!({"to": "alice", "text": "Here is my draft"}),
                Some("call-bob-1"),
            )?;
            peer_reply_seq = store::event(
                tx,
                "w1",
                "bob",
                "user",
                "reply",
                &json!({"text": "Progress update to user"}),
                Some("call-bob-2"),
            )?;
            other_work_seq = store::event(
                tx,
                "w2",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Different activity message"}),
                None,
            )?;
            Ok(())
        })
        .expect("create experience test store");

        let user_ref = format!("experience:event-{user_seq}@1");
        let peer_msg_ref = format!("experience:event-{peer_msg_seq}@1");
        let peer_reply_ref = format!("experience:event-{peer_reply_seq}@1");
        let other_work_ref = format!("experience:event-{other_work_seq}@1");
        let expected_prefix =
            "Reply to an exchange you received from this recipient in the same activity";

        // Valid reciprocal replies succeed.
        check_reply(&store.db, "w1", Some("alice"), "user", &user_ref)
            .expect("user reply to user_message");
        check_reply(&store.db, "w1", Some("alice"), "bob", &peer_msg_ref)
            .expect("peer reply to peer message");

        // Top-level reply_to pointing at a peer's message keeps exact prefix + peer-vs-user guidance.
        let err = check_reply(&store.db, "w1", Some("alice"), "user", &peer_msg_ref)
            .expect_err("replying to peer message via user channel must fail")
            .to_string();
        assert!(err.starts_with(expected_prefix), "got: {err}");
        assert!(err.contains("\"bob\""), "got: {err}");
        assert!(err.contains("peer.message"), "got: {err}");
        assert!(err.contains("top-level reply"), "got: {err}");

        // Top-level reply_to pointing at a peer's reply to user also gets peer-vs-user guidance.
        let err = check_reply(&store.db, "w1", Some("alice"), "user", &peer_reply_ref)
            .expect_err("replying to peer user-reply via user channel must fail")
            .to_string();
        assert!(err.starts_with(expected_prefix), "got: {err}");
        assert!(err.contains("\"bob\""), "got: {err}");
        assert!(err.contains("peer.message"), "got: {err}");
        assert!(err.contains("top-level reply"), "got: {err}");

        // peer.message reply_to pointing at a user exchange also gets channel guidance.
        let err = check_reply(&store.db, "w1", Some("alice"), "bob", &user_ref)
            .expect_err("peer.message reply_to pointing at user_message must fail")
            .to_string();
        assert!(err.starts_with(expected_prefix), "got: {err}");
        assert!(err.contains("top-level reply"), "got: {err}");
        assert!(err.contains("peer.message"), "got: {err}");

        // Cross-activity mismatch keeps exact base message.
        let err = check_reply(&store.db, "w1", Some("alice"), "user", &other_work_ref)
            .expect_err("cross-activity reply must fail")
            .to_string();
        assert_eq!(err, expected_prefix);

        // Operator-side (sender = None) mismatch keeps exact base message.
        let err = check_reply(&store.db, "w1", None, "alice", &peer_reply_ref)
            .expect_err("operator reply to wrong persona must fail")
            .to_string();
        assert_eq!(err, expected_prefix);
    }
}
