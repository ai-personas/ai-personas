//! A persona's revisable, directional accounts of its own interactions.
mod encounters;
mod trace;
pub use trace::trace;

use super::{context::Snapshot, development, failure, store, tray, Result};
use clap::{Args, ValueEnum};
use encounters::Direction;
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    ValueEnum,
    Deserialize,
    Serialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Persona,
    Operator,
}

#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Args, Deserialize, Serialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct Contact {
    /// The counterpart's role. A named local operator and a persona can have the same name.
    #[arg(long)]
    pub kind: Kind,
    /// Exact persona ID or operator name.
    #[arg(long = "with")]
    pub id: String,
}

impl Contact {
    pub fn persona(id: &str) -> Self {
        Self {
            kind: Kind::Persona,
            id: id.into(),
        }
    }
    pub fn operator(id: &str) -> Self {
        Self {
            kind: Kind::Operator,
            id: id.into(),
        }
    }
    fn key(&self, observer: &str) -> Result<String> {
        Ok(crate::store::sha256_bytes(&serde_json::to_vec(&(
            observer, self,
        ))?))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub counterpart: Contact,
    /// Omit to create. To revise or reopen, read the current relationship revision and provide its exact reference.
    #[serde(default)]
    pub base: Option<String>,
    /// Your own reading of the exchanges.
    pub interpretation: String,
    /// The circumstances where this applies and what remains uncertain.
    pub scope: String,
    /// Exact owner-visible experiences whose bodies you saw. Include an interaction with this counterpart.
    pub evidence: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Retire {
    /// Exact current relationship revision you read.
    pub base: String,
    pub reason: String,
}

#[derive(Clone, Debug, Args, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Page {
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
impl Default for Page {
    fn default() -> Self {
        Self {
            offset: 0,
            page_size: page_size(),
        }
    }
}
impl Page {
    fn validate(&self) -> Result<()> {
        if self.page_size == 0 {
            return Err(failure("Choose a positive page size"));
        }
        Ok(())
    }
    fn contains(&self, position: usize) -> bool {
        position >= self.offset && position - self.offset < self.page_size
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub counterpart: Contact,
    #[serde(flatten)]
    pub page: Page,
    /// Starting offset in the note's own revision history.
    #[serde(default)]
    pub revision_offset: usize,
}

fn summary(record: &store::Record) -> Value {
    json!({"reference":record.reference.handle(), "revision":record.reference.revision,
        "owner":record.body["owner"], "counterpart":record.body["counterpart"],
        "status":record.body["status"], "work":record.body["work"], "decision":record.body["decision"]})
}

fn notes(db: &Connection, owner: &str) -> Result<Vec<store::Record>> {
    let mut query = db.prepare(
        "SELECT h.id,h.revision,h.digest FROM heads h JOIN objects o ON h.digest=o.digest
        WHERE h.kind='relationship' AND json_valid(CAST(o.bytes AS TEXT))
        AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.owner') END=?1
        ORDER BY h.id",
    )?;
    let rows = query.query_map([owner], |r| {
        Ok(store::Reference {
            kind: "relationship".into(),
            id: r.get(0)?,
            revision: r.get(1)?,
            digest: r.get(2)?,
        })
    })?;
    rows.map(|row| {
        let reference = row?;
        let body = store::object(db, &reference.digest)?;
        Ok(store::Record { reference, body })
    })
    .collect()
}

pub(super) fn disclosure(db: &Connection, owner: &str, peer: &str, handle: &str) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT e.seq FROM events e JOIN invocations i ON i.id=e.invocation AND i.actor=e.actor
         JOIN objects o ON o.digest=e.digest
         WHERE e.actor=?1 AND e.target=?2 AND i.state='accepted'
         AND json_valid(CAST(o.bytes AS TEXT))
         AND ((e.kind='message' AND i.work=e.work)
         OR (e.kind IN ('requester_message','requester_review')
         AND i.work=CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.parent') END
         AND e.work=CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.child') END
         AND EXISTS (SELECT 1 FROM events sent
         WHERE sent.work=i.work AND sent.invocation=i.id AND sent.kind IN ('request_message_sent','request_review_sent')
         AND 'experience:event-'||sent.seq||'@1'=CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.sent') END)))
         AND EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN CAST(o.bytes AS TEXT) ELSE '{}' END,'$.references') r WHERE r.type='text' AND r.value=?3)
         ORDER BY e.seq LIMIT 1",params![owner,peer,handle],|row|row.get(0)).optional()?)
}

pub(super) fn read_note(
    db: &Connection,
    reader: Option<&str>,
    record: &store::Record,
    handle: &str,
) -> Result<Value> {
    let owner = record.body["owner"]
        .as_str()
        .ok_or_else(|| failure("Relationship note lacks its observer"))?;
    let counterpart: Contact = serde_json::from_value(record.body["counterpart"].clone())?;
    if record.reference.kind != "relationship"
        || record.reference.handle() != handle
        || record.reference.id != counterpart.key(owner)?
    {
        return Err(failure("Choose an exact relationship revision"));
    }
    if let Some(peer) = reader.filter(|id| *id != owner) {
        let event = disclosure(db, owner, peer, handle)?;
        let seq = event.ok_or_else(|| {
            failure("The observer has not shared this exact relationship revision with you")
        })?;
        return Ok(
            json!({"reference":handle,"record":record.body,"shared_by":owner,"shared_via":format!("experience:event-{seq}@1")}),
        );
    }
    let current = store::required(db, "relationship", &record.reference.id)?;
    Ok(
        json!({"reference":handle,"record":record.body,"current_revision":current.reference.handle()}),
    )
}

/// The observer can share any exact edition. A reader can cite it back to
/// the author or to a peer already entitled to read that same edition.
pub(super) fn attachment(db: &Connection, sender: &str, to: &str, reference: &str) -> Result<()> {
    let note = store::exact(db, reference)?;
    read_note(db, Some(sender), &note, reference)?;
    if note.body["owner"] != sender && to != "user" {
        read_note(db,Some(to),&note,reference).map_err(|_|failure("The recipient needs the observer’s own attachment to read this edition. Send your own account of the exchange instead."))?;
    }
    Ok(())
}

fn observed_base(db: &Connection, snapshot: &Snapshot, base: &str) -> Result<store::Record> {
    let previous = store::exact(db, base)?;
    if previous.body["owner"] != snapshot.actor {
        return Err(failure(
            "Only the observer may revise or retire this account",
        ));
    }
    let read = read_note(db, Some(&snapshot.actor), &previous, base)?;
    if read["current_revision"] != base {
        return Err(failure(
            "The relationship has a newer revision. Read the current note before revising it.",
        ));
    }
    if !observed(snapshot, base) {
        return Err(failure(
            "Read the current relationship note body before revising it",
        ));
    }
    Ok(previous)
}

fn observed(snapshot: &Snapshot, reference: &str) -> bool {
    if tray::has_context_recovery(&snapshot.data) {
        return false;
    }
    development::observed(snapshot, reference)
        || super::context::supplied_resources(&snapshot.data)
            .iter()
            .any(|r| r.value["reference"] == reference && r.value["record"].is_object())
}

pub(super) fn record(db: &Connection, snapshot: &Snapshot, input: Note) -> Result<Value> {
    let owner = &snapshot.actor;
    encounters::validate_contact(db, owner, &input.counterpart)?;
    if input.interpretation.trim().is_empty() || input.scope.trim().is_empty() {
        return Err(failure(
            "Describe your interpretation and the scope of that observation",
        ));
    }
    let key = input.counterpart.key(owner)?;
    let previous = if let Some(base) = &input.base {
        let p = observed_base(db, snapshot, base)?;
        if p.reference.id != key {
            return Err(failure("The base note concerns a different counterpart"));
        }
        p.reference.revision
    } else {
        if let Some(current) = store::head(db, "relationship", &key)? {
            return Err(failure(format!(
                "A note already exists. Read {} and supply it as base.",
                current.reference.handle()
            )));
        }
        0
    };
    let mut source_material = Vec::new();
    let mut has_encounter = false;
    for source in &input.evidence {
        if !observed(snapshot, source) {
            return Err(failure(format!(
                "Read the exact experience {source} before citing it"
            )));
        }
        let evidence = encounters::evidence(db, owner, &input.counterpart, source)?;
        has_encounter |= evidence["exchanges"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty());
        source_material.push(evidence);
    }
    if !has_encounter {
        return Err(failure("Include an observed exchange or shared contribution involving this exact counterpart. relationship.history lists its experience addresses."));
    }
    let body = json!({"owner":owner,"counterpart":input.counterpart,"status":"current","previous":input.base,
        "interpretation":input.interpretation,"scope":input.scope,"evidence":source_material,
        "work":snapshot.work,"decision":snapshot.invocation});
    let r = store::write(
        db,
        "relationship",
        &key,
        previous,
        &body,
        Some(&snapshot.invocation),
    )?;
    Ok(json!({"reference":r.handle(),"record":body}))
}

pub(super) fn retire(db: &Connection, snapshot: &Snapshot, input: Retire) -> Result<Value> {
    if input.reason.trim().is_empty() {
        return Err(failure(
            "Give your reason for retiring this relationship note",
        ));
    }
    let prev = observed_base(db, snapshot, &input.base)?;
    if prev.body["status"] == "retired" {
        return Err(failure("This relationship note is already retired"));
    }
    let body = json!({"owner":snapshot.actor,"counterpart":prev.body["counterpart"],"status":"retired",
        "previous":input.base,"reason":input.reason,"work":snapshot.work,"decision":snapshot.invocation});
    let r = store::write(
        db,
        "relationship",
        &prev.reference.id,
        prev.reference.revision,
        &body,
        Some(&snapshot.invocation),
    )?;
    Ok(json!({"reference":r.handle(),"record":body}))
}

fn entering_work_id(db: &Connection, owner: &str, data: &Value) -> Result<Option<String>> {
    if let Some(work) = data["work"]["record"]["id"]
        .as_str()
        .or_else(|| data["work"]["id"].as_str())
        .or_else(|| {
            data["work"]["reference"]
                .as_str()
                .and_then(|r| r.strip_prefix("work:"))
                .and_then(|r| r.split_once('@').map(|(id, _)| id))
        })
        .or_else(|| tray::participation(data)["work"].as_str())
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(work.to_owned()));
    }
    for e in tray::new_events(data) {
        if let Some(seq) = e["event"].as_i64() {
            if let Some(work) = db
                .query_row("SELECT work FROM events WHERE seq=?1", [seq], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .filter(|w| !w.is_empty())
            {
                return Ok(Some(work));
            }
        }
    }
    let mut entering_works = Vec::new();
    for part in store::list(db, "participation")? {
        if part.body["persona"].as_str() == Some(owner)
            && part.body["accepted"] != true
            && part.body["declined"] != true
            && part.body["departure"].is_null()
            && part.body["closed_by_activity"].is_null()
        {
            if let Some(work) = part.body["work"].as_str().filter(|s| !s.is_empty()) {
                entering_works.push(work.to_owned());
            }
        }
    }
    if entering_works.len() == 1 {
        Ok(entering_works.into_iter().next())
    } else {
        Ok(None)
    }
}

/// Only offer an address on an occasion involving that counterpart. The
/// observer selects whether to retrieve its own account or any original text.
pub(super) fn cues(
    db: &Connection,
    owner: &str,
    data: &Value,
    entering: bool,
) -> Result<Vec<Value>> {
    let any: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM heads WHERE kind='relationship')",
        [],
        |r| r.get(0),
    )?;
    if !any {
        return Ok(Vec::new());
    }
    let mut applicable = BTreeSet::new();
    if entering {
        for p in tray::peers_or_participants(data) {
            if p["participating"] != false
                && p["declined"] != true
                && p["departure"].is_null()
                && p["closed_by_activity"].is_null()
            {
                if let Some(peer) = p["persona"].as_str() {
                    applicable.insert(Contact::persona(peer));
                }
            }
        }
        if let Some(work_id) = entering_work_id(db, owner, data)? {
            if let Some(operator) = encounters::operator_requester(db, &work_id)? {
                applicable.insert(operator);
            }
        }
    }
    for e in tray::new_events(data) {
        if let Some(seq) = e["event"].as_i64() {
            if let Some(encounter) = encounters::at(db, owner, seq)? {
                applicable.insert(encounter.counterpart);
            }
        }
    }
    let mut found = Vec::new();
    for counterpart in applicable {
        if let Some(note) = store::head(db, "relationship", &counterpart.key(owner)?)? {
            if note.body["status"] == "current" {
                found.push(summary(&note));
            }
        }
    }
    Ok(found)
}

