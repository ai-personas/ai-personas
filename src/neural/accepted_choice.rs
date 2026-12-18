//! Bind an operation or published event to the exact ordinary decision that produced it.
use super::Result;
use crate::neural::{
    agreements, asset_feedback, failure, handoff, operations, protocol::Operation,
    provider_evidence, relationships, store, tools, tray,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

fn collect_value_alias_refs(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(s) if s.starts_with('$') && s.len() > 1 => {
            out.insert(s[1..].to_owned());
        }
        Value::Array(a) => {
            for v in a {
                collect_value_alias_refs(v, out);
            }
        }
        Value::Object(m) => {
            for (key, v) in m {
                if key == "parameters" {
                    continue;
                }
                if operations::RESOLVABLE_OBJECT_KEYS.contains(&key.as_str()) {
                    collect_value_alias_refs(v, out);
                } else if v.is_object() {
                    collect_value_alias_refs(v, out);
                } else if let Value::Array(items) = v {
                    for item in items.iter().filter(|item| item.is_object()) {
                        collect_value_alias_refs(item, out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_operation_alias_refs(raw: &Value) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let tool = raw["tool"].as_str().unwrap_or("");
    let input = &raw["input"];
    if matches!(tool, "command.run" | "command.local") {
        if let Some(delivery) = input.get("receiving").and_then(|s| s.get("delivery")) {
            collect_value_alias_refs(delivery, &mut refs);
        }
        if let Some(files) = input.get("files").and_then(Value::as_object) {
            for reference in files.values() {
                collect_value_alias_refs(reference, &mut refs);
            }
        }
        if let Some(stdin) = input.get("stdin") {
            collect_value_alias_refs(stdin, &mut refs);
        }
    } else if tool == "command.install" {
        if let Some(source) = input.get("source") {
            collect_value_alias_refs(source, &mut refs);
        }
    } else {
        collect_value_alias_refs(input, &mut refs);
    }
    refs
}

fn can_bind_same_turn_alias(raw: &Value) -> bool {
    raw["tool"].as_str().is_some_and(operations::returns_alias)
}

/// Mirror `operations::adopt`'s stable topological `$id` ordering (Kahn's
/// algorithm with a min-heap on original ordinal) so proof replay inspects
/// operations in the exact producer-first order in which they were adopted.
fn execution_order(ops: &[Value]) -> Result<Vec<usize>> {
    let n = ops.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }
    let mut id_to_index: BTreeMap<&str, Option<usize>> = BTreeMap::new();
    for (idx, op) in ops.iter().enumerate() {
        if let Some(id) = op["id"].as_str().filter(|s| !s.trim().is_empty()) {
            id_to_index
                .entry(id)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(idx));
        }
    }
    let first_leave_idx = ops.iter().position(|op| op["tool"] == "work.leave");
    let mut adj = vec![Vec::<usize>::new(); n];
    let mut indegree = vec![0usize; n];
    for (consumer_idx, raw) in ops.iter().enumerate() {
        for ref_name in collect_operation_alias_refs(raw) {
            let Some(&Some(producer_idx)) = id_to_index.get(ref_name.as_str()) else {
                continue;
            };
            if producer_idx == consumer_idx {
                continue;
            }
            if !can_bind_same_turn_alias(&ops[producer_idx]) {
                continue;
            }
            if first_leave_idx
                .is_some_and(|leave_idx| producer_idx > leave_idx && consumer_idx <= leave_idx)
            {
                continue;
            }
            adj[producer_idx].push(consumer_idx);
            indegree[consumer_idx] += 1;
        }
    }
    let mut heap = BinaryHeap::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(idx));
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(Reverse(idx)) = heap.pop() {
        order.push(idx);
        for &next in &adj[idx] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                heap.push(Reverse(next));
            }
        }
    }
    if order.len() != n {
        return Err(failure("Cyclic same-turn $id dependency among operations"));
    }
    Ok(order)
}

/// Compare a queued document effect with its exact position in the accepted
/// response. A source or attached file may name an earlier synchronous result.
pub(super) fn matches_document_effect(
    db: &Connection,
    accepted: &provider_evidence::Accepted,
    event: i64,
    ordinal: usize,
    queued: &Value,
) -> Result<bool> {
    let Some(ops) = accepted.response["operations"].as_array() else {
        return Ok(false);
    };
    let Some(raw) = ops.get(ordinal) else {
        return Ok(false);
    };
    let Ok(mut op) = serde_json::from_value::<Operation>(raw.clone()) else {
        return Ok(false);
    };
    if queued["id"] != op.id || queued["tool"] != op.tool {
        return Ok(false);
    }
    let Ok(order) = execution_order(ops) else {
        return Ok(false);
    };
    let Some(exec_pos) = order.iter().position(|&idx| idx == ordinal) else {
        return Ok(false);
    };
    let prior_ops = &order[..exec_pos];
    let mut aliases = BTreeMap::new();
    let mut issued = None;
    let files = op.input["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(n, f)| {
            (
                &f["reference"],
                &queued["input"]["resources"][n]["reference"],
            )
        });
    let references =
        std::iter::once((&op.input["reference"], &queued["input"]["reference"])).chain(files);
    for (source, actual) in references {
        let Some(alias) = source.as_str().and_then(|s| s.strip_prefix('$')) else {
            continue;
        };
        if aliases.contains_key(alias) {
            continue;
        }
        let mut earlier = prior_ops
            .iter()
            .map(|&idx| &ops[idx])
            .filter(|o| o["id"] == alias);
        let Some(prior) = earlier.next() else {
            return Ok(false);
        };
        if earlier.next().is_some() {
            return Ok(false);
        }
        let Some(reference) = actual.as_str().filter(|r| r.starts_with("asset:")) else {
            return Ok(false);
        };
        let Some(tool @ ("asset.save" | "asset.register" | "asset.organize")) =
            prior["tool"].as_str()
        else {
            return Ok(false);
        };
        if issued.is_none() {
            let s = &accepted.snapshot;
            issued = Some(Choice::recorded(db, &s.actor, &s.invocation)?);
        }
        let choice = issued.as_ref().unwrap();
        let (writer, receipt, seq) = choice.operation(db, tool, "reference", actual)?;
        if seq >= event
            || writer.id != alias
            || !choice.issued_alias(db, &writer, &store::exact(db, reference)?, &receipt)?
        {
            return Ok(false);
        }
        aliases.insert(alias.to_owned(), reference.to_owned());
    }
    Ok(operations::resolve_operation(&mut op, &aliases).is_ok()
        && serde_json::to_value(op)? == *queued)
}

