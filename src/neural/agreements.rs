//! Voluntary, edition-specific terms and the positions actually taken on them.
use super::{context, failure, id, relationships::Contact, store, tray, Result};
use clap::{Args, ValueEnum};
use rusqlite::{params, Connection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Exact current work brief under which these terms are being proposed.
    #[arg(long)]
    pub brief: String,
    /// Exact latest agreement edition to revise. Omit to start a separate proposal.
    #[arg(long)]
    pub base: Option<String>,
    #[arg(long)]
    pub title: String,
    /// Where and when the terms apply.
    #[arg(long)]
    pub scope: String,
    /// The complete terms of this edition.
    #[arg(long)]
    pub terms: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    Endorse,
    Dissent,
    Withdraw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Withdrawn,
    Consensus,
    Quorum,
    Dissented,
    Open,
}

/// Strict majority of accepted active participants required for a room-wide
/// quorum (`(n / 2) + 1`, or `0` when `n == 0`). For `n <= 2`, quorum equals
/// unanimity (`Status::Consensus`).
pub fn quorum_threshold(accepted_participants: usize) -> usize {
    if accepted_participants == 0 {
        0
    } else {
        (accepted_participants / 2) + 1
    }
}

pub fn compute_status(
    endorsed: usize,
    dissented: usize,
    withdrew: usize,
    endorsed_accepted_participants: usize,
    accepted_participants: usize,
    current_brief: bool,
) -> Status {
    if endorsed == 0 && withdrew > 0 {
        Status::Withdrawn
    } else if dissented > 0 {
        Status::Dissented
    } else if current_brief
        && accepted_participants > 0
        && endorsed_accepted_participants >= accepted_participants
    {
        Status::Consensus
    } else if current_brief
        && accepted_participants >= 3
        && endorsed_accepted_participants >= quorum_threshold(accepted_participants)
    {
        Status::Quorum
    } else {
        Status::Open
    }
}

pub fn endorsement_summary_json(
    endorsed: usize,
    dissented: usize,
    withdrew: usize,
    endorsed_accepted_participants: usize,
    accepted_participants: usize,
    current_brief: bool,
) -> Value {
    let quorum_needed = quorum_threshold(accepted_participants);
    let status = compute_status(
        endorsed,
        dissented,
        withdrew,
        endorsed_accepted_participants,
        accepted_participants,
        current_brief,
    );
    json!({
        "endorsed": endorsed,
        "dissented": dissented,
        "withdrew": withdrew,
        "endorsed_accepted_participants": endorsed_accepted_participants,
        "accepted_participants": accepted_participants,
        "quorum_needed": quorum_needed,
        "quorum_met": matches!(status, Status::Consensus | Status::Quorum),
        "unanimous": status == Status::Consensus,
    })
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// Exact agreement edition whose terms you read.
    #[arg(long)]
    pub agreement: String,
    #[arg(long)]
    pub position: Position,
    #[arg(long)]
    pub reason: String,
    /// Your exact last position on this edition, if any, including a withdrawal.
    #[arg(long)]
    pub previous: Option<String>,
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// Omit for the edition index. Select an exact edition to read its terms and attributed responses.
    #[arg(long)]
    pub edition: Option<String>,
    /// Show only the newest edition of each proposal, or each signer's latest response on the selected edition.
    #[arg(long)]
    #[serde(default)]
    pub latest_only: bool,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long, default_value_t = page_size())]
    #[serde(default = "page_size")]
    pub page_size: usize,
}
fn page_size() -> usize {
    20
}

pub(super) const MAX_INLINE_TERMS_BYTES: usize = 8000;

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn inline_terms(text: &str) -> (&str, bool) {
    if text.len() <= MAX_INLINE_TERMS_BYTES {
        (text, true)
    } else {
        (truncate_utf8(text, MAX_INLINE_TERMS_BYTES), false)
    }
}

