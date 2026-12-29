//! An event someone considered is not necessarily the consequence of the choice
//! that considered it. Recover an earlier *acting* decision from an explicit link.
use super::{metadata, responses_to_call};
use crate::neural::{
    context::Snapshot, delivery_feedback, failure, provider_evidence, store, tray, Result,
};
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

fn matching_correspond_endpoint<'a>(
    ops: impl Iterator<Item = &'a Value>,
    wrote: &Value,
    text: &str,
) -> Option<Value> {
    let mut matching = ops.filter(|op| {
        matches!(op["tool"].as_str(), Some("work.respond" | "work.correspond"))
            && op["input"]["request"] == wrote["request"]
            && op["input"]["to"] == wrote["to"]
            && op["input"]["text"] == text
    });
    let op = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(json!({"kind":"operation","id":op["id"],"tool":op["tool"]}))
}

fn find_unique_tool_op<'a>(
    ops: impl Iterator<Item = &'a Value>,
    tool: &str,
) -> Option<Value> {
    let mut matching = ops.filter(|op| op["tool"] == tool);
    let op = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(json!({"kind":"operation","id":op["id"],"tool":op["tool"]}))
}

fn find_delivery_operation<'a>(
    db: &Connection,
    call: &str,
    work: &str,
    delivery: &str,
    title: Option<&str>,
    ops: impl Iterator<Item = &'a Value> + Clone,
) -> Result<Option<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT e.digest FROM events e
         WHERE e.invocation=?1 AND e.work=?2 AND e.kind='tool_result'
         ORDER BY e.seq",
    )?;
    let mut matched_id: Option<String> = None;
    let mut ambiguous = false;
    for row in stmt.query_map(params![call, work], |r| r.get::<_, String>(0))? {
        let digest = row?;
        let Ok(ev) = store::object::<Value>(db, &digest) else {
            continue;
        };
        if ev["tool"] != "result.deliver" {
            continue;
        }
        let Some(res_digest) = ev["result"].as_str().and_then(|r| r.strip_prefix("object:"))
        else {
            continue;
        };
        let Ok(res) = store::object::<Value>(db, res_digest) else {
            continue;
        };
        if res["reference"] != delivery {
            continue;
        }
        if let Some(op_id) = ev["operation"].as_str() {
            if matched_id.is_some() {
                ambiguous = true;
            } else {
                matched_id = Some(op_id.to_owned());
            }
        }
    }
    if let Some(op_id) = matched_id.filter(|op_id| {
        !ambiguous
            && ops
                .clone()
                .any(|op| op["id"] == op_id.as_str() && op["tool"] == "result.deliver")
    }) {
        return Ok(Some(op_id));
    }
    let deliver_ops: Vec<&Value> = ops
        .filter(|op| op["tool"] == "result.deliver")
        .collect();
    if let Some(expected_title) = title {
        let titled: Vec<&&Value> = deliver_ops
            .iter()
            .filter(|op| op["input"]["title"].as_str() == Some(expected_title))
            .collect();
        if titled.len() == 1 {
            return Ok(titled[0]["id"].as_str().map(str::to_owned));
        }
    }
    if deliver_ops.len() == 1 {
        return Ok(deliver_ops[0]["id"].as_str().map(str::to_owned));
    }
    Ok(None)
}

fn find_workcell_dispatch_operation<'a>(
    db: &Connection,
    call: &str,
    work: &str,
    task_id: &str,
    brief_digest: &str,
    ops: impl Iterator<Item = &'a Value> + Clone,
) -> Result<Option<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT e.digest FROM events e
         WHERE e.invocation=?1 AND e.work=?2 AND e.kind='tool_result'
         ORDER BY e.seq",
    )?;
    let mut matched_id: Option<String> = None;
    let mut ambiguous = false;
    for row in stmt.query_map(params![call, work], |r| r.get::<_, String>(0))? {
        let digest = row?;
        let Ok(ev) = store::object::<Value>(db, &digest) else {
            continue;
        };
        if ev["tool"] != "workcell.dispatch" {
            continue;
        }
        let Some(res_digest) = ev["result"].as_str().and_then(|r| r.strip_prefix("object:"))
        else {
            continue;
        };
        let Ok(res) = store::object::<Value>(db, res_digest) else {
            continue;
        };
        if res["task_id"] != task_id {
            continue;
        }
        if let Some(op_id) = ev["operation"].as_str() {
            if matched_id.is_some() {
                ambiguous = true;
            } else {
                matched_id = Some(op_id.to_owned());
            }
        }
    }
    if let Some(op_id) = matched_id.filter(|op_id| {
        !ambiguous
            && ops
                .clone()
                .any(|op| op["id"] == op_id.as_str() && op["tool"] == "workcell.dispatch")
    }) {
        return Ok(Some(op_id));
    }
    let dispatch_ops: Vec<&Value> = ops
        .filter(|op| op["tool"] == "workcell.dispatch")
        .collect();
    if dispatch_ops.is_empty() {
        return Ok(None);
    }
    if let Ok(brief) = store::object::<Value>(db, brief_digest) {
        let matched: Vec<&&Value> = dispatch_ops
            .iter()
            .filter(|op| {
                op["input"]["brief"] == brief["brief"]
                    && (brief["title"].is_null() || op["input"]["title"] == brief["title"])
            })
            .collect();
        if matched.len() == 1 {
            return Ok(matched[0]["id"].as_str().map(str::to_owned));
        }
    }
    if dispatch_ops.len() == 1 {
        return Ok(dispatch_ops[0]["id"].as_str().map(str::to_owned));
    }
    Ok(None)
}