/// Verify the exact arguments and position of an outbox operation, including
/// any references resolved earlier in the accepting transaction.
pub(super) fn matches_effect(
    db: &Connection,
    accepted: &provider_evidence::Accepted,
    ordinal: usize,
    queued: &Value,
) -> Result<bool> {
    let Some(raw) = accepted.response["operations"].get(ordinal) else {
        return Ok(false);
    };
    let mut op: Operation = serde_json::from_value(raw.clone())?;
    if op.id != queued["id"] || op.tool != queued["tool"] {
        return Ok(false);
    }
    if operations::resolve_operation(&mut op.clone(), &BTreeMap::new()).is_err() {
        let s = &accepted.snapshot;
        let choice = Choice::recorded(db, &s.actor, &s.invocation)?;
        let aliases = choice.aliases_before(db, ordinal)?;
        operations::resolve_operation(&mut op, &aliases)?;
    }
    Ok(serde_json::to_value(op)? == *queued)
}

#[derive(Clone, Copy)]
enum ResultMatch<'a> {
    Field(&'a str, &'a Value),
    Sequence(i64),
}

pub(super) struct Choice {
    pub accepted: provider_evidence::Accepted,
    first: i64,
    last: Option<i64>,
}

impl Choice {
    pub(super) fn load(db: &Connection, owner: &str, work: &str, call: &str) -> Result<Self> {
        let choice = Self::recorded(db, owner, call)?;
        let s = &choice.accepted.snapshot;
        if s.work != work || s.model.is_none() || tray::has_context_recovery(&s.data) {
            return Err(failure(
                "This action has no accepted ordinary decision in the request’s activity",
            ));
        }
        Ok(choice)
    }

    /// An issued-edition check can also inspect actions taken during context
    /// recovery; their materials come from operations, not inferred reads.
    pub(super) fn recorded(db: &Connection, owner: &str, call: &str) -> Result<Self> {
        Self::from_accepted(db, provider_evidence::accepted(db, owner, call, true)?)
    }