pub(super) enum Author<'a> {
    Operator(&'a str),
    Participant(&'a context::Snapshot),
}
impl Author<'_> {
    fn contact(&self) -> Contact {
        match self {
            Self::Operator(name) => Contact::operator(name),
            Self::Participant(snapshot) => Contact::persona(&snapshot.actor),
        }
    }
    fn sender(&self) -> String {
        match self {
            Self::Operator(name) => format!("operator:{name}"),
            Self::Participant(snapshot) => snapshot.actor.clone(),
        }
    }
    fn call(&self) -> Option<&str> {
        match self {
            Self::Operator(_) => None,
            Self::Participant(s) => Some(&s.invocation),
        }
    }
    fn check_read(&self, db: &Connection, record: &store::Record) -> Result<()> {
        if let Self::Participant(s) = self {
            let reference = record.reference.handle();
            // A participant who authored this exact edition in an earlier operation
            // of the same decision (e.g., propose + endorse via $op_id) already has
            // the complete terms in this decision.
            if store::written_by(db, record, &s.invocation)?
                && record.body["author"] == json!(self.contact())
            {
                return Ok(());
            }
            let supplied_resource = context::supplied_resources(&s.data).iter().any(|supply| {
                supply.value["reference"] == reference && supply.value["record"] == record.body
            });
            let supplied_by_event = tray::new_events(&s.data).iter().any(|event| {
                event["kind"] == "agreement_proposed"
                    && event["body"]["reference"] == reference
                    && event["body"]["full_terms_supplied"] != json!(false)
                    && event["body"]["work"] == record.body["work"]
                    && event["body"]["title"] == record.body["title"]
                    && event["body"]["scope"] == record.body["scope"]
                    && event["body"]["terms"] == record.body["terms"]
            });
            let supplied_in_agreements = tray::agreements(&s.data).iter().any(|entry| {
                entry["reference"] == reference
                    && entry["full_terms_supplied"] == json!(true)
                    && entry["title"] == record.body["title"]
                    && entry["scope"] == record.body["scope"]
                    && entry["terms"] == record.body["terms"]
            });
            if tray::has_context_recovery(&s.data)
                || (!supplied_resource && !supplied_by_event && !supplied_in_agreements)
            {
                return Err(failure(format!("Read the complete terms of {reference} with work.agreements or asset.read before acting on them")));
            }
        }
        Ok(())
    }
}

fn edition(db: &Connection, work: &str, reference: &str) -> Result<store::Record> {
    let record = store::exact(db, reference)?;
    if record.reference.kind != "agreement"
        || record.reference.handle() != reference
        || record.body["work"] != work
    {
        return Err(failure(
            "Select an exact agreement edition from this activity",
        ));
    }
    Ok(record)
}

pub(super) fn propose(
    db: &Connection,
    work: &str,
    author: Author<'_>,
    proposal: &Proposal,
) -> Result<Value> {
    let brief = store::open_activity(db, work)?.reference.handle();
    if proposal.brief != brief {
        return Err(failure(
            "The brief changed. Read the current brief before proposing these terms",
        ));
    }
    if [&proposal.title, &proposal.scope, &proposal.terms]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err(failure(
            "Give the agreement a title, scope and complete terms",
        ));
    }
    let (thread, expected) = match &proposal.base {
        Some(base) => {
            let prior = edition(db, work, base)?;
            author.check_read(db, &prior)?;
            if store::required(db, "agreement", &prior.reference.id)?.reference != prior.reference {
                return Err(failure(
                    "This agreement already has a newer edition. Read the latest edition before revising it",
                ));
            }
            (prior.reference.id, prior.reference.revision)
        }
        None => (id("agreement")?, 0),
    };
    let contact = author.contact();
    let body = json!({"work":work, "brief":brief, "author":contact, "previous":proposal.base,
        "title":proposal.title, "scope":proposal.scope, "terms":proposal.terms});
    let reference =
        store::write(db, "agreement", &thread, expected, &body, author.call())?.handle();
    let mut notice = json!({"work":work,"reference":reference,"title":proposal.title,"scope":proposal.scope,"author":contact});
    if let Some(base) = &proposal.base {
        notice["previous"] = json!(base);
    }
    let (terms_view, full_terms_supplied) = inline_terms(&proposal.terms);
    notice["terms"] = json!(terms_view);
    notice["full_terms_supplied"] = json!(full_terms_supplied);
    if !full_terms_supplied {
        notice["terms_via"] = json!("work.agreements");
        notice["total_bytes"] = json!(proposal.terms.len());
    }
    let seq = store::event(
        db,
        work,
        &author.sender(),
        "*",
        "agreement_proposed",
        &notice,
        author.call(),
    )?;
    let mut receipt = notice;
    if let Author::Participant(s) = author {
        if let Some(cue) = super::peer_timing::before_send(
            db,
            work,
            &s.actor,
            "*",
            s.observation_through,
            s.cursor,
            seq,
        )?
        .and_then(|w| w.cue())
        {
            receipt["from_peers_after_your_input"] = cue;
        }
    }
    Ok(receipt)
}