#[derive(Default)]
struct ContactHistory {
    sent: usize,
    received: usize,
    shared: usize,
    works: BTreeSet<String>,
    latest: Option<String>,
    note: Option<Value>,
}

pub fn contacts(db: &Connection, owner: &str, page: &Page) -> Result<Value> {
    contacts_in_work(db, owner, None, page)
}

pub fn contacts_in_work(
    db: &Connection,
    owner: &str,
    work: Option<&str>,
    page: &Page,
) -> Result<Value> {
    page.validate()?;
    store::required(db, "persona", owner)?;
    let mut people = BTreeMap::<Contact, ContactHistory>::new();
    let mut note_map = BTreeMap::<Contact, Value>::new();
    for item in notes(db, owner)? {
        let counterpart: Contact = serde_json::from_value(item.body["counterpart"].clone())?;
        let note_summary = summary(&item);
        if work.is_none() || item.body["work"].as_str() == work {
            people.entry(counterpart.clone()).or_default().note = Some(note_summary.clone());
        }
        note_map.insert(counterpart, note_summary);
    }
    encounters::history(db, owner, |e| {
        if let Some(wid) = work {
            if e.work != wid {
                return Ok(());
            }
        }
        let group = people.entry(e.counterpart.clone()).or_default();
        if group.note.is_none() {
            if let Some(note) = note_map.get(&e.counterpart) {
                group.note = Some(note.clone());
            }
        }
        match e.direction {
            Direction::Received => group.received += 1,
            Direction::Sent => group.sent += 1,
            Direction::SharedInActivity => group.shared += 1,
        }
        group.works.insert(e.work);
        group.latest.get_or_insert(e.reference);
        Ok(())
    })?;
    let total = people.len();
    let items=people.into_iter().skip(page.offset).take(page.page_size).map(|(c,h)|json!({"counterpart":c,
        "sent":h.sent,"received":h.received,"shared_in_activity":h.shared,"activity_count":h.works.len(),
        "latest_encounter":h.latest,"note":h.note})).collect::<Vec<_>>();
    Ok(json!({"observer":owner,"total":total,"offset":page.offset,"items":items}))
}