    pub(super) fn from_accepted(db: &Connection, accepted: provider_evidence::Accepted) -> Result<Self> {
        let s = &accepted.snapshot;
        let (owner, work, call) = (s.actor.as_str(), s.work.as_str(), s.invocation.as_str());
        let mut first = s.observation_through.unwrap_or(s.cursor);
        let mut last = None;
        if s.development_version >= 2 || store::head(db, "decision_effects", call)?.is_some() {
            let effects = store::exact(db, &format!("decision_effects:{call}@1"))?;
            let source: String = db.query_row(
                "SELECT response FROM invocations WHERE id=?1",
                [call],
                |r| r.get(0),
            )?;
            if !store::written_by(db, &effects, call)?
                || effects.body["owner"] != owner
                || effects.body["work"] != work
                || effects.body.get("model").is_none_or(|v| *v != serde_json::json!(s.model))
                || effects.body["response"] != format!("object:{source}")
            {
                return Err(failure(
                    "The original decision’s effects have different attribution",
                ));
            }
            first = effects.body["first_event_exclusive"]
                .as_i64()
                .ok_or_else(|| failure("Missing decision event boundary"))?;
            last = Some(
                effects.body["last_event"]
                    .as_i64()
                    .ok_or_else(|| failure("Missing decision event boundary"))?,
            );
        }
        Ok(Self {
            accepted,
            first,
            last,
        })
    }

    pub(super) fn contains(&self, sequence: i64) -> bool {
        sequence > self.first && self.last.is_none_or(|last| sequence <= last)
    }

    pub(super) fn finished_before(&self, sequence: i64) -> bool {
        self.last.is_some_and(|last| last < sequence)
    }

    /// Resolve issued handles in the accepted operation order. Each result
    /// must be the unique synchronous event for that operation in this call.
    pub(super) fn operation(
        &self,
        db: &Connection,
        tool: &str,
        field: &str,
        expected: &Value,
    ) -> Result<(Operation, Value, i64)> {
        self.match_operation(db, tool, ResultMatch::Field(field, expected))
    }

    pub(super) fn at_result(&self, db: &Connection, tool: &str, seq: i64) -> Result<(Operation, Value, i64)> {
        self.match_operation(db, tool, ResultMatch::Sequence(seq))
    }

    fn match_operation(&self, db: &Connection, tool: &str, by: ResultMatch<'_>) -> Result<(Operation, Value, i64)> {
        let (found, _) = self.resolve_prefix(db, None, Some((tool, by)))?;
        found.ok_or_else(|| {
            failure("The accepted operation and its retained result do not identify this event")
        })
    }

    pub(super) fn aliases_before(
        &self,
        db: &Connection,
        ordinal: usize,
    ) -> Result<BTreeMap<String, String>> {
        let (_, aliases) = self.resolve_prefix(db, Some(ordinal), None)?;
        Ok(aliases)
    }

