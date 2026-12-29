//! An event someone considered is not necessarily the consequence of the choice
//! that considered it. Recover an earlier *acting* decision from an explicit link.
use super::{metadata, responses_to_call};
use crate::neural::{context::Snapshot, failure, provider_evidence, store, tray, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const MAX_PREVIEW_BYTES: usize = 240;

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn matching_peer_message_endpoint<'a>(
    ops: impl Iterator<Item = &'a Value>,
    parent: &Value,
    text: &str,
) -> Option<Value> {
    let mut matching = ops.filter(|op| {
        parent["kind"] == "message"
            && op["tool"] == "peer.message"
            && op["input"]["text"] == text
            && (op["input"]["to"] == parent["target"]
                || op["input"]["cc"]
                    .as_array()
                    .is_some_and(|cc| cc.iter().any(|recipient| recipient == &parent["target"])))
    });
    let op = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(json!({"kind":"operation","id":op["id"],"tool":op["tool"]}))
}

/// Recover the owner's performed operation, reviewed issue or communication
/// that received a reply. Never infer origin from sequence, wording or names.
/// A reported outcome is not proof of an external effect or a causal verdict.
pub(in crate::neural) fn origin(
    db: &Connection,
    owner: &str,
    work: &str,
    event: &str,
) -> Result<Option<Value>> {
    let item = super::locate(db, Some(owner), event)?;
    let meta = item.metadata();
    if meta["work"] != work {
        return Ok(None);
    }
    let body = |m: &Value| -> Result<Value> {
        store::object(
            db,
            m["source"]
                .as_str()
                .and_then(|s| s.strip_prefix("object:"))
                .ok_or_else(|| failure("Missing event body"))?,
        )
    };
    let envelope = body(&meta)?;
    let check = if meta["kind"] == "delivery_check"
        && (meta["target"] == owner || meta["target"] == "*")
    {
        let linked = super::receiving::link(db, &item, &envelope)?;
        (linked.issuer == owner).then_some(linked)
    } else {
        None
    };
    let review = if meta["kind"] == "package_review" {
        super::finding_on_issue(db, owner, &item)?
    } else { None };
    let report = if meta["kind"] == "user_message" && meta["target"] == owner && meta["invocation"].is_null()
        && envelope["human_request"].is_string() && envelope["reply_to"].is_string() {
        Some(crate::neural::human_requests::report_source(db, owner, work, event, &envelope)?)
    } else { None };
    let (call, parent) =
        if let Some((call, _)) = &report {
            (Some(call.clone()), None)
        } else if let Some(link) = &review {
            (Some(link.edition.issue.invocation.clone()), None)
        } else if let Some(check) = &check {
            (Some(check.call.clone()), None)
        } else if meta["kind"] == "tool_result" && meta["actor"] == owner && meta["target"] == owner {
            (meta["invocation"].as_str().map(str::to_owned), None)
        } else if matches!(
            meta["kind"].as_str(),
            Some("message" | "user_message" | "reply" | "requester_message")
        ) && meta["target"] == owner
            && (meta["actor"] != owner || meta["invocation"].is_null())
        {
            let Some(r) = envelope["reply_to"].as_str() else {
                return Ok(None);
            };
            let parent = metadata(db, Some(owner), r)?;
            let peer = meta["invocation"].is_string();
            if parent["actor"] != owner
                || parent["work"] != work
                || !matches!(parent["kind"].as_str(), Some("message" | "reply"))
                || (peer
                    && parent["target"] != meta["actor"]
                    && !(parent["kind"] == "message" && parent["target"] == "*"))
                || (!peer && parent["target"] != "user")
            {
                return Ok(None);
            }
            (
                parent["invocation"].as_str().map(str::to_owned),
                Some(parent),
            )
        } else {
            return Ok(None);
        };
    let Some(call) = call else { return Ok(None) };
    let seq = event
        .strip_prefix("experience:event-")
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|n| n.parse::<i64>().ok())
        .ok_or_else(|| failure("Missing canonical observation sequence"))?;
    if let Some(p) = &parent {
        if !responses_to_call(db, owner, work, &call)?.iter().any(|r| {
            r["experience"] == event
                && r["relation"] == "direct_reply"
                && r["target"] == p["reference"]
        }) {
            return Ok(None);
        }
    }
    // A preparatory receipt, another actor's decision or a pending operation is
    // not an ordinary behavioral episode. Do not read the reasoning trace.
    let accepted = provider_evidence::accepted(db, owner, &call, true)?;
    let s = &accepted.snapshot;
    let r = &accepted.response;
    if s.work != work || s.model.is_none() || tray::has_context_recovery(&s.data) {
        return Ok(None);
    }
    let choice = format!("experience:{call}@1");
    let Some(boundary) = store::head(db, "decision_effects", &call)? else {
        return Ok(None);
    };
    if !store::written_by(db, &boundary, &call)?
        || boundary.body["owner"] != owner
        || boundary.body["work"] != work
        || boundary.body["response"] != metadata(db, Some(owner), &choice)?["source"]
        || ((parent.is_some() || check.is_some() || review.is_some() || report.is_some())
            && boundary.body["last_event"]
                .as_i64()
                .is_none_or(|n| n >= seq))
    {
        return Ok(None);
    }
    let ops = r["operations"].as_array().into_iter().flatten();
    let (relation, performed) = if let Some((_, performed)) = report {
        ("outside_report", performed)
    } else if let Some(link) = review {
        (link.relation, json!({"endpoint":{"kind":"operation","id":link.edition.operation,"tool":"result.deliver"},
            "delivery":link.edition.issue.record.reference.handle(),"review":link.review,"reviewed_by":meta["actor"]}))
    } else if let Some(check) = check {
        ("receiving_check", json!({"endpoint":{"kind":"operation","id":check.operation,"tool":"result.deliver"},
            "delivery":check.edition,"checked_by":meta["actor"],"checking_work":envelope["checking_work"],"receipt":envelope["receipt"]}))
    } else if let Some(p) = parent {
        let wrote = body(&p)?;
        let Some(text) = wrote["text"].as_str() else {
            return Ok(None);
        };
        let sent = p["reference"]
            .as_str()
            .and_then(|v| v.strip_prefix("experience:event-"))
            .and_then(|v| v.strip_suffix("@1"))
            .and_then(|n| n.parse::<i64>().ok());
        if !sent.is_some_and(|n| {
            boundary.body["first_event_exclusive"]
                .as_i64()
                .is_some_and(|first| first < n)
                && boundary.body["last_event"]
                    .as_i64()
                    .is_some_and(|last| n <= last)
        }) {
            return Ok(None);
        }
        let endpoint = if p["kind"] == "reply" && r["reply"] == text {
            json!({"kind":"reply"})
        } else {
            let Some(endpoint) = matching_peer_message_endpoint(ops.clone(), &p, text) else {
                return Ok(None);
            };
            endpoint
        };
        let (words_preview, words_truncated) = truncate_utf8(text, MAX_PREVIEW_BYTES);
        let mut details = json!({
            "endpoint": endpoint,
            "sent": p["reference"],
            "recipient": p["target"],
            "words": words_preview,
        });
        if words_truncated {
            details["truncated"] = json!(true);
        }
        ("direct_reply", details)
    } else {
        let Some(op) = ops
            .clone()
            .find(|op| op["id"] == envelope["operation"] && op["tool"] == envelope["tool"])
        else {
            return Ok(None);
        };
        let occurrences: i64 = {
            let mut stmt = db.prepare_cached(
                "SELECT count(*) FROM events e JOIN objects b ON e.digest=b.digest
                 WHERE e.invocation=?1 AND e.kind='tool_result'
                   AND CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.operation') END=?2",
            )?;
            stmt.query_row(params![call, op["id"].as_str()], |r| r.get(0))?
        };
        if occurrences != 1 || envelope["effect"].is_string() != crate::neural::tools::is_external(op["tool"].as_str().unwrap_or("")) {
            return Ok(None);
        }
        // A late external result must match the exact dispatched operation and
        // retained result. In-transaction tool receipts lie inside its effect boundary.
        if let Some(effect) = envelope["effect"].as_str() {
            if boundary.body["last_event"]
                .as_i64()
                .is_none_or(|n| n >= seq)
            {
                return Ok(None);
            }
            let queued: Option<(i64, String)> = {
                let mut stmt = db.prepare_cached(
                    "SELECT ordinal,operation FROM outbox
                     WHERE id=?1 AND invocation=?2 AND actor=?3 AND work=?4 AND state='completed' AND 'object:'||result=?5",
                )?;
                stmt.query_row(
                    params![effect, call, owner, work, envelope["result"].as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
            };
            let Some((ordinal,digest)) = queued else { return Ok(None); };
            let command: Value = store::object(db, &digest)?;
            if command["id"] != op["id"] || command["tool"] != op["tool"] ||
                !crate::neural::accepted_choice::matches_effect(db, &accepted, usize::try_from(ordinal)?, &command)? {
                return Ok(None);
            }
        } else if !(boundary.body["first_event_exclusive"]
            .as_i64()
            .is_some_and(|n| n < seq)
            && boundary.body["last_event"]
                .as_i64()
                .is_some_and(|n| seq <= n))
        {
            return Ok(None);
        }
        (
            "operation_result",
            json!({"endpoint":{"kind":"operation","id":op["id"],"tool":op["tool"]}}),
        )
    };
    let (judgment_before, judgment_truncated) = match r["work"]["reason"].as_str() {
        Some(reason) => {
            let (preview, truncated) = truncate_utf8(reason, MAX_PREVIEW_BYTES);
            (json!(preview), truncated)
        }
        None => (r["work"]["reason"].clone(), false),
    };
    let words_truncated = performed.get("truncated") == Some(&json!(true));
    let basis = if tray::is_contextual_basis(&s.data) {
        "contextual"
    } else {
        "baseline"
    };
    let mut view = json!({"decision":choice,"outcome":event,"relation":relation,"owner":owner,"work":work,"performed":performed,
        "judgment_before":judgment_before,"character_then":{"model":s.model,"epoch":s.epoch,"basis":basis},
        "source_response":boundary.body["response"],"response_binding":accepted.binding});
    if judgment_truncated || words_truncated {
        view["truncated"] = json!(true);
    }
    view["return_kind"] = json!(if relation == "outside_report" {
        "request_reported"
    } else if relation == "operator_package_review" {
        "operator_finding_on_edition"
    } else if relation == "peer_package_review" {
        "issued_edition_reviewed"
    } else if relation == "receiving_check" {
        "issued_files_checked"
    } else if relation == "direct_reply" {
        "addressed_response"
    } else if envelope["effect"].is_string() {
        "dispatched_result"
    } else {
        "in_transaction_receipt"
    });
    Ok(Some(view))
}

pub(in crate::neural) fn observed(_s: &Snapshot, _reference: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_peer_message_endpoint_attributes_direct_and_cc_recipients() {
        let ops = [json!({
            "id": "msg1",
            "tool": "peer.message",
            "input": {
                "to": "bob",
                "cc": ["carol", "dave"],
                "text": "Please review section 2"
            }
        })];

        let direct_parent = json!({"kind": "message", "target": "bob"});
        assert_eq!(
            matching_peer_message_endpoint(ops.iter(), &direct_parent, "Please review section 2"),
            Some(json!({"kind": "operation", "id": "msg1", "tool": "peer.message"}))
        );

        let cc_parent = json!({"kind": "message", "target": "carol"});
        assert_eq!(
            matching_peer_message_endpoint(ops.iter(), &cc_parent, "Please review section 2"),
            Some(json!({"kind": "operation", "id": "msg1", "tool": "peer.message"}))
        );

        let unrelated_parent = json!({"kind": "message", "target": "eve"});
        assert_eq!(
            matching_peer_message_endpoint(ops.iter(), &unrelated_parent, "Please review section 2"),
            None
        );

        // Duplicate identical ops targeting the same CC recipient remain ambiguous (None).
        let duplicate_ops = [
            ops[0].clone(),
            json!({
                "id": "msg2",
                "tool": "peer.message",
                "input": {
                    "to": "frank",
                    "cc": ["carol"],
                    "text": "Please review section 2"
                }
            }),
        ];
        assert_eq!(
            matching_peer_message_endpoint(
                duplicate_ops.iter(),
                &cc_parent,
                "Please review section 2"
            ),
            None
        );
    }
}