pub fn history(db: &Connection, owner: &str, query: &History) -> Result<Value> {
    history_in_work(db, owner, None, query)
}

pub fn history_in_work(
    db: &Connection,
    owner: &str,
    work: Option<&str>,
    query: &History,
) -> Result<Value> {
    query.page.validate()?;
    store::required(db, "persona", owner)?;
    encounters::validate_contact(db, owner, &query.counterpart)?;
    let key = query.counterpart.key(owner)?;
    let latest = store::head(db, "relationship", &key)?;
    let revision_count = latest.as_ref().map_or(0, |v| v.reference.revision);
    let mut revisions = Vec::new();
    let first =
        revision_count.saturating_sub(i64::try_from(query.revision_offset).unwrap_or(i64::MAX));
    for revision in (1..=first).rev().take(query.page.page_size) {
        let r = store::exact(db, &format!("relationship:{key}@{revision}"))?;
        revisions.push(summary(&r));
    }
    let mut total = 0;
    let mut items = Vec::new();
    encounters::history(db, owner, |e| {
        if let Some(wid) = work {
            if e.work != wid {
                return Ok(());
            }
        }
        if e.counterpart == query.counterpart {
            if query.page.contains(total) {
                items.push(serde_json::to_value(e)?);
            }
            total += 1;
        }
        Ok(())
    })?;
    Ok(
        json!({"observer":owner,"counterpart":query.counterpart,"current":latest.as_ref().map(summary),
        "revision_count":revision_count,"revision_offset":query.revision_offset,"revisions":revisions,
        "total":total,"offset":query.page.offset,"encounters":items,"bodies_supplied":false}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite_and_accept(db: &Connection, work: &str, actor: &str, by: &str, by_inv: Option<&str>) {
        store::event(db, work, by, actor, "invitation", &json!({"work": work}), by_inv)
            .expect("invite");
        store::event(
            db,
            work,
            actor,
            "*",
            "invitation_response",
            &json!({"accept": true}),
            Some(&format!("inv-acc-{work}-{actor}")),
        )
        .expect("accept");
    }

    #[test]
    fn encounters_classify_cross_activity_delivery_package_review_responsibility_accepted_and_unthreaded_operator_reply()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "requester": "maya"}),
                None,
            )?;
            let snap = store::put(tx, &json!({"work": "w1"}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-req','w1','alice','accepted',?1,1,1)",
                params![snap],
            )?;
            store::write(
                tx,
                "work",
                "w-child",
                0,
                &json!({"id": "w-child", "phase": "open", "requester": "alice"}),
                Some("inv-req"),
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        invite_and_accept(db, "w1", "alice", "maya", None);
        invite_and_accept(db, "w1", "bob", "maya", None);
        invite_and_accept(db, "w1", "carol", "maya", None);
        invite_and_accept(db, "w-child", "bob", "alice", Some("inv-req"));

        // 1. Cross-activity direct delivery from bob -> alice in w-child.
        let direct_deliv_seq = store::event(
            db,
            "w-child",
            "bob",
            "alice",
            "delivery",
            &json!({"reference": "delivery:d-child@1"}),
            Some("inv-b-deliv"),
        )
        .expect("direct delivery");
        let bob_sent = encounters::at(db, "bob", direct_deliv_seq)
            .expect("at bob")
            .expect("bob encounter");
        assert_eq!(bob_sent.counterpart, Contact::persona("alice"));
        assert_eq!(bob_sent.direction, Direction::Sent);
        let alice_rcvd = encounters::at(db, "alice", direct_deliv_seq)
            .expect("at alice")
            .expect("alice encounter");
        assert_eq!(alice_rcvd.counterpart, Contact::persona("bob"));
        assert_eq!(alice_rcvd.direction, Direction::Received);

        // 2. Direct delivery to "user" in operator-opened w1 resolves to operator requester maya.
        let op_deliv_seq = store::event(
            db,
            "w1",
            "bob",
            "user",
            "delivery",
            &json!({"reference": "delivery:d-op@1"}),
            Some("inv-b-op-deliv"),
        )
        .expect("op delivery");
        let bob_op = encounters::at(db, "bob", op_deliv_seq)
            .expect("at bob op")
            .expect("bob op encounter");
        assert_eq!(bob_op.counterpart, Contact::operator("maya"));
        assert_eq!(bob_op.direction, Direction::Sent);

        // 3. Same-activity & cross-activity package_review give reviewer Sent and issuer Received.
        let deliv_ref = store::write(
            db,
            "delivery",
            "d-alice",
            0,
            &json!({"work": "w1", "owner": "alice", "title": "Spec"}),
            Some("inv-a-deliv"),
        )
        .expect("delivery record")
        .handle();
        let rev_ref = store::write(
            db,
            "package_review",
            "rev-1",
            0,
            &json!({"reference": "package_review:rev-1@1", "subject": {"delivery": deliv_ref}}),
            Some("inv-b-rev"),
        )
        .expect("review record")
        .handle();
        let local_rev_seq = store::event(
            db,
            "w1",
            "bob",
            "*",
            "package_review",
            &json!({"reference": rev_ref, "criterion": "fit", "verdict": "supported"}),
            Some("inv-b-rev"),
        )
        .expect("local review event");
        let bob_rev = encounters::at(db, "bob", local_rev_seq)
            .expect("bob rev")
            .expect("bob rev encounter");
        assert_eq!(bob_rev.counterpart, Contact::persona("alice"));
        assert_eq!(bob_rev.direction, Direction::Sent);
        let alice_rev = encounters::at(db, "alice", local_rev_seq)
            .expect("alice rev")
            .expect("alice rev encounter");
        assert_eq!(alice_rev.counterpart, Contact::persona("bob"));
        assert_eq!(alice_rev.direction, Direction::Received);
        let carol_rev = encounters::at(db, "carol", local_rev_seq)
            .expect("carol rev")
            .expect("carol rev encounter");
        assert_eq!(carol_rev.counterpart, Contact::persona("bob"));
        assert_eq!(carol_rev.direction, Direction::SharedInActivity);

        let cross_rev_seq = store::event(
            db,
            "w1",
            "bob",
            "alice",
            "package_review",
            &json!({"reference": rev_ref, "delivery": deliv_ref, "reporting_work": "w-child"}),
            Some("inv-b-xrev"),
        )
        .expect("cross review event");
        let alice_xrev = encounters::at(db, "alice", cross_rev_seq)
            .expect("alice xrev")
            .expect("alice xrev encounter");
        assert_eq!(alice_xrev.counterpart, Contact::persona("bob"));
        assert_eq!(alice_xrev.direction, Direction::Received);

        // 4. responsibility_accepted resolves previous_owner and unowned outcome's original_author.
        let unowned_ref = store::write(
            db,
            "outcome",
            "o-dep",
            0,
            &json!({"work": "w1", "owner": null, "original_author": "alice", "state": "open"}),
            Some("inv-a-dep"),
        )
        .expect("unowned outcome")
        .handle();
        let assume_dep_seq = store::event(
            db,
            "w1",
            "bob",
            "*",
            "responsibility_accepted",
            &json!({"reference": "responsibility_acceptance:r1@1", "unowned_outcome": unowned_ref}),
            Some("inv-b-assume1"),
        )
        .expect("assume dep");
        let bob_dep = encounters::at(db, "bob", assume_dep_seq)
            .expect("bob dep")
            .expect("bob dep encounter");
        assert_eq!(bob_dep.counterpart, Contact::persona("alice"));
        assert_eq!(bob_dep.direction, Direction::Sent);
        let alice_dep = encounters::at(db, "alice", assume_dep_seq)
            .expect("alice dep")
            .expect("alice dep encounter");
        assert_eq!(alice_dep.counterpart, Contact::persona("bob"));
        assert_eq!(alice_dep.direction, Direction::Received);

        let assume_gap_seq = store::event(
            db,
            "w1",
            "bob",
            "*",
            "responsibility_accepted",
            &json!({"reference": "responsibility_acceptance:r2@1", "previous_owner": "alice", "unowned_outcome": "outcome:o-gap@1"}),
            Some("inv-b-assume2"),
        )
        .expect("assume gap");
        let bob_gap = encounters::at(db, "bob", assume_gap_seq)
            .expect("bob gap")
            .expect("bob gap encounter");
        assert_eq!(bob_gap.counterpart, Contact::persona("alice"));
        assert_eq!(bob_gap.direction, Direction::Sent);

        // 5. Unthreaded reply to "user" falls back to operator requester & gives peers SharedInActivity.
        let unthreaded_seq = store::event(
            db,
            "w1",
            "alice",
            "user",
            "reply",
            &json!({"text": "progress update"}),
            Some("inv-a-reply1"),
        )
        .expect("unthreaded reply");
        let alice_unthreaded = encounters::at(db, "alice", unthreaded_seq)
            .expect("alice unthreaded")
            .expect("alice unthreaded encounter");
        assert_eq!(alice_unthreaded.counterpart, Contact::operator("maya"));
        assert_eq!(alice_unthreaded.direction, Direction::Sent);
        let carol_unthreaded = encounters::at(db, "carol", unthreaded_seq)
            .expect("carol unthreaded")
            .expect("carol unthreaded encounter");
        assert_eq!(carol_unthreaded.counterpart, Contact::persona("alice"));
        assert_eq!(carol_unthreaded.direction, Direction::SharedInActivity);

        // 6. Reply to operator-prefixed agreement_proposed strips "operator:" prefix.
        let op_ag_seq = store::event(
            db,
            "w1",
            "operator:maya",
            "*",
            "agreement_proposed",
            &json!({"reference": "agreement:a1@1"}),
            None,
        )
        .expect("op agreement");
        let threaded_seq = store::event(
            db,
            "w1",
            "alice",
            "user",
            "reply",
            &json!({"text": "thanks", "reply_to": format!("experience:event-{op_ag_seq}@1")}),
            Some("inv-a-reply2"),
        )
        .expect("threaded reply");
        let alice_threaded = encounters::at(db, "alice", threaded_seq)
            .expect("alice threaded")
            .expect("alice threaded encounter");
        assert_eq!(alice_threaded.counterpart, Contact::operator("maya"));
        assert_eq!(alice_threaded.direction, Direction::Sent);

        // 7. Newly included KINDS classify cleanly.
        let resume_seq = store::event(
            db,
            "w1",
            "maya",
            "alice",
            "explicit_resume",
            &json!({"reason": "recheck", "previous_participation": "participation:w1/alice@1"}),
            None,
        )
        .expect("explicit_resume");
        let alice_resume = encounters::at(db, "alice", resume_seq)
            .expect("alice resume")
            .expect("resume encounter");
        assert_eq!(alice_resume.counterpart, Contact::operator("maya"));
        assert_eq!(alice_resume.direction, Direction::Received);

        let role_seq = store::event(
            db,
            "w1",
            "operator:maya",
            "*",
            "human_role_changed",
            &json!({"role": "reviewer", "state": "active"}),
            None,
        )
        .expect("human_role_changed");
        let alice_role = encounters::at(db, "alice", role_seq)
            .expect("alice role")
            .expect("role encounter");
        assert_eq!(alice_role.counterpart, Contact::operator("maya"));
        assert_eq!(alice_role.direction, Direction::SharedInActivity);

        let check_seq = store::event(
            db,
            "w1",
            "bob",
            "*",
            "delivery_check",
            &json!({"delivery": deliv_ref, "success": true}),
            Some("inv-b-check"),
        )
        .expect("delivery_check");
        let bob_check = encounters::at(db, "bob", check_seq)
            .expect("bob check")
            .expect("bob check encounter");
        assert_eq!(bob_check.counterpart, Contact::persona("alice"));
        assert_eq!(bob_check.direction, Direction::Sent);
        let alice_check = encounters::at(db, "alice", check_seq)
            .expect("alice check")
            .expect("alice check encounter");
        assert_eq!(alice_check.counterpart, Contact::persona("bob"));
        assert_eq!(alice_check.direction, Direction::Received);
    }

    #[test]
    fn cues_includes_operator_requester_on_entry_and_disclosure_guards_invalid_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "requester": "maya"}),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let op_contact = Contact::operator("maya");
        let key = op_contact.key("alice").expect("key");
        let note_ref = store::write(
            db,
            "relationship",
            &key,
            0,
            &json!({
                "owner": "alice",
                "counterpart": op_contact,
                "status": "current",
                "work": "w0",
                "decision": "inv-0"
            }),
            Some("inv-0"),
        )
        .expect("note")
        .handle();

        // Peer bob invites alice into operator-opened w1 (so new_events only names bob, not maya).
        let inv_seq = store::event(
            db,
            "w1",
            "bob",
            "alice",
            "invitation",
            &json!({"work": "w1"}),
            Some("inv-b1"),
        )
        .expect("peer invite");
        let rel_probe = json!({
            "tray_2_commission": {
                "peers": [],
                "new_events": [{"event": inv_seq}]
            }
        });
        let found = cues(db, "alice", &rel_probe, true).expect("cues");
        assert!(
            found.iter().any(|item| item["reference"] == json!(note_ref)),
            "expected operator requester relationship note in cues on entry, got {found:?}"
        );

        // Non-JSON blob event must not crash disclosure().
        let bad_digest = store::put_bytes(db, "application/octet-stream", b"\xffnot-json")
            .expect("bad blob");
        let snap = store::put(db, &json!({"work": "w1"})).expect("snap");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-a-bad','w1','alice','accepted',?1,1,1)",
            params![snap],
        )
        .expect("inv");
        db.execute(
            "INSERT INTO events(work,actor,target,kind,digest,invocation,created) VALUES('w1','alice','bob','message',?1,'inv-a-bad',1)",
            params![bad_digest],
        )
        .expect("bad event");
        assert_eq!(
            disclosure(db, "alice", "bob", &note_ref).expect("disclosure"),
            None
        );
    }
}