fn find_asset_operation<'a>(
    db: &Connection,
    call: &str,
    work: &str,
    asset_ref: &str,
    path: Option<&str>,
    ops: impl Iterator<Item = &'a Value> + Clone,
) -> Result<Option<(String, String)>> {
    let mut stmt = db.prepare_cached(
        "SELECT e.digest FROM events e
         WHERE e.invocation=?1 AND e.work=?2 AND e.kind='tool_result'
         ORDER BY e.seq",
    )?;
    let mut matched: Option<(String, String)> = None;
    let mut ambiguous = false;
    for row in stmt.query_map(params![call, work], |r| r.get::<_, String>(0))? {
        let digest = row?;
        let Ok(ev) = store::object::<Value>(db, &digest) else {
            continue;
        };
        let Some(res_digest) = ev["result"].as_str().and_then(|r| r.strip_prefix("object:"))
        else {
            continue;
        };
        let Ok(res) = store::object::<Value>(db, res_digest) else {
            continue;
        };
        let mentions_asset = res["reference"] == asset_ref
            || res["artifacts"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == asset_ref))
            || [res.get("outputs"), res.get("result").and_then(|r| r.get("outputs"))]
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .any(|outputs| outputs.values().any(|v| v["reference"] == asset_ref));
        if !mentions_asset {
            continue;
        }
        if let (Some(op_id), Some(op_tool)) = (ev["operation"].as_str(), ev["tool"].as_str()) {
            if matched.is_some() {
                ambiguous = true;
            } else {
                matched = Some((op_id.to_owned(), op_tool.to_owned()));
            }
        }
    }
    if let Some((op_id, op_tool)) = matched.filter(|(op_id, op_tool)| {
        !ambiguous
            && ops
                .clone()
                .any(|op| op["id"] == op_id.as_str() && op["tool"] == op_tool.as_str())
    }) {
        return Ok(Some((op_id, op_tool)));
    }
    let asset_ops: Vec<&Value> = ops
        .filter(|op| {
            matches!(
                op["tool"].as_str(),
                Some(
                    "asset.save"
                        | "asset.register"
                        | "asset.import"
                        | "asset.organize"
                        | "asset.extract"
                        | "command.local"
                        | "command.run"
                        | "geometry.render"
                        | "document.render"
                )
            )
        })
        .collect();
    if let Some(expected_path) = path {
        let by_path: Vec<&&Value> = asset_ops
            .iter()
            .filter(|op| op["input"]["path"].as_str() == Some(expected_path))
            .collect();
        if by_path.len() == 1 {
            if let (Some(id), Some(tool)) = (by_path[0]["id"].as_str(), by_path[0]["tool"].as_str())
            {
                return Ok(Some((id.to_owned(), tool.to_owned())));
            }
        }
    }
    if asset_ops.len() == 1 {
        if let (Some(id), Some(tool)) = (asset_ops[0]["id"].as_str(), asset_ops[0]["tool"].as_str())
        {
            return Ok(Some((id.to_owned(), tool.to_owned())));
        }
    }
    Ok(None)
}

fn find_feedback_operation<'a>(
    db: &Connection,
    call: &str,
    work: &str,
    feedback_ref: &str,
    ops: impl Iterator<Item = &'a Value> + Clone,
) -> Result<Option<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT e.digest FROM events e
         WHERE e.invocation=?1 AND e.work=?2 AND e.kind='tool_result'
         ORDER BY e.seq",
    )?;
    let mut matched_id: Option<String> = None;
    let mut ambiguous = false;
    for row in stmt.query_map(params![call, work], |r| r.get::<_, String>(0))? {
        let digest = row?;
        let Ok(ev) = store::object::<Value>(db, &digest) else {
            continue;
        };
        if ev["tool"] != "asset.feedback" {
            continue;
        }
        let Some(res_digest) = ev["result"].as_str().and_then(|r| r.strip_prefix("object:"))
        else {
            continue;
        };
        let Ok(res) = store::object::<Value>(db, res_digest) else {
            continue;
        };
        if res["reference"] != feedback_ref {
            continue;
        }
        if let Some(op_id) = ev["operation"].as_str() {
            if matched_id.is_some() {
                ambiguous = true;
            } else {
                matched_id = Some(op_id.to_owned());
            }
        }
    }
    if let Some(op_id) = matched_id.filter(|op_id| {
        !ambiguous
            && ops
                .clone()
                .any(|op| op["id"] == op_id.as_str() && op["tool"] == "asset.feedback")
    }) {
        return Ok(Some(op_id));
    }
    let fb_ops: Vec<&Value> = ops
        .filter(|op| op["tool"] == "asset.feedback")
        .collect();
    if fb_ops.len() == 1 {
        return Ok(fb_ops[0]["id"].as_str().map(str::to_owned));
    }
    Ok(None)
}

enum OriginMatch {
    Report {
        call: String,
        performed: Value,
    },
    PackageReview {
        link: super::FindingLink,
    },
    DeliveryCheck {
        check: super::receiving::Link,
    },
    UserAcceptance {
        delivery: String,
        issued: delivery_feedback::Issued,
    },
    DeliveryFeedback {
        delivery: String,
        issued: delivery_feedback::Issued,
    },
    AssetFeedback {
        call: String,
        relation: &'static str,
        asset: String,
        reply_to: Option<String>,
        via_delivery: Option<String>,
    },
    RequesterReview {
        delivery: String,
        issued: delivery_feedback::Issued,
    },
    DelegatedTaskCompleted {
        task_id: String,
        call: String,
        brief_digest: String,
    },
    RequestReturn {
        call: String,
        operation: String,
        request: String,
    },
    DirectReply {
        call: String,
        parent: Value,
    },
    ToolResult {
        call: String,
    },
}

impl OriginMatch {
    fn call(&self) -> &str {
        match self {
            Self::Report { call, .. }
            | Self::AssetFeedback { call, .. }
            | Self::DelegatedTaskCompleted { call, .. }
            | Self::RequestReturn { call, .. }
            | Self::DirectReply { call, .. }
            | Self::ToolResult { call } => call,
            Self::PackageReview { link } => &link.edition.issue.invocation,
            Self::DeliveryCheck { check } => &check.call,
            Self::UserAcceptance { issued, .. }
            | Self::DeliveryFeedback { issued, .. }
            | Self::RequesterReview { issued, .. } => &issued.invocation,
        }
    }
}