fn position_id(edition: &str, author: &Contact) -> Result<String> {
    Ok(crate::store::sha256_bytes(&serde_json::to_vec(&(
        edition, author,
    ))?))
}

pub(super) fn respond(
    db: &Connection,
    work: &str,
    author: Author<'_>,
    response: &Response,
) -> Result<Value> {
    let brief = store::open_activity(db, work)?.reference.handle();
    let subject = edition(db, work, &response.agreement)?;
    author.check_read(db, &subject)?;
    if response.reason.trim().is_empty() {
        return Err(failure("Give your reason for this position"));
    }
    let contact = author.contact();
    let key = position_id(&response.agreement, &contact)?;
    let prior = store::head(db, "agreement_position", &key)?;
    if prior.as_ref().map(|r| r.reference.handle()) != response.previous {
        return Err(failure("Your recorded position changed. Read your latest response on this edition with work.agreements and pass its reference in previous before changing it"));
    }
    if response.position == Position::Withdraw {
        let can_withdraw = match prior.as_ref() {
            Some(r) => r.body["position"] != "withdraw",
            None => subject.body["author"] == json!(contact),
        };
        if !can_withdraw {
            return Err(failure(
                "There is no standing position of yours to withdraw on this edition",
            ));
        }
    } else if subject.body["brief"] != brief
        || store::required(db, "agreement", &subject.reference.id)?.reference != subject.reference
    {
        return Err(failure("These terms belong to an earlier edition or brief. Read the current edition or propose revised terms"));
    }
    let body = json!({"work":work,"brief":brief,"agreement":response.agreement,"author":contact,
        "position":response.position,"reason":response.reason,"previous":response.previous});
    let expected = prior.map_or(0, |r| r.reference.revision);
    let reference = store::write(
        db,
        "agreement_position",
        &key,
        expected,
        &body,
        author.call(),
    )?
    .handle();
    let mut notice = json!({"work":work,"reference":reference,"agreement":response.agreement,"title":subject.body["title"],"position":response.position,"author":contact});
    if response.reason.len() <= MAX_INLINE_TERMS_BYTES {
        notice["reason"] = json!(response.reason);
        notice["full_reason_supplied"] = json!(true);
    } else {
        notice["reason"] = json!(truncate_utf8(&response.reason, MAX_INLINE_TERMS_BYTES));
        notice["full_reason_supplied"] = json!(false);
        notice["terms_via"] = json!("work.agreements");
        notice["total_bytes"] = json!(response.reason.len());
    }
    if response.position == Position::Withdraw {
        notice["terms_via"] = json!("work.agreements");
        if notice.get("total_bytes").is_none() {
            if let Some(terms) = subject.body["terms"].as_str() {
                notice["total_bytes"] = json!(terms.len());
            }
        }
    }
    let seq = store::event(
        db,
        work,
        &author.sender(),
        "*",
        "agreement_response",
        &notice,
        author.call(),
    )?;
    let mut receipt = notice;
    if let Author::Participant(s) = author {
        if let Some(cue) = super::peer_timing::before_send(
            db,
            work,
            &s.actor,
            "*",
            s.observation_through,
            s.cursor,
            seq,
        )?
        .and_then(|w| w.cue())
        {
            receipt["from_peers_after_your_input"] = cue;
        }
    }
    Ok(receipt)
}

#[derive(Default)]
struct PositionSummary {
    endorse: usize,
    dissent: usize,
    withdraw: usize,
    endorsed_accepted_participants: usize,
}

impl PositionSummary {
    fn counts_json(&self) -> Value {
        json!({
            "endorse": self.endorse,
            "dissent": self.dissent,
            "withdraw": self.withdraw,
        })
    }

    fn status(&self, accepted_participants: usize, current_brief: bool) -> Status {
        compute_status(
            self.endorse,
            self.dissent,
            self.withdraw,
            self.endorsed_accepted_participants,
            accepted_participants,
            current_brief,
        )
    }

    fn endorsement_summary_json(&self, accepted_participants: usize, current_brief: bool) -> Value {
        endorsement_summary_json(
            self.endorse,
            self.dissent,
            self.withdraw,
            self.endorsed_accepted_participants,
            accepted_participants,
            current_brief,
        )
    }
}

