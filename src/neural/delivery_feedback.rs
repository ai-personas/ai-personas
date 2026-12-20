//! Human correspondence on an exact issued edition. Sending feedback records a
//! normal addressed message. Its delivery association is independent of any
//! acceptance, request for human work or decision to continue.
use super::{failure, store, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) struct Issued {
    pub record: store::Record,
    pub invocation: String,
    pub sequence: i64,
    pub addressed_sequence: Option<i64>,
    pub time: i64,
}

impl Issued {
    pub(crate) fn check_destination(&self, work: &str, author: &str) -> Result<()> {
        if self.record.body["work"] != work || self.record.body["owner"] != author {
            return Err(failure(
                "Send package feedback to the issuing persona in the delivery’s activity",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_message(
        &self,
        body: &Value,
        work: &str,
        target: &str,
        seq: i64,
    ) -> Result<()> {
        self.check_destination(work, target)?;
        if self.sequence >= seq
            || !body["human_request"].is_null()
            || body["delivery"] != self.record.reference.handle()
            || body["delivery_title"] != self.record.body["title"]
        {
            return Err(failure("The feedback differs from its issued delivery"));
        }
        Ok(())
    }
}

pub(crate) fn issued(db: &Connection, reference: &str) -> Result<Issued> {
    let record = store::exact(db, reference)?;
    let r = &record.reference;
    if r.kind != "delivery" || r.handle() != reference {
        return Err(failure("Select an exact issued delivery revision"));
    }
    let owner = record.body["owner"]
        .as_str()
        .ok_or_else(|| failure("Delivery lacks its issuer"))?;
    let work = record.body["work"]
        .as_str()
        .ok_or_else(|| failure("Delivery lacks its issuing activity"))?;
    let (invocation, time): (String, i64) = db
        .query_row(
            "SELECT i.id,v.created FROM versions v JOIN invocations i ON i.id=v.invocation
         WHERE v.kind='delivery' AND v.id=?1 AND v.revision=?2 AND v.digest=?3
         AND i.actor=?4 AND i.work=?5 AND i.state='accepted'",
            params![r.id, r.revision, r.digest, owner, work],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| {
            failure("Delivery has no accepted issuing decision for this persona and activity")
        })?;

    // The addressed copy contains the full record, but is not the public
    // notice. Equally, publication alone does not prove anyone received it.
    let mut published = db.prepare_cached(
        "SELECT e.seq,e.digest,e.actor,e.work,e.invocation FROM events e JOIN objects o USING(digest)
         WHERE e.kind='delivery' AND e.target='*' AND e.work=?2 AND e.invocation=?3
         AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.reference') END=?1",
    )?;
    let mut rows = published.query(params![reference, work, &invocation])?;
    let row = rows
        .next()?
        .ok_or_else(|| failure("Missing public issue notice"))?;
    let sequence = row.get(0)?;
    let notice: Value = store::object(db, row.get_ref(1)?.as_str()?)?;
    if row.get_ref(2)?.as_str()? != owner
        || row.get_ref(3)?.as_str()? != work
        || row.get::<_, Option<String>>(4)?.as_deref() != Some(invocation.as_str())
        || notice != super::protocol::PublicationKind::Delivery.notice(reference, &record.body)
        || rows.next()?.is_some()
    {
        return Err(failure("Ambiguous or mismatched public issue notice"));
    }
    // An intact public notice need not have a surviving inbox copy. If a
    // copy is indexed under this operation and edition, don't silently use
    // contradictory terms. This does not verify a recipient read anything.
    let mut copies = db.prepare_cached(
        "SELECT e.seq,e.digest,e.work,e.actor,e.invocation,e.target FROM events e JOIN objects o USING(digest)
         WHERE e.kind='delivery' AND e.target<>'*' AND e.work=?2 AND e.invocation=?3
         AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.reference') END=?1",
    )?;
    let mut copies = copies.query(params![reference, work, &invocation])?;
    let addressed_sequence = if let Some(row) = copies.next()? {
        let seq = row.get::<_, i64>(0)?;
        let copy: Value = store::object(db, row.get_ref(1)?.as_str()?)?;
        let origin = super::activity_requests::origin(db, work)?;
        let recipient = origin.as_ref().map_or("user", |o| &o.requester);
        if seq <= sequence
            || row.get_ref(2)?.as_str()? != work
            || row.get_ref(3)?.as_str()? != owner
            || row.get::<_, Option<String>>(4)?.as_deref() != Some(invocation.as_str())
            || row.get_ref(5)?.as_str()? != recipient
            || copy != json!({"reference":reference,"record":record.body})
            || copies.next()?.is_some()
        {
            return Err(failure("Inbox copy conflicts with its original issue"));
        }
        Some(seq)
    } else {
        None
    };
    Ok(Issued {
        record,
        invocation,
        sequence,
        addressed_sequence,
        time,
    })
}

/// Read a page of human feedback. Full message/file supply is verified on demand
/// by the message-receipt operation. An unthreaded later reply is deliberately
/// absent here, since there is no evidence tying it to a particular message.
pub fn history(db: &Connection, reference: &str, offset: usize, limit: usize) -> Result<Value> {
    if limit == 0 {
        return Err(failure("Use a positive feedback page size"));
    }
    let issue = issued(db, reference)?;
    let owner = issue.record.body["owner"]
        .as_str()
        .ok_or_else(|| failure("Delivery edition lacks an owner"))?;
    let work = issue.record.body["work"]
        .as_str()
        .ok_or_else(|| failure("Delivery edition lacks an activity"))?;
    let filter = "FROM events e JOIN objects o ON o.digest=e.digest
        WHERE e.work=?1 AND e.target=?2 AND e.kind='user_message' AND e.invocation IS NULL
        AND json_valid(CAST(o.bytes AS TEXT))
        AND json_extract(CAST(o.bytes AS TEXT),'$.delivery')=?3";
    let total: i64 = db.query_row(
        &format!("SELECT count(*) {filter}"),
        params![work, owner, reference],
        |r| r.get(0),
    )?;
    let mut query = db.prepare(&format!("SELECT e.seq,e.actor,e.created,e.digest,
        strftime('%Y-%m-%d %H:%M:%S UTC',e.created,'unixepoch') {filter} ORDER BY e.seq DESC LIMIT ?4 OFFSET ?5"))?;
    let mut rows = query.query(params![
        work,
        owner,
        reference,
        i64::try_from(limit)?,
        i64::try_from(offset)?
    ])?;
    let mut messages = Vec::new();
    let mut parents = BTreeMap::<String, usize>::new();
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let body: Value = store::object(db, &row.get::<_, String>(3)?)?;
        issue.check_message(&body, work, owner, seq)?;
        let parent = format!("experience:event-{seq}@1");
        parents.insert(parent.clone(), messages.len());
        messages.push(json!({"event":seq,"experience":parent,"sender":row.get::<_,String>(1)?,
            "time":row.get::<_,i64>(2)?,"utc":row.get::<_,String>(4)?,"text":body["text"],
            "attachments":body.get("attachments").cloned().unwrap_or_else(||json!([])),"replies":[]}));
    }
    if !parents.is_empty() {
        let mut q = db.prepare("SELECT e.seq,e.actor,e.digest,strftime('%Y-%m-%d %H:%M:%S UTC',e.created,'unixepoch')
            FROM events e JOIN objects o ON o.digest=e.digest JOIN invocations i ON i.id=e.invocation
            WHERE e.work=?1 AND e.actor=?2 AND e.target='user' AND e.kind IN ('reply','message')
            AND i.state='accepted' AND i.actor=e.actor AND i.work=e.work
            AND json_valid(CAST(o.bytes AS TEXT))
            AND json_extract(CAST(o.bytes AS TEXT),'$.reply_to') IN (SELECT value FROM json_each(?3))
            ORDER BY e.seq")?;
        let mut replies = q.query(params![
            work,
            owner,
            serde_json::to_string(&parents.keys().collect::<Vec<_>>())?
        ])?;
        while let Some(row) = replies.next()? {
            let body: Value = store::object(db, &row.get::<_, String>(2)?)?;
            let Some(&index) = body["reply_to"]
                .as_str()
                .and_then(|parent| parents.get(parent))
            else {
                continue;
            };
            let seq: i64 = row.get(0)?;
            let parent_seq = messages[index]["event"]
                .as_i64()
                .ok_or_else(|| failure("Feedback entry lacks an event sequence"))?;
            if seq <= parent_seq {
                return Err(failure("Reply precedes its package feedback"));
            }
            if let Some(replies) = messages[index]["replies"].as_array_mut() {
                replies.push(json!({"event":seq,
                    "sender":row.get::<_,String>(1)?,"utc":row.get::<_,String>(3)?,"text":body["text"]}));
            }
        }
    }
    Ok(
        json!({"delivery":reference,"title":issue.record.body["title"],"work":work,"recipient":owner,
        "issuing_decision":format!("experience:{}@1",issue.invocation),"issued_at":issue.time,
        "total":total,"offset":offset,"messages":messages}),
    )
}