    /// The accepting transaction replaced aliases with earlier synchronous
    /// results in stable topological `$id` dependency order. Replay that exact
    /// substitution, not the operation in today's outbox.
    fn resolve_prefix(
        &self,
        db: &Connection,
        stop_before_ordinal: Option<usize>,
        wanted: Option<(&str, ResultMatch<'_>)>,
    ) -> Result<(Option<(Operation, Value, i64)>, BTreeMap<String, String>)> {
        let s = &self.accepted.snapshot;
        let mut q = db.prepare("SELECT seq,digest FROM events WHERE invocation=?1 AND work=?2 AND actor=?3 AND target=?3 AND kind='tool_result' ORDER BY seq")?;
        let mut rows = q.query(params![s.invocation, s.work, s.actor])?;
        let mut results = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let seq = row.get(0)?;
            if !self.contains(seq) {
                continue;
            }
            let event: Value = store::object(db, &row.get::<_, String>(1)?)?;
            let Some(id) = event["operation"].as_str() else {
                continue;
            };
            if !event["effect"].is_null() || event["context"] != "complete" {
                continue;
            }
            if !wanted.is_some_and(|(tool, _)| event["tool"] == tool)
                && !event["tool"]
                    .as_str()
                    .is_some_and(operations::returns_alias)
            {
                continue;
            }
            results
                .entry(id.to_owned())
                .and_modify(|found| *found = None)
                .or_insert(Some((seq, event)));
        }
        let ops = self.accepted.response["operations"]
            .as_array()
            .ok_or_else(|| failure("Missing accepted operations"))?;
        let order = execution_order(ops)?;
        let limit = match stop_before_ordinal {
            Some(ordinal) => order
                .iter()
                .position(|&idx| idx == ordinal)
                .unwrap_or(order.len()),
            None => order.len(),
        };
        let mut aliases = BTreeMap::new();
        let mut found = None;
        let mut preceding = self.first;
        for &idx in &order[..limit] {
            let raw = &ops[idx];
            let Some((seq, receipt)) = raw["id"]
                .as_str()
                .and_then(|id| results.get(id))
                .and_then(Option::as_ref)
            else {
                continue;
            };
            if receipt["tool"] != raw["tool"] || *seq <= preceding {
                return Err(failure("Operation receipts differ from the accepted order"));
            }
            preceding = *seq;
            let digest = receipt["result"]
                .as_str()
                .and_then(|v| v.strip_prefix("object:"))
                .ok_or_else(|| failure("Missing immutable operation result"))?;
            let result: Value = store::object(db, digest)?;
            let mut op: Operation = serde_json::from_value(raw.clone())?;
            let selected = wanted.is_some_and(|(tool, by)| op.tool == tool && match by {
                ResultMatch::Field(field, expected) => result.get(field) == Some(expected),
                ResultMatch::Sequence(sequence) => *seq == sequence,
            });
            if let Err(error) = operations::resolve_operation(&mut op, &aliases) {
                if selected {
                    return Err(error);
                }
                continue;
            }
            if selected {
                if found.is_some() {
                    return Err(failure(
                        "Competing operations claim the same published event",
                    ));
                }
                found = Some((op.clone(), result.clone(), *seq));
            }
            if operations::returns_alias(&op.tool) {
                if let Some(reference) = result["reference"].as_str() {
                    let record = store::exact(db, reference)?;
                    if self.issued_alias(db, &op, &record, &result)? {
                        aliases.insert(op.id, reference.to_owned());
                    }
                }
            }
        }
        Ok((found, aliases))
    }

    pub(super) fn issued_alias(
        &self,
        db: &Connection,
        op: &Operation,
        record: &store::Record,
        result: &Value,
    ) -> Result<bool> {
        Self::matches_edition(db, &self.accepted, op, record, result)
    }

