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
    (SELECT 1 FROM events inv WHERE inv.work=e.work AND inv.target=?1 AND inv.kind='invitation' AND inv.seq<=e.seq)
    AND EXISTS (SELECT 1 FROM events accepted JOIN objects accept_body ON accept_body.digest=accepted.digest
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
      AND ended.seq>accepted.seq AND ended.seq<=e.seq)))
  OR (e.target='*' AND e.kind IN ('invitation_response','participation_left') AND EXISTS
    (SELECT 1 FROM events notice JOIN objects body ON body.digest=notice.digest
     WHERE notice.target=?1 AND notice.actor=e.actor AND notice.invocation=e.invocation
     AND notice.kind IN ('request_joined','request_declined','request_left')
     AND CASE WHEN json_valid(CAST(body.bytes AS TEXT)) THEN json_extract(CAST(body.bytes AS TEXT),'$.source') END='experience:event-'||e.seq||'@1')))";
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
            | "provider_failover"
            | "delegated_task_completed"
            | "delegated_task_cancelled"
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

const MAX_SUPPLEMENTAL_TEXT_BYTES: usize = 8192;

pub(super) fn is_missing_object_error(err: &super::Error) -> bool {
    err.to_string().contains("Missing retained object:")
}

fn object_exists(db: &Connection, digest: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)")?;
    Ok(stmt.query_row([digest], |r| r.get(0))?)
}

fn push_bounded(out: &mut String, text: &str, max_bytes: usize) {
    if text.is_empty() || out.len() >= max_bytes {
        return;
    }
    if !out.is_empty() {
        if out.len() + 1 >= max_bytes {
            return;
        }
        out.push(' ');
    }
    let remaining = max_bytes - out.len();
    if text.len() <= remaining {
        out.push_str(text);
    } else {
        let mut end = remaining;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&text[..end]);
    }
}