fn accepted_active_personas(db: &Connection, work: &str) -> Result<BTreeSet<String>> {
    let mut active = BTreeSet::new();
    for record in store::in_work(db, "participation", work)? {
        if record.body["accepted"] == true
            && record.body["declined"] != true
            && record.body["departure"].is_null()
            && record.body["closed_by_activity"].is_null()
        {
            if let Some(persona) = record.body["persona"]
                .as_str()
                .filter(|id| !id.is_empty())
            {
                active.insert(persona.to_owned());
            }
        }
    }
    Ok(active)
}

fn position_summary(
    db: &Connection,
    reference: &str,
    accepted_personas: &BTreeSet<String>,
) -> Result<PositionSummary> {
    let mut endorse = 0usize;
    let mut dissent = 0usize;
    let mut withdraw = 0usize;
    let mut endorsed_active = BTreeSet::new();
    let mut stmt = db.prepare_cached(
        "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.position') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.author.kind') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.author.id') END
        FROM heads h JOIN objects o ON h.digest=o.digest
        WHERE h.kind='agreement_position'
          AND json_valid(CAST(o.bytes AS TEXT))
          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.agreement') END=?1",
    )?;
    let mut rows = stmt.query([reference])?;
    while let Some(row) = rows.next()? {
        let position: String = row.get(0)?;
        match position.as_str() {
            "endorse" => {
                endorse += 1;
                let author_kind: Option<String> = row.get(1)?;
                let author_id: Option<String> = row.get(2)?;
                if author_kind.as_deref() == Some("persona") {
                    if let Some(id) = author_id {
                        if accepted_personas.contains(&id) {
                            endorsed_active.insert(id);
                        }
                    }
                }
            }
            "dissent" => dissent += 1,
            "withdraw" => withdraw += 1,
            _ => return Err(failure("Unknown signed agreement position")),
        }
    }
    Ok(PositionSummary {
        endorse,
        dissent,
        withdraw,
        endorsed_accepted_participants: endorsed_active.len(),
    })
}

fn position_summaries_for_work(
    db: &Connection,
    work: &str,
    accepted_personas: &BTreeSet<String>,
) -> Result<BTreeMap<String, PositionSummary>> {
    struct Acc {
        endorse: usize,
        dissent: usize,
        withdraw: usize,
        endorsed_active: BTreeSet<String>,
    }
    let mut grouped = BTreeMap::<String, Acc>::new();
    let mut stmt = db.prepare_cached(
        "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.agreement') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.position') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.author.kind') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.author.id') END
        FROM heads h JOIN objects o ON h.digest=o.digest
        WHERE h.kind='agreement_position'
          AND json_valid(CAST(o.bytes AS TEXT))
          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.work') END=?1",
    )?;
    let mut rows = stmt.query([work])?;
    while let Some(row) = rows.next()? {
        let Some(agreement): Option<String> = row.get(0)? else {
            continue;
        };
        let position: String = row.get(1)?;
        let entry = grouped.entry(agreement).or_insert_with(|| Acc {
            endorse: 0,
            dissent: 0,
            withdraw: 0,
            endorsed_active: BTreeSet::new(),
        });
        match position.as_str() {
            "endorse" => {
                entry.endorse += 1;
                let author_kind: Option<String> = row.get(2)?;
                let author_id: Option<String> = row.get(3)?;
                if author_kind.as_deref() == Some("persona") {
                    if let Some(id) = author_id {
                        if accepted_personas.contains(&id) {
                            entry.endorsed_active.insert(id);
                        }
                    }
                }
            }
            "dissent" => entry.dissent += 1,
            "withdraw" => entry.withdraw += 1,
            _ => return Err(failure("Unknown signed agreement position")),
        }
    }
    Ok(grouped
        .into_iter()
        .map(|(agreement, acc)| {
            (
                agreement,
                PositionSummary {
                    endorse: acc.endorse,
                    dissent: acc.dissent,
                    withdraw: acc.withdraw,
                    endorsed_accepted_participants: acc.endorsed_active.len(),
                },
            )
        })
        .collect())
}