fn resolve_asset_feedback_origin(
    db: &Connection,
    owner: &str,
    envelope: &Value,
) -> Result<Option<OriginMatch>> {
    let Some(asset_ref) = envelope["asset"].as_str() else {
        return Ok(None);
    };
    if let Some(parent_fb) = envelope["reply_to"].as_str() {
        let parent_call: Option<String> = db
            .query_row(
                "SELECT v.invocation
                 FROM versions v
                 JOIN invocations i ON i.id = v.invocation
                 WHERE v.kind = 'asset_feedback'
                   AND 'asset_feedback:' || v.id || '@' || v.revision = ?1
                   AND i.actor = ?2
                   AND i.state = 'accepted'",
                params![parent_fb, owner],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(call) = parent_call {
            return Ok(Some(OriginMatch::AssetFeedback {
                call,
                relation: "feedback_reply",
                asset: asset_ref.to_owned(),
                reply_to: Some(parent_fb.to_owned()),
                via_delivery: None,
            }));
        }
    }
    if let Some(rev_call) = envelope["revision_decision"].as_str() {
        let verified: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM versions v
                JOIN invocations i ON i.id = v.invocation
                WHERE v.kind = 'asset'
                  AND 'asset:' || v.id || '@' || v.revision = ?1
                  AND v.invocation = ?2
                  AND i.actor = ?3
                  AND i.state = 'accepted'
            )",
            params![asset_ref, rev_call, owner],
            |r| r.get(0),
        )?;
        if verified {
            return Ok(Some(OriginMatch::AssetFeedback {
                call: rev_call.to_owned(),
                relation: "asset_feedback",
                asset: asset_ref.to_owned(),
                reply_to: None,
                via_delivery: None,
            }));
        }
    }
    if let Some(content_call) = envelope["content_decision"].as_str() {
        let asset_id = envelope["asset_id"].as_str().unwrap_or_else(|| {
            let stripped = asset_ref.strip_prefix("asset:").unwrap_or(asset_ref);
            stripped.rsplit_once('@').map_or(stripped, |(id, _)| id)
        });
        let verified: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM versions v
                JOIN invocations i ON i.id = v.invocation
                WHERE v.kind = 'asset'
                  AND v.id = ?1
                  AND v.invocation = ?2
                  AND i.actor = ?3
                  AND i.state = 'accepted'
            )",
            params![asset_id, content_call, owner],
            |r| r.get(0),
        )?;
        if verified {
            return Ok(Some(OriginMatch::AssetFeedback {
                call: content_call.to_owned(),
                relation: "asset_feedback",
                asset: asset_ref.to_owned(),
                reply_to: None,
                via_delivery: None,
            }));
        }
    }
    let delivered: Option<(String, String)> = db
        .query_row(
            "SELECT d.invocation, 'delivery:' || d.id || '@' || d.revision
             FROM versions d
             JOIN objects b ON b.digest = d.digest
             JOIN invocations i ON i.id = d.invocation
             WHERE d.kind = 'delivery'
               AND i.actor = ?1
               AND i.state = 'accepted'
               AND json_valid(CAST(b.bytes AS TEXT))
               AND EXISTS(
                   SELECT 1
                   FROM json_each(
                       CASE
                           WHEN json_valid(CAST(b.bytes AS TEXT))
                            AND json_type(CAST(b.bytes AS TEXT), '$.artifacts') = 'array'
                           THEN json_extract(CAST(b.bytes AS TEXT), '$.artifacts')
                           ELSE '[]'
                       END
                   ) part
                   WHERE part.value = ?2
               )
             ORDER BY d.rowid DESC
             LIMIT 1",
            params![owner, asset_ref],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((call, deliv_ref)) = delivered {
        return Ok(Some(OriginMatch::AssetFeedback {
            call,
            relation: "asset_feedback",
            asset: asset_ref.to_owned(),
            reply_to: None,
            via_delivery: Some(deliv_ref),
        }));
    }
    Ok(None)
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
    let Some(seq) = event
        .strip_prefix("experience:event-")
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|n| n.parse::<i64>().ok())
    else {
        return Ok(None);
    };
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

    let matched = if meta["kind"] == "user_message"
        && meta["target"] == owner
        && meta["invocation"].is_null()
        && envelope["human_request"].is_string()
        && envelope["reply_to"].is_string()
    {
        let (call, performed) =
            crate::neural::human_requests::report_source(db, owner, work, event, &envelope)?;
        OriginMatch::Report { call, performed }
    } else if meta["kind"] == "package_review" {
        let Some(link) = super::finding_on_issue(db, owner, &item)? else {
            return Ok(None);
        };
        OriginMatch::PackageReview { link }
    } else if meta["kind"] == "delivery_check"
        && (meta["target"] == owner || meta["target"] == "*")
    {
        let linked = super::receiving::link(db, &item, &envelope)?;
        if linked.issuer != owner {
            return Ok(None);
        }
        OriginMatch::DeliveryCheck { check: linked }
    } else if meta["kind"] == "user_acceptance"
        && (meta["target"] == owner || meta["target"] == "*")
        && meta["invocation"].is_null()
    {
        let Some(delivery) = envelope["decision"]["delivery"].as_str() else {
            return Ok(None);
        };
        let Ok(issued) = delivery_feedback::issued(db, delivery) else {
            return Ok(None);
        };
        if issued.check_destination(work, owner).is_err() || issued.sequence >= seq {
            return Ok(None);
        }
        OriginMatch::UserAcceptance {
            delivery: delivery.to_owned(),
            issued,
        }
    } else if meta["kind"] == "requester_review"
        && (meta["target"] == owner || meta["target"] == "*")
        && meta["actor"] != owner
        && meta["invocation"].is_string()
    {
        let Some(delivery) = envelope["review"]["delivery"].as_str() else {
            return Ok(None);
        };
        let Ok(issued) = delivery_feedback::issued(db, delivery) else {
            return Ok(None);
        };
        if issued.check_destination(work, owner).is_err() || issued.sequence >= seq {
            return Ok(None);
        }
        if let Some(reply_to) = envelope["reply_to"].as_str() {
            let parent = metadata(db, Some(owner), reply_to)?;
            if parent["work"] != work
                || parent["actor"] != owner
                || parent["invocation"] != issued.invocation
            {
                return Ok(None);
            }
        }
        OriginMatch::RequesterReview {
            delivery: delivery.to_owned(),
            issued,
        }
    } else if meta["kind"] == "asset_feedback"
        && meta["target"] == owner
        && (meta["actor"] != owner || meta["invocation"].is_null())
        && envelope["recipient_kind"] == "persona"
        && envelope["recipient"] == owner
    {
        let Some(found) = resolve_asset_feedback_origin(db, owner, &envelope)? else {
            return Ok(None);
        };
        found
    } else if meta["kind"] == "delegated_task_completed"
        && meta["target"] == owner
        && meta["invocation"].is_null()
    {
        let Some(task_id) = envelope["task_id"].as_str() else {
            return Ok(None);
        };
        if meta["actor"] != format!("workcell:{task_id}") {
            return Ok(None);
        }
        let task_row: Option<(String, String, String, String, Option<String>)> = db
            .query_row(
                "SELECT work, actor, invocation, brief_digest, result_digest
                 FROM delegated_tasks
                 WHERE task_id = ?1",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((task_work, task_actor, call, brief_digest, result_digest)) = task_row else {
            return Ok(None);
        };
        if task_work != work
            || task_actor != owner
            || result_digest
                .as_deref()
                .is_some_and(|d| meta["source"] != format!("object:{d}"))
        {
            return Ok(None);
        }
        OriginMatch::DelegatedTaskCompleted {
            task_id: task_id.to_owned(),
            call,
            brief_digest,
        }
    } else if meta["kind"] == "tool_result" && meta["actor"] == owner && meta["target"] == owner {
        let Some(call) = meta["invocation"].as_str() else {
            return Ok(None);
        };
        OriginMatch::ToolResult {
            call: call.to_owned(),
        }
    } else if matches!(
        meta["kind"].as_str(),
        Some("message" | "user_message" | "reply" | "requester_message" | "request_reply")
    ) && (meta["target"] == owner || meta["target"] == "*")
        && (meta["actor"] != owner || meta["invocation"].is_null())
    {
        // Delivery feedback on an issued edition works with or without reply_to.
        let delivery_fb = if meta["kind"] == "user_message"
            && meta["invocation"].is_null()
            && envelope["human_request"].is_null()
        {
            envelope["delivery"].as_str().and_then(|delivery| {
                let issued = delivery_feedback::issued(db, delivery).ok()?;
                issued.check_message(&envelope, work, owner, seq).ok()?;
                Some(OriginMatch::DeliveryFeedback {
                    delivery: delivery.to_owned(),
                    issued,
                })
            })
        } else {
            None
        };
        if let Some(found) = delivery_fb {
            found
        } else if let Some(r) = envelope["reply_to"].as_str() {
            let parent = metadata(db, Some(owner), r)?;
            let peer = meta["invocation"].is_string();
            let valid_parent = parent["actor"] == owner
                && parent["work"] == work
                && match parent["kind"].as_str() {
                    Some("message" | "reply") => {
                        if peer {
                            parent["target"] == meta["actor"]
                                || (parent["kind"] == "message" && parent["target"] == "*")
                        } else {
                            parent["target"] == "user"
                        }
                    }
                    Some("request_message_sent" | "request_review_sent")
                        if peer && meta["kind"] == "request_reply" && parent["target"] == owner =>
                    {
                        body(&parent)
                            .ok()
                            .is_some_and(|wrote| wrote["to"] == meta["actor"])
                    }
                    Some("delivery" | "invitation_response" | "participation_left")
                        if peer && meta["kind"] == "requester_message" =>
                    {
                        true
                    }
                    _ => false,
                };
            if !valid_parent {
                return Ok(None);
            }
            let Some(call) = parent["invocation"].as_str() else {
                return Ok(None);
            };
            if !responses_to_call(db, owner, work, call)?.iter().any(|resp| {
                resp["experience"] == event
                    && resp["relation"] == "direct_reply"
                    && resp["target"] == parent["reference"]
            }) {
                return Ok(None);
            }
            OriginMatch::DirectReply {
                call: call.to_owned(),
                parent,
            }
        } else if meta["kind"] == "request_reply" && meta["invocation"].is_string() {
            let Some(child) = envelope["child"].as_str() else {
                return Ok(None);
            };
            let Ok(Some(req_origin)) = crate::neural::activity_requests::origin(db, child) else {
                return Ok(None);
            };
            if req_origin.requester != owner || req_origin.parent != work {
                return Ok(None);
            }
            let Some(call) = req_origin
                .decision
                .strip_prefix("experience:")
                .and_then(|s| s.strip_suffix("@1"))
            else {
                return Ok(None);
            };
            OriginMatch::RequestReturn {
                call: call.to_owned(),
                operation: req_origin.operation,
                request: req_origin.request,
            }
        } else {
            return Ok(None);
        }
    } else {
        return Ok(None);
    };

    let call = matched.call().to_owned();
    let is_asset_feedback = matches!(matched, OriginMatch::AssetFeedback { .. });

    // A preparatory receipt, another actor's decision or a pending operation is
    // not an ordinary behavioral episode. Do not read the reasoning trace.
    let accepted = provider_evidence::accepted(db, owner, &call, true)?;
    let s = &accepted.snapshot;
    let r = &accepted.response;
    if (!is_asset_feedback && s.work != work)
        || s.model.is_none()
        || tray::has_context_recovery(&s.data)
    {
        return Ok(None);
    }
    let expected_work = if is_asset_feedback {
        s.work.as_str()
    } else {
        work
    };
    let choice = format!("experience:{call}@1");
    let Some(boundary) = store::head(db, "decision_effects", &call)? else {
        return Ok(None);
    };
    let needs_after_boundary = !matches!(matched, OriginMatch::ToolResult { .. });
    if !store::written_by(db, &boundary, &call)?
        || boundary.body["owner"] != owner
        || boundary.body["work"] != expected_work
        || boundary.body["response"] != metadata(db, Some(owner), &choice)?["source"]
        || (needs_after_boundary
            && boundary.body["last_event"]
                .as_i64()
                .is_none_or(|n| n >= seq))
    {
        return Ok(None);
    }
    let in_boundary = |event_seq: i64| -> bool {
        boundary.body["first_event_exclusive"]
            .as_i64()
            .is_some_and(|first| first < event_seq)
            && boundary.body["last_event"]
                .as_i64()
                .is_some_and(|last| event_seq <= last)
    };
    let ops = r["operations"].as_array().into_iter().flatten();
    let (relation, performed, return_kind) = match matched {
        OriginMatch::Report { performed, .. } => ("outside_report", performed, "request_reported"),
        OriginMatch::PackageReview { link } => {
            let return_kind = if link.relation == "operator_package_review" {
                "operator_finding_on_edition"
            } else {
                "issued_edition_reviewed"
            };
            (
                link.relation,
                json!({
                    "endpoint": {"kind": "operation", "id": link.edition.operation, "tool": "result.deliver"},
                    "delivery": link.edition.issue.record.reference.handle(),
                    "review": link.review,
                    "reviewed_by": meta["actor"],
                }),
                return_kind,
            )
        }
        OriginMatch::DeliveryCheck { check } => (
            "receiving_check",
            json!({
                "endpoint": {"kind": "operation", "id": check.operation, "tool": "result.deliver"},
                "delivery": check.edition,
                "checked_by": meta["actor"],
                "checking_work": envelope["checking_work"],
                "receipt": envelope["receipt"],
            }),
            "issued_files_checked",
        ),
        OriginMatch::UserAcceptance { delivery, issued } => {
            if !in_boundary(issued.sequence) {
                return Ok(None);
            }
            let Some(op_id) = find_delivery_operation(
                db,
                &call,
                expected_work,
                &delivery,
                issued.record.body["title"].as_str(),
                ops.clone(),
            )?
            else {
                return Ok(None);
            };
            (
                "delivery_review",
                json!({
                    "endpoint": {"kind": "operation", "id": op_id, "tool": "result.deliver"},
                    "delivery": delivery,
                    "accepted": envelope["decision"]["accepted"],
                    "reviewed_by": meta["actor"],
                    "acceptance": envelope["reference"],
                }),
                "delivery_acceptance_reviewed",
            )
        }
        OriginMatch::DeliveryFeedback { delivery, issued } => {
            if !in_boundary(issued.sequence) {
                return Ok(None);
            }
            let Some(op_id) = find_delivery_operation(
                db,
                &call,
                expected_work,
                &delivery,
                issued.record.body["title"].as_str(),
                ops.clone(),
            )?
            else {
                return Ok(None);
            };
            (
                "delivery_feedback",
                json!({
                    "endpoint": {"kind": "operation", "id": op_id, "tool": "result.deliver"},
                    "delivery": delivery,
                    "delivery_title": envelope["delivery_title"],
                    "from": meta["actor"],
                }),
                "delivery_feedback_received",
            )
        }
        OriginMatch::RequesterReview { delivery, issued } => {
            if !in_boundary(issued.sequence) {
                return Ok(None);
            }
            let Some(op_id) = find_delivery_operation(
                db,
                &call,
                expected_work,
                &delivery,
                issued.record.body["title"].as_str(),
                ops.clone(),
            )?
            else {
                return Ok(None);
            };
            (
                "requester_review",
                json!({
                    "endpoint": {"kind": "operation", "id": op_id, "tool": "result.deliver"},
                    "delivery": delivery,
                    "accepted": envelope["review"]["accepted"],
                    "reviewed_by": meta["actor"],
                    "request": envelope["request"],
                }),
                "requester_review_received",
            )
        }
        OriginMatch::AssetFeedback {
            relation,
            asset,
            reply_to,
            via_delivery,
            ..
        } => {
            let endpoint = if let Some(ref parent_fb) = reply_to {
                let Some(op_id) =
                    find_feedback_operation(db, &call, expected_work, parent_fb, ops.clone())?
                else {
                    return Ok(None);
                };
                json!({"kind": "operation", "id": op_id, "tool": "asset.feedback"})
            } else if let Some(ref deliv_ref) = via_delivery {
                let title = store::exact(db, deliv_ref)
                    .ok()
                    .and_then(|rec| rec.body["title"].as_str().map(str::to_owned));
                let Some(op_id) = find_delivery_operation(
                    db,
                    &call,
                    expected_work,
                    deliv_ref,
                    title.as_deref(),
                    ops.clone(),
                )?
                else {
                    return Ok(None);
                };
                json!({"kind": "operation", "id": op_id, "tool": "result.deliver"})
            } else {
                let Some((op_id, op_tool)) = find_asset_operation(
                    db,
                    &call,
                    expected_work,
                    &asset,
                    envelope["path"].as_str(),
                    ops.clone(),
                )?
                else {
                    return Ok(None);
                };
                json!({"kind": "operation", "id": op_id, "tool": op_tool})
            };
            let mut details = json!({
                "endpoint": endpoint,
                "asset": asset,
                "feedback": envelope["reference"],
                "feedback_kind": envelope["kind"],
                "from": envelope["author"],
                "author_kind": envelope["author_kind"],
            });
            if let Some(parent_fb) = reply_to {
                details["reply_to"] = json!(parent_fb);
            }
            if let Some(deliv_ref) = via_delivery {
                details["delivery"] = json!(deliv_ref);
            }
            if s.work != work {
                details["decision_work"] = json!(s.work);
            }
            let return_kind = if relation == "feedback_reply" {
                "asset_feedback_replied"
            } else {
                "asset_feedback_received"
            };
            (relation, details, return_kind)
        }
        OriginMatch::DelegatedTaskCompleted {
            task_id,
            brief_digest,
            ..
        } => {
            let Some(op_id) = find_workcell_dispatch_operation(
                db,
                &call,
                expected_work,
                &task_id,
                &brief_digest,
                ops.clone(),
            )?
            else {
                return Ok(None);
            };
            (
                "delegated_task_result",
                json!({
                    "endpoint": {"kind": "operation", "id": op_id, "tool": "workcell.dispatch"},
                    "task_id": task_id,
                    "surface": envelope["surface"],
                    "status": envelope["status"],
                }),
                "delegated_task_completed",
            )
        }
        OriginMatch::RequestReturn {
            operation,
            request,
            ..
        } => {
            if !ops
                .clone()
                .any(|op| op["id"] == operation && op["tool"] == "work.request")
            {
                return Ok(None);
            }
            (
                "request_return",
                json!({
                    "endpoint": {"kind": "operation", "id": operation, "tool": "work.request"},
                    "request": request,
                    "from": meta["actor"],
                }),
                "request_return_received",
            )
        }
        OriginMatch::DirectReply { parent: p, .. } => {
            let wrote = body(&p)?;
            let sent = p["reference"]
                .as_str()
                .and_then(|v| v.strip_prefix("experience:event-"))
                .and_then(|v| v.strip_suffix("@1"))
                .and_then(|n| n.parse::<i64>().ok());
            if !sent.is_some_and(in_boundary) {
                return Ok(None);
            }
            let (endpoint, words_text, recipient) = match p["kind"].as_str() {
                Some("reply") => {
                    let Some(text) = wrote["text"].as_str() else {
                        return Ok(None);
                    };
                    if r["reply"] != text {
                        return Ok(None);
                    }
                    (json!({"kind": "reply"}), Some(text), p["target"].clone())
                }
                Some("message") => {
                    let Some(text) = wrote["text"].as_str() else {
                        return Ok(None);
                    };
                    let Some(endpoint) = matching_peer_message_endpoint(ops.clone(), &p, text)
                    else {
                        return Ok(None);
                    };
                    (endpoint, Some(text), p["target"].clone())
                }
                Some("request_message_sent" | "request_review_sent") => {
                    let Some(text) = wrote["text"].as_str() else {
                        return Ok(None);
                    };
                    let Some(endpoint) = matching_correspond_endpoint(ops.clone(), &wrote, text)
                    else {
                        return Ok(None);
                    };
                    (endpoint, Some(text), wrote["to"].clone())
                }
                Some("delivery") => {
                    let Some(deliv_ref) = wrote["reference"].as_str() else {
                        return Ok(None);
                    };
                    let Some(op_id) = find_delivery_operation(
                        db,
                        &call,
                        expected_work,
                        deliv_ref,
                        wrote["record"]["title"].as_str(),
                        ops.clone(),
                    )?
                    else {
                        return Ok(None);
                    };
                    (
                        json!({"kind": "operation", "id": op_id, "tool": "result.deliver"}),
                        wrote["record"]["title"].as_str(),
                        p["target"].clone(),
                    )
                }
                Some("invitation_response") => {
                    let Some(endpoint) = find_unique_tool_op(ops.clone(), "peer.respond") else {
                        return Ok(None);
                    };
                    (
                        endpoint,
                        wrote["reason"].as_str().or_else(|| wrote["note"].as_str()),
                        p["target"].clone(),
                    )
                }
                Some("participation_left") => {
                    let Some(endpoint) = find_unique_tool_op(ops.clone(), "work.leave") else {
                        return Ok(None);
                    };
                    (endpoint, wrote["reason"].as_str(), p["target"].clone())
                }
                _ => return Ok(None),
            };
            let mut details = json!({
                "endpoint": endpoint,
                "sent": p["reference"],
                "recipient": recipient,
            });
            if let Some(text) = words_text {
                let (words_preview, words_truncated) = truncate_utf8(text, MAX_PREVIEW_BYTES);
                details["words"] = json!(words_preview);
                if words_truncated {
                    details["truncated"] = json!(true);
                }
            }
            ("direct_reply", details, "addressed_response")
        }
        OriginMatch::ToolResult { .. } => {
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
            if occurrences != 1
                || envelope["effect"].is_string()
                    != crate::neural::tools::is_external(op["tool"].as_str().unwrap_or(""))
            {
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
                         WHERE id=?1 AND invocation=?2 AND actor=?3 AND work=?4
                           AND state IN ('completed','superseded') AND 'object:'||result=?5",
                    )?;
                    stmt.query_row(
                        params![effect, call, owner, work, envelope["result"].as_str()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                };
                let Some((ordinal, digest)) = queued else {
                    return Ok(None);
                };
                let command: Value = store::object(db, &digest)?;
                if command["id"] != op["id"]
                    || command["tool"] != op["tool"]
                    || !crate::neural::accepted_choice::matches_effect(
                        db,
                        &accepted,
                        usize::try_from(ordinal)?,
                        &command,
                    )?
                {
                    return Ok(None);
                }
            } else if !in_boundary(seq) {
                return Ok(None);
            }
            let return_kind = if envelope["effect"].is_string() {
                "dispatched_result"
            } else {
                "in_transaction_receipt"
            };
            (
                "operation_result",
                json!({"endpoint":{"kind":"operation","id":op["id"],"tool":op["tool"]}}),
                return_kind,
            )
        }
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
    let mut view = json!({
        "decision": choice,
        "outcome": event,
        "relation": relation,
        "owner": owner,
        "work": work,
        "performed": performed,
        "judgment_before": judgment_before,
        "character_then": {"model": s.model, "epoch": s.epoch, "basis": basis},
        "source_response": boundary.body["response"],
        "response_binding": accepted.binding,
        "return_kind": return_kind,
    });
    if judgment_truncated || words_truncated {
        view["truncated"] = json!(true);
    }
    Ok(Some(view))
}