fn push_value_field(out: &mut String, key: &str, val: &Value, max_bytes: usize) {
    if out.len() >= max_bytes {
        return;
    }
    match val {
        Value::String(s) if !s.is_empty() => {
            push_bounded(out, key, max_bytes);
            push_bounded(out, s, max_bytes);
        }
        Value::Number(n) => {
            push_bounded(out, key, max_bytes);
            push_bounded(out, &n.to_string(), max_bytes);
        }
        Value::Bool(b) => {
            push_bounded(out, key, max_bytes);
            push_bounded(out, if *b { "true" } else { "false" }, max_bytes);
        }
        Value::Array(arr) => {
            for item in arr.iter().take(16) {
                if out.len() >= max_bytes {
                    break;
                }
                match item {
                    Value::String(s) if !s.is_empty() => push_bounded(out, s, max_bytes),
                    Value::Object(obj) => {
                        for subkey in [
                            "title",
                            "summary",
                            "error",
                            "finding",
                            "text",
                            "path",
                            "reference",
                            "status",
                        ] {
                            if let Some(subval) = obj.get(subkey) {
                                push_value_field(out, subkey, subval, max_bytes);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn supplemental_search_text(db: &Connection, experience: &Experience, body: &Value) -> String {
    let mut out = String::new();
    match experience.kind.as_str() {
        "tool_result" => {
            let Some(digest) = body["result"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
            else {
                return out;
            };
            let Ok(receipt) = store::object::<Value>(db, digest) else {
                return out;
            };
            const RECEIPT_FIELDS: &[&str] = &[
                "error",
                "status",
                "exit_code",
                "success",
                "timed_out",
                "cancelled",
                "summary",
                "reason",
                "message",
                "note",
                "title",
                "verdict",
                "finding",
                "criterion",
                "path",
                "program",
                "argv0",
                "task_id",
                "surface",
                "receipt",
                "reference",
                "delivery",
                "purpose",
                "wake_note",
                "text",
                "missing_outputs",
                "warnings",
                "errors",
                "findings",
                "results",
            ];
            for scope in [Some(&receipt), receipt.get("result")].into_iter().flatten() {
                for &key in RECEIPT_FIELDS {
                    if let Some(val) = scope.get(key) {
                        push_value_field(&mut out, key, val, MAX_SUPPLEMENTAL_TEXT_BYTES);
                    }
                }
                for stream in ["stdout", "stderr"] {
                    if let Some(s) = scope[stream]
                        .as_str()
                        .or_else(|| scope[stream]["preview"].as_str())
                    {
                        push_bounded(&mut out, stream, MAX_SUPPLEMENTAL_TEXT_BYTES);
                        push_bounded(&mut out, s, MAX_SUPPLEMENTAL_TEXT_BYTES);
                    }
                }
            }
        }
        "package_review" => {
            let Some(review_ref) = body["reference"].as_str() else {
                return out;
            };
            let Ok(record) = store::exact(db, review_ref) else {
                return out;
            };
            for &key in &[
                "finding",
                "criterion",
                "verdict",
                "author",
                "author_kind",
                "work",
                "evidence",
            ] {
                if let Some(val) = record.body.get(key) {
                    push_value_field(&mut out, key, val, MAX_SUPPLEMENTAL_TEXT_BYTES);
                }
            }
            if let Some(subject) = record.body.get("subject").and_then(Value::as_object) {
                for &key in &["delivery", "mandate", "inputs"] {
                    if let Some(val) = subject.get(key) {
                        push_value_field(&mut out, key, val, MAX_SUPPLEMENTAL_TEXT_BYTES);
                    }
                }
                if let Some(members) = subject.get("members").and_then(Value::as_object) {
                    for (path, member) in members.iter().take(32) {
                        push_bounded(&mut out, path, MAX_SUPPLEMENTAL_TEXT_BYTES);
                        if let Some(r) = member["reference"].as_str() {
                            push_bounded(&mut out, r, MAX_SUPPLEMENTAL_TEXT_BYTES);
                        }
                    }
                }
            }
        }
        "delivery" => {
            if let Some(delivery_ref) = body
                .get("reference")
                .and_then(Value::as_str)
                .filter(|_| body.get("record").is_none())
            {
                if let Ok(record) = store::exact(db, delivery_ref) {
                    for &key in &["supported_use", "remaining", "artifacts"] {
                        if let Some(val) = record.body.get(key) {
                            push_value_field(&mut out, key, val, MAX_SUPPLEMENTAL_TEXT_BYTES);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

pub(super) fn search(db: &Connection, actor: &str, query: &ExperienceQuery) -> Result<Value> {
    if query.page_size == 0 {
        return Err(failure("page size must be positive"));
    }
    if query.considered {
        return recall::search(db, actor, query);
    }
    let sql = format!(
        "SELECT id, work, actor, target, kind, digest, invocation, created FROM (
            SELECT 'event-' || e.seq AS id, e.work, e.actor, e.target, e.kind, e.digest,
                   e.invocation, e.created, e.seq AS sort_seq, 1 AS source_rank
            FROM events e WHERE {VISIBLE}
              AND (?2 IS NULL OR e.work=?2)
              AND (?3 IS NULL OR e.actor=?3 OR e.actor='operator:'||?3)
              AND (?4 IS NULL OR e.kind=?4)
            UNION ALL
            SELECT i.id AS id, i.work, i.actor, i.actor AS target, 'accepted_decision' AS kind, i.response AS digest,
                   i.id AS invocation, i.created, i.rowid AS sort_seq, 0 AS source_rank
            FROM invocations i WHERE i.state='accepted' AND i.actor=?1
              AND (?2 IS NULL OR i.work=?2)
              AND (?3 IS NULL OR i.actor=?3)
              AND (?4 IS NULL OR ?4='accepted_decision')
        ) ORDER BY created DESC, source_rank DESC, sort_seq DESC, id DESC"
    );
    let regex = query.expression()?;
    let literal = query.query.to_lowercase();
    let empty_query = regex.is_none() && literal.is_empty();
    let mut statement = db.prepare_cached(&sql)?;
    let mut count = 0usize;
    let mut scanned_bytes: u64 = 0;
    let mut skipped_missing_blobs: usize = 0;
    let mut items = Vec::new();
    for row in statement.query_map(
        params![actor, query.work, query.author, query.kind],
        Experience::row,
    )? {
        let experience = row?;
        if empty_query {
            if !object_exists(db, &experience.digest)? {
                skipped_missing_blobs += 1;
                continue;
            }
            if count >= query.offset && items.len() < query.page_size {
                let body = if experience.kind == "accepted_decision" {
                    None
                } else {
                    match store::object::<Value>(db, &experience.digest) {
                        Ok(v) => Some(v),
                        Err(err) if is_missing_object_error(&err) => {
                            skipped_missing_blobs += 1;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                };
                items.push(experience.metadata_for(Some(actor), body.as_ref()));
            }
            count += 1;
            continue;
        }
        let body: Value = match store::object(db, &experience.digest) {
            Ok(v) => v,
            Err(err) if is_missing_object_error(&err) => {
                skipped_missing_blobs += 1;
                continue;
            }
            Err(err) => return Err(err),
        };
        let metadata = experience.metadata_for(Some(actor), Some(&body));
        let extra = supplemental_search_text(db, &experience, &body);
        let searchable = if extra.is_empty() {
            format!("{metadata} {body}")
        } else {
            format!("{metadata} {body} {extra}")
        };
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
    Ok(json!({
        "items": items,
        "total": count,
        "offset": query.offset,
        "body_supplied": false,
        "scanned_bytes": scanned_bytes,
        "skipped_missing_blobs": skipped_missing_blobs,
        "scope": "Your accepted decisions and authored or received events across your participations",
    }))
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
            let visible = exists(db, Some(recipient), r)?;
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
    let body = (item.kind != "accepted_decision")
        .then(|| store::object::<Value>(db, &item.digest).ok())
        .flatten();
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
            let mut loaded_body: Option<Value> = None;
            let route = match exchange.kind.as_str() {
                "request_reply"
                | "request_delivery"
                | "request_joined"
                | "request_declined"
                | "request_left" => {
                    let body: Value = store::object(db, &exchange.digest)?;
                    let route = format!(
                        "{}/{}",
                        body["request"].as_str().unwrap_or(""),
                        exchange.kind
                    );
                    loaded_body = Some(body);
                    route
                }
                "user_message" => {
                    let body: Value = store::object(db, &exchange.digest)?;
                    let route = match body.get("delivery").and_then(Value::as_str) {
                        Some(delivery) => format!("user_message/delivery:{delivery}"),
                        None => "user_message".to_owned(),
                    };
                    loaded_body = Some(body);
                    route
                }
                "human_request_progress"
                | "user_acceptance"
                | "requirements_amended"
                | "explicit_resume" => exchange.kind.clone(),
                _ => String::new(),
            };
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
                if let Some(body) = loaded_body.filter(|_| exchange.kind == "user_message") {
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
        let Ok(body) = store::object::<Value>(db, &e.digest) else {
            continue;
        };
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
        let seq = event_sequence(&e.id)?;
        let mut is_delivery_feedback = false;
        if e.kind == "user_message" && e.invocation.is_none() {
            if let Some(delivery_ref) = body["delivery"].as_str() {
                match super::delivery_feedback::issued(db, delivery_ref) {
                    Ok(issue) if issue.invocation == call => {
                        if issue.check_message(&body, work, actor, seq).is_err() {
                            continue;
                        }
                        is_delivery_feedback = true;
                    }
                    Ok(_) => {}
                    Err(_) => continue,
                }
            }
        }
        let (relation, target) = if is_delivery_feedback {
            ("delivery_feedback", &body["delivery"])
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
    // Link delegated workcell completions back to the dispatching decision.
    let sql = format!(
        "{EVENTS} JOIN objects b ON b.digest=e.digest
         JOIN delegated_tasks dt ON dt.task_id=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.task_id') END
         WHERE {VISIBLE} AND e.work=?2 AND e.target=?1 AND e.kind='delegated_task_completed' AND e.invocation IS NULL
           AND e.actor='workcell:'||dt.task_id
           AND (dt.result_digest IS NULL OR dt.result_digest=e.digest)
           AND dt.work=?2 AND dt.actor=?1 AND dt.invocation=?3
         ORDER BY e.seq"
    );
    let mut delegated = db.prepare_cached(&sql)?;
    for row in delegated.query_map(params![actor, work, call], Experience::row)? {
        let event = row?;
        let Ok(body) = store::object::<Value>(db, &event.digest) else {
            continue;
        };
        let Some(task_id) = body["task_id"].as_str() else {
            continue;
        };
        replies.push(json!({
            "experience": event.metadata()["reference"],
            "sequence": event_sequence(&event.id)?,
            "author": event.actor,
            "kind": "delegated_task_completed",
            "relation": "delegated_task_result",
            "target": task_id,
            "surface": body["surface"],
            "status": body["status"],
        }));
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
        if let Some(result_ref) = event["body"]["result"].as_str() {
            result["envelope_only"] = json!(true);
            result["result_receipt_reference"] = json!(result_ref);
            let mut has_retained_refs = false;
            if let Some(digest) = result_ref.strip_prefix("object:") {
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
                        has_retained_refs = true;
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
            if !has_retained_refs {
                result["read_full_content_via"] = json!(
                    "Call asset.read on result_receipt_reference (not this experience:event-* envelope) to read the full tool result JSON."
                );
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
pub(super) mod test_support {
    use crate::neural::{context::Snapshot, failure, store, Result};
    use crate::persona_model::{Appraisal, FeatureContract, ModelPackage, Parameter, Tensor};
    use rusqlite::{params, Connection};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    #[allow(clippy::too_many_arguments)]
    pub(in crate::neural::experience) fn stage_decision_prefix(
        db: &Connection,
        work: &str,
        actor: &str,
        call: &str,
        mut data: Value,
        operations: Value,
        maintenance: Value,
        reply: Option<&str>,
    ) -> Result<(Snapshot, String, i64)> {
        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: actor.to_owned(),
            contract: contract.digest().map_err(failure)?,
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.1,
            }],
            intent: "test character weights".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let model_digest = store::put(db, &pkg)?;
        let baseline_eval = pkg
            .evaluate(&contract, &Appraisal::default())
            .map_err(failure)?;
        let tray_1 = crate::persona_model::projection::tray_1_compass(
            &pkg,
            &contract,
            1,
            &baseline_eval,
            None,
            "baseline_all_unknown",
            &[],
            None,
            None,
        );
        if let Some(obj) = data.as_object_mut() {
            obj.insert("tray_1_compass".to_owned(), tray_1);
        }
        let contract_digest = store::put_bytes(db, "text/plain", b"test-contract")?;
        let first_event_exclusive: i64 =
            db.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?;
        let snapshot = Snapshot {
            contract_object: contract_digest,
            invocation: call.to_owned(),
            persona_revision: 1,
            participation_revision: 1,
            work: work.to_owned(),
            actor: actor.to_owned(),
            epoch: 1,
            model: Some(model_digest),
            cursor: first_event_exclusive,
            observation_through: first_event_exclusive,
            work_delivery_head: None,
            data,
            data_order: Vec::new(),
            nested_data_order: BTreeMap::new(),
            supplied_references: Vec::new(),
            tool_names: Vec::new(),
            image_blobs: Vec::new(),
        };
        let prompt = crate::neural::context::prompt(db, &snapshot)?;
        let prompt_sha256 = crate::store::sha256_bytes(prompt.as_bytes());
        let response = json!({
            "version": 5,
            "invocation": call,
            "work": {
                "status": "ongoing",
                "reason": "Working through slice",
                "evidence": [],
                "remaining": [],
            },
            "operations": operations,
            "maintenance": maintenance,
            "next_model": {"kind": "preserve"},
            "next_context": {
                "appraisal": {"kind": "keep"},
                "references": [],
                "tools": [],
                "working_note": "test",
            },
            "continuation": {"kind": "ready", "purpose": "continue"},
            "reply": reply,
            "reply_to": null,
        });
        let attempt = json!({
            "response_completed": true,
            "audit": {
                "invocation_id": call,
                "prompt_sha256": prompt_sha256,
            },
        });
        let snap_digest = store::put(db, &snapshot)?;
        let resp_digest = store::put(db, &response)?;
        let receipt_digest = store::put(db, &attempt)?;
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
             VALUES(?1,?2,?3,'accepted',?4,?5,?6,1000,1000)",
            params![call, work, actor, snap_digest, resp_digest, receipt_digest],
        )?;
        store::write(
            db,
            "provider_completion",
            call,
            0,
            &json!({
                "actor": actor,
                "work": work,
                "invocation": call,
                "response": format!("object:{resp_digest}"),
                "snapshot": format!("object:{snap_digest}"),
                "receipt": format!("object:{receipt_digest}"),
                "disposition": "responded",
            }),
            Some(call),
        )?;
        store::write(
            db,
            "character_use",
            call,
            0,
            &json!({
                "owner": actor,
                "work": work,
                "response": format!("object:{resp_digest}"),
                "snapshot": format!("object:{snap_digest}"),
            }),
            Some(call),
        )?;
        Ok((snapshot, resp_digest, first_event_exclusive))
    }

    pub(in crate::neural::experience) fn finish_decision_effects(
        db: &Connection,
        snapshot: &Snapshot,
        resp_digest: &str,
        first_event_exclusive: i64,
        last_event: i64,
    ) -> Result<()> {
        store::write(
            db,
            "decision_effects",
            &snapshot.invocation,
            0,
            &json!({
                "owner": snapshot.actor,
                "work": snapshot.work,
                "model": snapshot.model,
                "response": format!("object:{resp_digest}"),
                "first_event_exclusive": first_event_exclusive,
                "last_event": last_event,
            }),
            Some(&snapshot.invocation),
        )?;
        Ok(())
    }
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
            // Invite and accept alice so peer replies to "user" in w1 are visible in alice's active window.
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "collaborate"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                Some("call-alice-accept"),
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

    #[test]
    fn visible_isolates_peer_to_user_replies_to_active_participation_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut before_invite_seq = 0i64;
        let mut before_accept_seq = 0i64;
        let mut in_window_seq = 0i64;
        let mut after_leave_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            before_invite_seq = store::event(
                tx,
                "w1",
                "bob",
                "user",
                "reply",
                &json!({"text": "before alice invited"}),
                Some("call-bob-1"),
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "review"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "carol",
                "invitation",
                &json!({"contribution": "review"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "carol",
                "*",
                "invitation_response",
                &json!({"accept": false}),
                Some("call-carol-decline"),
            )?;
            before_accept_seq = store::event(
                tx,
                "w1",
                "bob",
                "user",
                "reply",
                &json!({"text": "before alice accepted"}),
                Some("call-bob-2"),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                Some("call-alice-accept"),
            )?;
            in_window_seq = store::event(
                tx,
                "w1",
                "bob",
                "user",
                "reply",
                &json!({"text": "during alice active window"}),
                Some("call-bob-3"),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "participation_left",
                &json!({"reason": "done"}),
                Some("call-alice-leave"),
            )?;
            after_leave_seq = store::event(
                tx,
                "w1",
                "bob",
                "user",
                "reply",
                &json!({"text": "after alice departed"}),
                Some("call-bob-4"),
            )?;
            Ok(())
        })
        .expect("create visibility window test store");

        let before_invite_ref = format!("experience:event-{before_invite_seq}@1");
        let before_accept_ref = format!("experience:event-{before_accept_seq}@1");
        let in_window_ref = format!("experience:event-{in_window_seq}@1");
        let after_leave_ref = format!("experience:event-{after_leave_seq}@1");

        assert!(!exists(&store.db, Some("alice"), &before_invite_ref).expect("check before invite"));
        assert!(!exists(&store.db, Some("alice"), &before_accept_ref).expect("check before accept"));
        assert!(exists(&store.db, Some("alice"), &in_window_ref).expect("check in window"));
        assert!(!exists(&store.db, Some("alice"), &after_leave_ref).expect("check after leave"));

        // Declined persona carol must not see any of bob's peer-to-user replies.
        assert!(!exists(&store.db, Some("carol"), &in_window_ref).expect("check declined"));
        assert!(!exists(&store.db, Some("carol"), &after_leave_ref).expect("check declined 2"));
    }

    #[test]
    fn search_indexes_tool_result_and_package_review_skips_missing_blobs_and_orders_intra_second() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tool_seq = 0i64;
        let mut review_seq = 0i64;
        let mut intra_seqs = Vec::new();
        let store = store::Store::create(dir.path(), |tx| {
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "build"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                Some("call-accept"),
            )?;

            // Tool result receipt whose error/exit_code only live inside the receipt blob.
            let receipt_digest = store::put(
                tx,
                &json!({
                    "result": {
                        "status": "failed",
                        "exit_code": 126,
                        "error": "EACCES permission denied running checker",
                    },
                }),
            )?;
            tool_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "op1",
                    "tool": "command.local",
                    "result": format!("object:{receipt_digest}"),
                    "context": "complete",
                }),
                Some("call-1"),
            )?;

            // Package review published by operator:alex whose finding lives on package_review:r1@1.
            store::write(
                tx,
                "package_review",
                "r1",
                0,
                &json!({
                    "reference": "package_review:r1@1",
                    "criterion": "safety",
                    "verdict": "concerns",
                    "author": "alex",
                    "author_kind": "operator",
                    "work": "w1",
                    "finding": "Missing checksum verification on downloaded binary",
                    "subject": {"delivery": "delivery:d1@1", "mandate": "work:w1@1"},
                    "evidence": [],
                }),
                None,
            )?;
            review_seq = store::event(
                tx,
                "w1",
                "operator:alex",
                "*",
                "package_review",
                &json!({
                    "reference": "package_review:r1@1",
                    "criterion": "safety",
                    "verdict": "concerns",
                }),
                None,
            )?;

            // 12 events inserted with the exact same created timestamp to test numeric seq order.
            for idx in 1..=12 {
                let d = store::put(tx, &json!({"text": format!("burst item {idx}")}))?;
                tx.execute(
                    "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                     VALUES('w1', 'dev', 'alice', 'user_message', ?1, NULL, 2000)",
                    params![d],
                )?;
                intra_seqs.push(tx.last_insert_rowid());
            }

            // Event whose CAS blob will be pruned after commit.
            let pruned_digest = store::put(tx, &json!({"text": "pruned secret"}))?;
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES('w1', 'dev', 'alice', 'user_message', ?1, NULL, 1500)",
                params![pruned_digest],
            )?;
            Ok(())
        })
        .expect("create search test store");
        let pruned_digest: String = store
            .db
            .query_row(
                "SELECT digest FROM events WHERE work='w1' AND created=1500 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("pruned digest");
        store.db.execute_batch("PRAGMA foreign_keys = OFF;").expect("fk off");
        store
            .db
            .execute("DELETE FROM objects WHERE digest=?1", [pruned_digest])
            .expect("delete pruned blob");
        store.db.execute_batch("PRAGMA foreign_keys = ON;").expect("fk on");

        // page_size == 0 must fail cleanly.
        search(
            &store.db,
            "alice",
            &ExperienceQuery {
                query: String::new(),
                regex: false,
                considered: false,
                work: None,
                author: None,
                kind: None,
                offset: 0,
                page_size: 0,
            },
        )
        .expect_err("page_size == 0 must be rejected");

        // Search inside tool_result receipt error & exit_code.
        let tool_hits = search(
            &store.db,
            "alice",
            &ExperienceQuery {
                query: "EACCES".to_owned(),
                regex: false,
                considered: false,
                work: None,
                author: None,
                kind: Some("tool_result".to_owned()),
                offset: 0,
                page_size: 10,
            },
        )
        .expect("tool_result search");
        assert_eq!(tool_hits["total"], json!(1));
        assert_eq!(
            tool_hits["items"][0]["reference"],
            json!(format!("experience:event-{tool_seq}@1"))
        );

        // Search inside package_review finding using bare operator name "alex".
        let review_hits = search(
            &store.db,
            "alice",
            &ExperienceQuery {
                query: "checksum verification".to_owned(),
                regex: false,
                considered: false,
                work: None,
                author: Some("alex".to_owned()),
                kind: None,
                offset: 0,
                page_size: 10,
            },
        )
        .expect("package_review search with bare operator author");
        assert_eq!(review_hits["total"], json!(1));
        assert_eq!(
            review_hits["items"][0]["reference"],
            json!(format!("experience:event-{review_seq}@1"))
        );

        // Empty query short-circuits body serialization, skips pruned blob, and orders intra-second numerically DESC.
        let listed = search(
            &store.db,
            "alice",
            &ExperienceQuery {
                query: String::new(),
                regex: false,
                considered: false,
                work: Some("w1".to_owned()),
                author: None,
                kind: Some("user_message".to_owned()),
                offset: 0,
                page_size: 20,
            },
        )
        .expect("empty query search must skip pruned blobs");
        assert_eq!(listed["skipped_missing_blobs"], json!(1));
        assert_eq!(listed["scanned_bytes"], json!(0));
        assert_eq!(listed["total"], json!(12));
        let got_refs: Vec<&str> = listed["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|v| v["reference"].as_str())
            .collect();
        let expected_refs: Vec<String> = intra_seqs
            .iter()
            .rev()
            .map(|seq| format!("experience:event-{seq}@1"))
            .collect();
        let expected_strs: Vec<&str> = expected_refs.iter().map(String::as_str).collect();
        assert_eq!(got_refs, expected_strs);
    }

    #[test]
    fn read_exposes_envelope_only_on_pure_json_tool_result_and_classifies_system_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tool_seq = 0i64;
        let mut failover_seq = 0i64;
        let mut wc_seq = 0i64;
        let mut receipt_ref = String::new();
        let store = store::Store::create(dir.path(), |tx| {
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "build"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                Some("call-accept"),
            )?;
            let receipt_digest = store::put(
                tx,
                &json!({"status": "ok", "summary": "pure json receipt without sub-object refs"}),
            )?;
            receipt_ref = format!("object:{receipt_digest}");
            tool_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "op1",
                    "tool": "persona.assess",
                    "result": receipt_ref,
                    "context": "complete",
                }),
                Some("call-1"),
            )?;
            failover_seq = store::event(
                tx,
                "w1",
                "dev",
                "*",
                "provider_failover",
                &json!({"reason": "quota exhausted"}),
                None,
            )?;
            wc_seq = store::event(
                tx,
                "w1",
                "workcell:wc_abc",
                "alice",
                "delegated_task_completed",
                &json!({"task_id": "wc_abc", "status": "uncertain", "summary": "timed out"}),
                None,
            )?;
            Ok(())
        })
        .expect("create read/classify test store");

        let read_out = read(&store.db, Some("alice"), &format!("experience:event-{tool_seq}@1"))
            .expect("read pure-json tool_result");
        assert_eq!(read_out["envelope_only"], json!(true));
        assert_eq!(read_out["result_receipt_reference"], json!(receipt_ref));

        let failover_meta =
            metadata(&store.db, Some("alice"), &format!("experience:event-{failover_seq}@1"))
                .expect("provider_failover metadata");
        assert_eq!(failover_meta["epistemic_source"], json!("observed_outcome"));
        assert_eq!(failover_meta["testimony_origin"], json!("system_receipt"));

        let wc_meta = metadata(&store.db, Some("alice"), &format!("experience:event-{wc_seq}@1"))
            .expect("delegated_task_completed metadata");
        assert_eq!(wc_meta["epistemic_source"], json!("observed_outcome"));
        assert_eq!(wc_meta["testimony_origin"], json!("system_receipt"));
    }

    #[test]
    fn reply_targets_linked_history_and_responses_to_call_are_resilient() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut user_msg_seq = 0i64;
        let mut wc_seq = 0i64;
        let store = store::Store::create(dir.path(), |tx| {
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "build"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "invitation_response",
                &json!({"accept": true}),
                Some("call-accept"),
            )?;

            // user_message with delivery tag followed by human_request_progress, user_acceptance, requirements_amended.
            user_msg_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Review feedback on d1", "delivery": "delivery:d1@1"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "*",
                "human_request_progress",
                &json!({"state": "claimed"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "*",
                "user_acceptance",
                &json!({"decision": {"delivery": "delivery:d1@1", "accepted": false}}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "*",
                "requirements_amended",
                &json!({"amendment": "tighten spec"}),
                None,
            )?;

            // Set up call-1 with a delivery (broken public notice -> delivery_feedback::issued fails)
            // plus a valid delegated_task_completed row.
            let snap_d = store::put(tx, &json!({"invocation": "call-1"}))?;
            let resp_d = store::put(tx, &json!({"invocation": "call-1"}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                 VALUES('call-1','w1','alice','accepted',?1,?2,NULL,1000,1000)",
                params![snap_d, resp_d],
            )?;
            store::write(
                tx,
                "delivery",
                "d_bad",
                0,
                &json!({"title": "Corrupt", "owner": "alice", "work": "w1", "artifacts": []}),
                Some("call-1"),
            )?;
            // Note: intentionally omit public delivery event so delivery_feedback::issued errors.
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "Broken delivery ref", "delivery": "delivery:d_bad@1", "delivery_title": "Corrupt"}),
                None,
            )?;

            let brief_d = store::put(tx, &json!({"brief": "run test"}))?;
            let wc_d = store::put(
                tx,
                &json!({"task_id": "wc_resp1", "surface": "claude", "status": "completed", "summary": "done"}),
            )?;
            tx.execute(
                "INSERT INTO delegated_tasks(
                    task_id, work, actor, invocation, outbox_id, surface, status,
                    brief_digest, result_digest, lease_token_hash, lease_expires_at,
                    pid, proc_start_ticks, revision, created, updated
                 ) VALUES('wc_resp1','w1','alice','call-1',NULL,'claude','completed',?1,?2,'h',9999,NULL,NULL,2,1000,1001)",
                params![brief_d, wc_d],
            )?;
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES('w1','workcell:wc_resp1','alice','delegated_task_completed',?1,NULL,1001)",
                params![wc_d],
            )?;
            wc_seq = tx.last_insert_rowid();
            Ok(())
        })
        .expect("create resilience test store");

        // reply_targets must retain user_message and its delivery tag despite later non-chat events.
        let targets = reply_targets(&store.db, "alice", "w1").expect("reply_targets");
        let user_msg_target = targets
            .iter()
            .find(|t| t["experience"] == format!("experience:event-{user_msg_seq}@1"))
            .expect("user_message must not be masked by progress/acceptance/amendment");
        assert_eq!(user_msg_target["delivery"], json!("delivery:d1@1"));

        // linked_history must classify malformed experience: refs as unavailable instead of erroring.
        let links = linked_history(
            &store.db,
            "alice",
            &json!({"references": ["experience:not-canonical", format!("experience:event-{user_msg_seq}@1")]}),
        )
        .expect("linked_history must not error on malformed refs")
        .expect("some links");
        assert_eq!(links["experience:not-canonical"], json!("unavailable"));
        assert_eq!(
            links[format!("experience:event-{user_msg_seq}@1")],
            json!("in_history")
        );

        // responses_to_call must survive corrupt delivery_feedback and still link delegated_task_completed.
        let responses = responses_to_call(&store.db, "alice", "w1", "call-1")
            .expect("responses_to_call must degrade gracefully on bad delivery_feedback");
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0]["experience"],
            json!(format!("experience:event-{wc_seq}@1"))
        );
        assert_eq!(responses[0]["relation"], json!("delegated_task_result"));
        assert_eq!(responses[0]["target"], json!("wc_resp1"));
    }
}