/// Page through actual version writes. Repeated notifications do not create extra signatories.
pub fn inspect(db: &Connection, work: &str, reader: &Contact, query: &Lookup) -> Result<Value> {
    let brief = store::required(db, "work", work)?;
    if query.page_size == 0 {
        return Err(failure("Page size must be positive"));
    }
    let brief_ref = brief.reference.handle();
    let accepted_personas = accepted_active_personas(db, work)?;
    let mut report =
        json!({"work":work,"brief":brief_ref,"ended":brief.body["phase"] == "dissolved"});
    let kind = if let Some(reference) = &query.edition {
        let record = edition(db, work, reference)?;
        let current_brief = record.body["brief"].as_str() == Some(brief_ref.as_str());
        let summary = position_summary(db, reference, &accepted_personas)?;
        report["reference"] = json!(reference);
        report["latest"] = json!(store::required(db, "agreement", &record.reference.id)?
            .reference
            .handle());
        report["record"] = record.body;
        report["current_brief"] = json!(current_brief);
        report["positions"] = summary.counts_json();
        report["status"] = json!(summary.status(accepted_personas.len(), current_brief));
        report["endorsement_summary"] =
            summary.endorsement_summary_json(accepted_personas.len(), current_brief);
        report["your_position"] = json!(store::head(
            db,
            "agreement_position",
            &position_id(reference, reader)?
        )?);
        "agreement_position"
    } else {
        "agreement"
    };
    const FILTER: &str = "FROM versions v JOIN objects o ON o.digest=v.digest
        JOIN heads h USING(kind,id) LEFT JOIN invocations i ON v.invocation=i.id
        WHERE v.kind=?1 AND (NOT ?4 OR v.revision=h.revision)
        AND json_valid(CAST(o.bytes AS TEXT))
        AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.work') END=?2
        AND (?3 IS NULL OR CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.agreement') END=?3)";
    let total: i64 = {
        let mut count_stmt = db.prepare_cached(&format!("SELECT count(*) {FILTER}"))?;
        count_stmt.query_row(params![kind, work, query.edition, query.latest_only], |r| {
            r.get(0)
        })?
    };
    let summaries_by_agreement = if query.edition.is_none() && total > 0 {
        position_summaries_for_work(db, work, &accepted_personas)?
    } else {
        BTreeMap::new()
    };
    let empty_summary = PositionSummary::default();
    let page_rows = {
        let mut stmt = db.prepare_cached(&format!(
            "SELECT v.id,v.revision,v.digest,v.created,h.revision,v.invocation,i.actor,i.work {FILTER}
            ORDER BY v.rowid DESC LIMIT ?5 OFFSET ?6"
        ))?;
        let collected = stmt
            .query_map(
                params![
                    kind,
                    work,
                    query.edition,
                    query.latest_only,
                    i64::try_from(query.page_size).unwrap_or(i64::MAX),
                    i64::try_from(query.offset).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    let mut items = Vec::with_capacity(page_rows.len());
    for (id, revision, digest, created, head_revision, call, inv_actor, inv_work) in page_rows {
        let body: Value = store::object(db, &digest)?;
        let author = &body["author"];
        let authored = match &call {
            Some(_) => {
                author["kind"] == "persona"
                    && inv_actor.as_deref() == author["id"].as_str()
                    && inv_work.as_deref() == Some(work)
            }
            None => {
                author["kind"] == "operator"
                    && author["id"]
                        .as_str()
                        .is_some_and(|id| !id.trim().is_empty())
            }
        };
        if !authored {
            return Err(failure(
                "Agreement author differs from the source of its recorded version",
            ));
        }
        let item_ref = format!("{kind}:{id}@{revision}");
        let mut item = json!({"reference":item_ref,"revision":revision,"latest":revision == head_revision,
            "author":author,"brief":body["brief"],"at_unix":created,"decision":call});
        if query.edition.is_some() {
            item["position"] = body["position"].clone();
            item["reason"] = body["reason"].clone();
            item["previous"] = body["previous"].clone();
        } else {
            let current_brief = body["brief"].as_str() == Some(brief_ref.as_str());
            let summary = summaries_by_agreement
                .get(&item_ref)
                .unwrap_or(&empty_summary);
            item["title"] = body["title"].clone();
            item["scope"] = body["scope"].clone();
            item["current_brief"] = json!(current_brief);
            item["positions"] = summary.counts_json();
            item["status"] = json!(summary.status(accepted_personas.len(), current_brief));
            item["endorsement_summary"] =
                summary.endorsement_summary_json(accepted_personas.len(), current_brief);
            item["full_terms_supplied"] = json!(false);
            item["terms_via"] = json!("work.agreements");
            if let Some(terms) = body["terms"].as_str() {
                item["total_bytes"] = json!(terms.len());
            }
        }
        items.push(item);
    }
    report["items"] = json!(items);
    report["total"] = json!(total);
    report["offset"] = json!(query.offset);
    Ok(report)
}