#[allow(dead_code)]
pub(in crate::neural) fn observed(_s: &Snapshot, _reference: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::PublicationKind;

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

    #[test]
    fn matching_correspond_endpoint_attributes_work_respond_and_work_correspond() {
        let ops = [
            json!({
                "id": "corr1",
                "tool": "work.respond",
                "input": {"request": "work:c1@1", "to": "bob", "text": "Clarification A"}
            }),
            json!({
                "id": "corr2",
                "tool": "work.correspond",
                "input": {"request": "work:c2@1", "to": "carol", "text": "Clarification B"}
            }),
        ];
        let wrote_a = json!({"request": "work:c1@1", "to": "bob", "text": "Clarification A"});
        assert_eq!(
            matching_correspond_endpoint(ops.iter(), &wrote_a, "Clarification A"),
            Some(json!({"kind": "operation", "id": "corr1", "tool": "work.respond"}))
        );
        let wrote_b = json!({"request": "work:c2@1", "to": "carol", "text": "Clarification B"});
        assert_eq!(
            matching_correspond_endpoint(ops.iter(), &wrote_b, "Clarification B"),
            Some(json!({"kind": "operation", "id": "corr2", "tool": "work.correspond"}))
        );
        let dup = [ops[0].clone(), ops[0].clone()];
        assert_eq!(
            matching_correspond_endpoint(dup.iter(), &wrote_a, "Clarification A"),
            None
        );
    }

    #[test]
    fn origin_attributes_user_acceptance_delivery_feedback_asset_feedback_and_delegated_task() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut acceptance_seq = 0i64;
        let mut feedback_no_reply_seq = 0i64;
        let mut feedback_with_reply_seq = 0i64;
        let mut asset_fb_seq = 0i64;
        let mut wc_ok_seq = 0i64;
        let mut wc_unverified_seq = 0i64;
        let mut broadcast_reply_seq = 0i64;

        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "requester": "dev"}),
                None,
            )?;
            store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "invitation",
                &json!({"contribution": "deliver"}),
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

            // Decision 1: alice saves asset:a1@1, delivers delivery:d1@1, sends broadcast peer.message,
            // and dispatches workcell wc_11223344.
            let blob_digest = store::put_bytes(tx, "text/plain", b"plan contents")?;
            let (snap1, resp1_digest, first1) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-act1",
                json!({
                    "work": {"reference": "work:w1@1"},
                    "tray_2_commission": {"new_events": []},
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([
                    {"id": "save1", "tool": "asset.save", "input": {"path": "plan.md", "text": "plan contents", "cues": ["plan"]}},
                    {"id": "del1", "tool": "result.deliver", "input": {"title": "Plan v1", "artifacts": ["asset:a1@1"], "scope": "claimed_complete", "supported_use": "review", "evidence": [], "remaining": []}},
                    {"id": "msg1", "tool": "peer.message", "input": {"to": "*", "text": "Sharing plan v1"}},
                    {"id": "wc1", "tool": "workcell.dispatch", "input": {"surface": "claude", "brief": "Audit plan v1"}}
                ]),
                json!({"kind": "no_change"}),
                Some("Delivered Plan v1 for review"),
            )?;
            store::write(
                tx,
                "asset",
                "a1",
                0,
                &json!({
                    "path": "plan.md",
                    "blob": blob_digest,
                    "owner": "alice",
                    "work": "w1",
                    "origin_decision": "call-act1",
                    "last_content_author": "alice",
                }),
                Some("call-act1"),
            )?;
            let save_tr_digest = store::put(
                tx,
                &json!({"reference": "asset:a1@1", "blob": blob_digest}),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "save1", "tool": "asset.save", "result": format!("object:{save_tr_digest}"), "context": "complete"}),
                Some("call-act1"),
            )?;

            let d1_body = json!({
                "title": "Plan v1",
                "artifacts": ["asset:a1@1"],
                "scope": "claimed_complete",
                "supported_use": "review",
                "evidence": [],
                "remaining": [],
                "work": "w1",
                "mandate": "work:w1@1",
                "owner": "alice",
                "user_accepted": false,
            });
            store::write(tx, "delivery", "d1", 0, &d1_body, Some("call-act1"))?;
            let d1_notice = PublicationKind::Delivery.notice("delivery:d1@1", &d1_body);
            store::event(tx, "w1", "alice", "*", "delivery", &d1_notice, Some("call-act1"))?;
            let del_tr_digest = store::put(
                tx,
                &json!({"reference": "delivery:d1@1", "user_accepted": false}),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "del1", "tool": "result.deliver", "result": format!("object:{del_tr_digest}"), "context": "complete"}),
                Some("call-act1"),
            )?;
            let peer_msg_seq = store::event(
                tx,
                "w1",
                "alice",
                "*",
                "message",
                &json!({"to": "*", "text": "Sharing plan v1"}),
                Some("call-act1"),
            )?;
            let reply_seq = store::event(
                tx,
                "w1",
                "alice",
                "user",
                "reply",
                &json!({"text": "Delivered Plan v1 for review"}),
                Some("call-act1"),
            )?;

            let brief_digest = store::put(tx, &json!({"brief": "Audit plan v1", "title": null}))?;
            let wc_tr_digest = store::put(tx, &json!({"task_id": "wc_11223344", "status": "queued"}))?;
            let last1 = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "wc1", "tool": "workcell.dispatch", "result": format!("object:{wc_tr_digest}"), "context": "complete"}),
                Some("call-act1"),
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap1,
                &resp1_digest,
                first1,
                last1,
            )?;

            // Decision 2 (no workcell.dispatch op) to verify workcell attribution strictly checks ops.
            let (snap2, resp2_digest, first2) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-no-wc",
                json!({
                    "work": {"reference": "work:w1@1"},
                    "tray_2_commission": {"new_events": []},
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([]),
                json!({"kind": "no_change"}),
                None,
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap2,
                &resp2_digest,
                first2,
                first2,
            )?;

            // 1. user_acceptance (rejected) broadcast on delivery:d1@1.
            acceptance_seq = store::event(
                tx,
                "w1",
                "dev",
                "*",
                "user_acceptance",
                &json!({
                    "reference": "acceptance:acc1@1",
                    "decision": {
                        "delivery": "delivery:d1@1",
                        "user": "dev",
                        "accepted": false,
                        "reason": "Missing edge case",
                    },
                }),
                None,
            )?;

            // 2a. user_message delivery feedback WITHOUT reply_to.
            feedback_no_reply_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({
                    "text": "Please tighten section 3.",
                    "delivery": "delivery:d1@1",
                    "delivery_title": "Plan v1",
                }),
                None,
            )?;

            // 2b. user_message delivery feedback WITH reply_to pointing to same call-act1 reply.
            feedback_with_reply_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({
                    "text": "Also update appendix.",
                    "delivery": "delivery:d1@1",
                    "delivery_title": "Plan v1",
                    "reply_to": format!("experience:event-{reply_seq}@1"),
                }),
                None,
            )?;

            // 3. asset_feedback warning on asset:a1@1.
            asset_fb_seq = store::event(
                tx,
                "w1",
                "bob",
                "alice",
                "asset_feedback",
                &json!({
                    "reference": "asset_feedback:fb1@1",
                    "asset": "asset:a1@1",
                    "asset_id": "a1",
                    "path": "plan.md",
                    "kind": "warning",
                    "content_author": "alice",
                    "content_decision": "call-act1",
                    "revision_decision": "call-act1",
                    "author": "bob",
                    "author_kind": "persona",
                    "work": "w1",
                    "decision": "call-bob-fb",
                    "recipient": "alice",
                    "recipient_kind": "persona",
                    "text": "Stale assumption in plan.md",
                    "evidence": [],
                    "reply_to": null,
                }),
                Some("call-bob-fb"),
            )?;

            // 4a. delegated_task_completed for verified workcell wc_11223344.
            let wc_result_digest = store::put(
                tx,
                &json!({
                    "task_id": "wc_11223344",
                    "surface": "claude",
                    "status": "failed",
                    "summary": "Audit failed",
                    "artifacts": [],
                }),
            )?;
            tx.execute(
                "INSERT INTO delegated_tasks(
                    task_id, work, actor, invocation, outbox_id, surface, status,
                    brief_digest, result_digest, lease_token_hash, lease_expires_at,
                    pid, proc_start_ticks, revision, created, updated
                 ) VALUES('wc_11223344','w1','alice','call-act1',NULL,'claude','failed',?1,?2,'h1',9999,NULL,NULL,2,1000,1005)",
                params![brief_digest, wc_result_digest],
            )?;
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES('w1','workcell:wc_11223344','alice','delegated_task_completed',?1,NULL,1005)",
                params![wc_result_digest],
            )?;
            wc_ok_seq = tx.last_insert_rowid();

            // 4b. delegated_task_completed linked to call-no-wc (lacks workcell.dispatch op).
            let wc_bad_digest = store::put(
                tx,
                &json!({
                    "task_id": "wc_99999999",
                    "surface": "claude",
                    "status": "failed",
                    "summary": "No matching op",
                    "artifacts": [],
                }),
            )?;
            tx.execute(
                "INSERT INTO delegated_tasks(
                    task_id, work, actor, invocation, outbox_id, surface, status,
                    brief_digest, result_digest, lease_token_hash, lease_expires_at,
                    pid, proc_start_ticks, revision, created, updated
                 ) VALUES('wc_99999999','w1','alice','call-no-wc',NULL,'claude','failed',?1,?2,'h2',9999,NULL,NULL,2,1000,1006)",
                params![brief_digest, wc_bad_digest],
            )?;
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES('w1','workcell:wc_99999999','alice','delegated_task_completed',?1,NULL,1006)",
                params![wc_bad_digest],
            )?;
            wc_unverified_seq = tx.last_insert_rowid();

            // 5. Broadcast peer reply (target="*") replying to alice's broadcast peer.message.
            broadcast_reply_seq = store::event(
                tx,
                "w1",
                "bob",
                "*",
                "message",
                &json!({
                    "to": "*",
                    "text": "Looks solid overall",
                    "reply_to": format!("experience:event-{peer_msg_seq}@1"),
                }),
                Some("call-bob-reply"),
            )?;
            Ok(())
        })
        .expect("create action attribution test store");

        // 1. user_acceptance attribution.
        let acc = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{acceptance_seq}@1"),
        )
        .expect("origin on user_acceptance")
        .expect("user_acceptance must be attributed");
        assert_eq!(acc["decision"], json!("experience:call-act1@1"));
        assert_eq!(acc["relation"], json!("delivery_review"));
        assert_eq!(acc["performed"]["endpoint"]["tool"], json!("result.deliver"));
        assert_eq!(acc["performed"]["accepted"], json!(false));

        // 2a. delivery feedback without reply_to.
        let fb1 = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{feedback_no_reply_seq}@1"),
        )
        .expect("origin on delivery feedback without reply_to")
        .expect("delivery feedback without reply_to must be attributed");
        assert_eq!(fb1["decision"], json!("experience:call-act1@1"));
        assert_eq!(fb1["relation"], json!("delivery_feedback"));
        assert_eq!(fb1["performed"]["delivery"], json!("delivery:d1@1"));

        // 2b. delivery feedback with reply_to to same decision.
        let fb2 = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{feedback_with_reply_seq}@1"),
        )
        .expect("origin on delivery feedback with reply_to")
        .expect("delivery feedback with reply_to must be attributed");
        assert_eq!(fb2["decision"], json!("experience:call-act1@1"));
        assert_eq!(fb2["relation"], json!("delivery_feedback"));

        // 3. asset_feedback attribution.
        let afb = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{asset_fb_seq}@1"),
        )
        .expect("origin on asset_feedback")
        .expect("asset_feedback must be attributed");
        assert_eq!(afb["decision"], json!("experience:call-act1@1"));
        assert_eq!(afb["relation"], json!("asset_feedback"));
        assert_eq!(afb["performed"]["endpoint"]["tool"], json!("asset.save"));
        assert_eq!(afb["performed"]["feedback_kind"], json!("warning"));

        // 4a. delegated_task_completed attribution with verified workcell.dispatch op.
        let wc = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{wc_ok_seq}@1"),
        )
        .expect("origin on delegated_task_completed")
        .expect("delegated_task_completed must be attributed");
        assert_eq!(wc["decision"], json!("experience:call-act1@1"));
        assert_eq!(wc["relation"], json!("delegated_task_result"));
        assert_eq!(wc["performed"]["endpoint"]["tool"], json!("workcell.dispatch"));
        assert_eq!(wc["performed"]["task_id"], json!("wc_11223344"));
        assert_eq!(wc["performed"]["status"], json!("failed"));

        // 4b. delegated_task_completed without matching workcell.dispatch op returns None.
        let wc_bad = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{wc_unverified_seq}@1"),
        )
        .expect("origin on unverified delegated_task_completed");
        assert!(wc_bad.is_none());

        // 5. Broadcast reply (target="*") attribution.
        let bcast = origin(
            &store.db,
            "alice",
            "w1",
            &format!("experience:event-{broadcast_reply_seq}@1"),
        )
        .expect("origin on broadcast reply")
        .expect("broadcast reply must be attributed");
        assert_eq!(bcast["decision"], json!("experience:call-act1@1"));
        assert_eq!(bcast["relation"], json!("direct_reply"));
    }
}