    pub(super) fn matches_edition(
        db: &Connection,
        accepted: &provider_evidence::Accepted,
        op: &Operation,
        record: &store::Record,
        result: &Value,
    ) -> Result<bool> {
        let snapshot = &accepted.snapshot;
        if result["reference"] != record.reference.handle()
            || !store::written_by(db, record, &snapshot.invocation)?
        {
            return Ok(false);
        }
        let b = &record.body;
        Ok(match op.tool.as_str() {
            "asset.save" | "asset.register" => {
                let (blob, path, cues, qualifications) = if op.tool == "asset.save" {
                    let Ok(parsed) = serde_json::from_value::<tools::Save>(op.input.clone()) else {
                        return Ok(false);
                    };
                    (
                        crate::store::sha256_bytes(parsed.text.as_bytes()),
                        parsed.path,
                        parsed.cues,
                        parsed.qualifications,
                    )
                } else {
                    let Ok(parsed) = serde_json::from_value::<tools::Register>(op.input.clone())
                    else {
                        return Ok(false);
                    };
                    let r = parsed.reference.as_str();
                    let matches = if let Some(witness) = result.get("previous_capture") {
                        !snapshot.supplied_references.iter().any(|s| s == r)
                            && operations::capture::previous(db, snapshot, r)?.as_ref()
                                == Some(witness)
                    } else {
                        snapshot.supplied_references.iter().any(|s| s == r)
                    };
                    if !matches || result["registered_from"] != r {
                        return Ok(false);
                    }
                    let Some(blob) = r.strip_prefix("object:").map(str::to_owned) else {
                        return Ok(false);
                    };
                    (blob, parsed.path, parsed.cues, parsed.qualifications)
                };
                record.reference.kind == "asset"
                    && b["owner"] == snapshot.actor
                    && b["work"] == snapshot.work
                    && b["origin_decision"] == snapshot.invocation
                    && b["origin_operation"] == op.id
                    && b["last_content_author"] == snapshot.actor
                    && b["created_by"].is_string()
                    && b["path"] == path
                    && b["qualifications"] == json!(qualifications)
                    && b["cues"] == json!(cues)
                    && b["blob"] == blob
                    && result["blob"] == blob
                    && result["bytes"].as_u64()
                        == Some(store::file_size(db, b["path"].as_str().unwrap_or("this file"), &blob)?)
                    && super::asset_history::proof::metadata(
                        db,
                        record,
                        op,
                        snapshot.development_version,
                    )?
            }
            "asset.organize" => {
                let r = &record.reference;
                if r.kind != "asset" || r.revision <= 1 {
                    return Ok(false);
                }
                let previous = format!("asset:{}@{}", r.id, r.revision - 1);
                let change: tools::AssetMetadata = serde_json::from_value(op.input.clone())?;
                if change.reference != previous {
                    return Ok(false);
                }
                let mut expected = store::exact(db, &previous)?.body;
                if !expected.is_object() {
                    return Ok(false);
                }
                // origin_operation belongs to the last *content* write. The
                // organizer must preserve it, even within that same call.
                operations::apply_organization(
                    &mut expected,
                    &previous,
                    &snapshot.actor,
                    &snapshot.work,
                    &change,
                );
                if let Some(adapted) = change
                    .pegboard
                    .as_ref()
                    .and_then(|m| m.adapted_from.as_deref())
                {
                    let Ok(ancestor) = store::exact(db, adapted) else {
                        return Ok(false);
                    };
                    if ancestor.reference.kind != "asset" || ancestor.reference.handle() != adapted {
                        return Ok(false);
                    }
                    let adapted_from_author = ancestor.body["last_content_author"]
                        .as_str()
                        .or_else(|| ancestor.body["owner"].as_str())
                        .or_else(|| ancestor.body["created_by"].as_str())
                        .unwrap_or("unknown");
                    expected["pegboard_lineage"] = json!({
                        "adapted_from": adapted,
                        "adapted_from_author": adapted_from_author,
                    });
                }
                expected == *b
            }
            "work.outcome" => operations::outcome::matches(db, snapshot, op, record)?,
            "development.update" => {
                record.reference.kind == "development"
                    && b["owner"] == snapshot.actor
                    && b["interpretation"]["question"] == op.input["question"]
            }
            "result.deliver" => {
                let declared: tools::Deliver = serde_json::from_value(op.input.clone())?;
                declared.validate_dispatches()?;
                let mut expected = operations::delivery_body(&declared, snapshot)?;
                // Recording the governing brief began during snapshot format
                // 4. All later formats include it; a missing field on a new
                // issue is not evidence that it was issued without a brief.
                if snapshot.development_version <= 4 && b.get("mandate").is_none() {
                    expected.as_object_mut().unwrap().remove("mandate");
                }
                // `operations.rs` records candid, non-vetoing verification
                // metadata on the stored delivery body when unresolved peer
                // concerns or failed receiving checks exist; strip those
                // DB-derived keys so declared delivery fields are still
                // validated byte-exactly.
                let mut actual = b.clone();
                if let Some(map) = actual.as_object_mut() {
                    map.remove("verification_status");
                    map.remove("unresolved_concerns");
                    map.remove("failed_checks");
                }
                record.reference.kind == "delivery"
                    && result["user_accepted"] == false
                    && actual == expected
            }
            "human.request" | "human.issue_packet" | "human.withdraw" => {
                record.reference.kind == "human_request"
                    && b["requester"] == snapshot.actor
                    && b["work"] == snapshot.work
            }
            "result.review" => record.reference.kind == "package_review",
            "work.handoff" => {
                let Ok(action) = serde_json::from_value::<handoff::Handoff>(op.input.clone())
                else {
                    return Ok(false);
                };
                let r = &record.reference;
                if r.kind != "handoff" || b["work"] != snapshot.work {
                    return Ok(false);
                }
                match action {
                    handoff::Handoff::Offer {
                        outcome,
                        to,
                        reason,
                    } => {
                        r.revision == 1
                            && b["brief"] == snapshot.data["work"]["reference"]
                            && b["state"] == "offered"
                            && b["outcome"] == outcome
                            && b["from"] == snapshot.actor
                            && b["to"] == to
                            && b["reason"] == reason
                            && b["offered_by_decision"] == snapshot.invocation
                            && result["state"] == "offered"
                            && result["responsible"] == snapshot.actor
                    }
                    handoff::Handoff::Answer {
                        offer,
                        accept,
                        reason,
                    } => {
                        let expected_state = if accept { "accepted" } else { "declined" };
                        r.revision > 1
                            && format!("handoff:{}@{}", r.id, r.revision - 1) == offer
                            && b["to"] == snapshot.actor
                            && b["state"] == expected_state
                            && b["answer"]
                                == json!({
                                    "actor": snapshot.actor,
                                    "decision": snapshot.invocation,
                                    "reason": reason,
                                })
                            && result["prior_offer"] == offer
                            && result["state"] == expected_state
                            && result["reason"] == reason
                    }
                    handoff::Handoff::Withdraw { offer, reason } => {
                        r.revision > 1
                            && format!("handoff:{}@{}", r.id, r.revision - 1) == offer
                            && b["from"] == snapshot.actor
                            && b["state"] == "withdrawn"
                            && b["answer"]
                                == json!({
                                    "actor": snapshot.actor,
                                    "decision": snapshot.invocation,
                                    "reason": reason,
                                })
                            && result["prior_offer"] == offer
                            && result["state"] == "withdrawn"
                            && result["reason"] == reason
                    }
                }
            }
            "asset.feedback" => {
                let Ok(feedback) =
                    serde_json::from_value::<asset_feedback::Feedback>(op.input.clone())
                else {
                    return Ok(false);
                };
                let kind = feedback.kind.trim();
                record.reference.kind == "asset_feedback"
                    && record.reference.revision == 1
                    && b["reference"] == record.reference.handle()
                    && b["asset"] == feedback.reference
                    && b["kind"] == kind
                    && b["author"] == snapshot.actor
                    && b["author_kind"] == "persona"
                    && b["work"] == snapshot.work
                    && b["decision"] == snapshot.invocation
                    && b["text"] == feedback.text
                    && b["evidence"] == json!(feedback.evidence)
                    && b["reply_to"] == json!(feedback.reply_to)
                    && result["asset"] == feedback.reference
                    && result["kind"] == kind
            }
            "relationship.record" | "relationship.retire" => {
                record.reference.kind == "relationship"
            }
            "work.propose_agreement" => {
                let Ok(proposal) = serde_json::from_value::<agreements::Proposal>(op.input.clone())
                else {
                    return Ok(false);
                };
                let r = &record.reference;
                let revision_ok = match r.revision {
                    1 => proposal.base.is_none(),
                    n if n > 1 => proposal
                        .base
                        .as_deref()
                        .is_some_and(|base| base == format!("agreement:{}@{}", r.id, n - 1)),
                    _ => false,
                };
                let contact = relationships::Contact::persona(&snapshot.actor);
                let expected = json!({
                    "work": snapshot.work,
                    "brief": proposal.brief,
                    "author": contact,
                    "previous": proposal.base,
                    "title": proposal.title,
                    "scope": proposal.scope,
                    "terms": proposal.terms,
                });
                r.kind == "agreement"
                    && revision_ok
                    && snapshot.data["work"]["reference"] == proposal.brief
                    && *b == expected
            }
            "work.agreement_position" => {
                let Ok(response) = serde_json::from_value::<agreements::Response>(op.input.clone())
                else {
                    return Ok(false);
                };
                let r = &record.reference;
                let contact = relationships::Contact::persona(&snapshot.actor);
                let key = crate::store::sha256_bytes(&serde_json::to_vec(&(
                    response.agreement.as_str(),
                    &contact,
                ))?);
                let revision_ok = match r.revision {
                    1 => response.previous.is_none(),
                    n if n > 1 => response.previous.as_deref().is_some_and(|prev| {
                        prev == format!("agreement_position:{}@{}", r.id, n - 1)
                    }),
                    _ => false,
                };
                let expected = json!({
                    "work": snapshot.work,
                    "brief": snapshot.data["work"]["reference"],
                    "agreement": response.agreement,
                    "author": contact,
                    "position": response.position,
                    "reason": response.reason,
                    "previous": response.previous,
                });
                r.kind == "agreement_position" && r.id == key && revision_ok && *b == expected
            }
            _ => false,
        })
    }
}
