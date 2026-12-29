//! A test of an exact issued edition is feedback on its issuing action. The
//! checker owns the command; its exit status is not the issuer's judgment.
use super::Experience;
use crate::neural::{accepted_choice::Choice, activity_sources::delivery, commands::local, failure, store, workspace, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct Link {
    pub call: String,
    pub operation: String,
    pub edition: String,
    pub issuer: String,
}

pub(super) fn link(db: &Connection, event: &Experience, body: &Value) -> Result<Link> {
    check(db, event, body, None).map(|(link, _)| link)
}

fn resolve_receiving_delivery_alias(
    selected: &mut Value,
    ops: &[Value],
    ordinal: usize,
    same_decision_producer: Option<(&str, &str)>,
    resolve_aliases: impl FnOnce() -> Result<std::collections::BTreeMap<String, String>>,
) -> Result<()> {
    let Some(alias) = selected["input"]["receiving"]["delivery"]
        .as_str()
        .and_then(|r| r.strip_prefix('$'))
        .map(str::to_owned)
    else {
        return Ok(());
    };
    let Some((issued_operation, edition)) = same_decision_producer else {
        return Err(failure(
            "Receiving check refers to a different same-decision issue",
        ));
    };
    if alias != issued_operation {
        return Err(failure(
            "Receiving check refers to a different same-decision issue",
        ));
    }
    let order = crate::neural::accepted_choice::execution_order(ops)?;
    let Some(exec_pos) = order.iter().position(|&idx| idx == ordinal) else {
        return Err(failure(
            "Receiving check refers to a different same-decision issue",
        ));
    };
    let producer_before = order[..exec_pos]
        .iter()
        .any(|&idx| ops[idx]["id"] == alias && ops[idx]["tool"] == "result.deliver");
    if !producer_before {
        return Err(failure(
            "Receiving check refers to a different same-decision issue",
        ));
    }
    let aliases = resolve_aliases()?;
    if aliases.get(alias.as_str()).map(String::as_str) != Some(edition) {
        return Err(failure(
            "Receiving check refers to a different same-decision issue",
        ));
    }
    selected["input"]["receiving"]["delivery"] = json!(edition);
    Ok(())
}

/// File history uses the verified path in the original run. A one-file slip
/// can be staged under a basename rather than its path in the full edition.
/// This is evidence of staging, never proof the executable read that file.
pub(super) fn check(db: &Connection, event: &Experience, body: &Value, wanted: Option<&str>) -> Result<(Link, Option<Value>)> {
    let text = |key: &str| body[key].as_str().ok_or_else(|| failure(format!("Receiving check lacks {key}")));
    let check_call = event.invocation.as_deref().ok_or_else(|| failure("Missing checking decision"))?;
    let edition = text("delivery")?;
    let issued = delivery::edition(db, edition)?;
    let issuer = issued.issue.record.body["owner"]
        .as_str()
        .ok_or_else(|| failure("Missing delivery owner"))?;
    if event.target == "*" {
        issued.issue.check_destination(&event.work, issuer)?;
    } else {
        issued.issue.check_destination(&event.work, &event.target)?;
    }
    let seq: i64 = event.id.strip_prefix("event-").ok_or_else(|| failure("Missing receiving event"))?.parse()?;
    let effect = text("effect")?;
    let checking_work = text("checking_work")?;
    let notices: i64 = db.query_row("SELECT count(*) FROM events e JOIN objects b ON e.digest=b.digest
        WHERE e.kind='delivery_check' AND e.invocation=?1
        AND CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.effect') END=?2",
        [check_call,effect], |r| r.get(0))?;
    if notices != 1 { return Err(failure("Competing notices for this receiving operation")); }
    let (ordinal, queued, digest): (i64, String, String) = db.query_row(
        "SELECT ordinal,operation,result FROM outbox WHERE id=?1 AND invocation=?2 AND actor=?3 AND work=?4 AND state='completed'",
        params![effect, check_call, event.actor, checking_work], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?;
    let ordinal = usize::try_from(ordinal)?;
    let result: Value = store::object(db, &digest)?;
    let run = &result["result"];
    let receipt = store::exact(db, text("receipt")?)?;
    let op: Value = store::object(db, &queued)?;
    let input: local::Run = serde_json::from_value(op["input"].clone())?;
    let subject = input.receiving.as_ref().ok_or_else(|| failure("Not a receiving operation"))?;
    let choice = Choice::load(db, &event.actor, checking_work, check_call)?;
    let ops = choice.accepted.response["operations"].as_array().ok_or_else(|| failure("Missing checking operations"))?;
    let mut selected = ops.get(ordinal).ok_or_else(|| failure("Missing checking operation"))?.clone();
    // A receiving operation cannot supply extra inputs. Its only permitted
    // alias is to a delivery which this same decision already issued (following
    // topological `$id` execution order even when listed later in `operations`).
    let same_decision_producer =
        (check_call == issued.issue.invocation).then_some((issued.operation.as_str(), edition));
    resolve_receiving_delivery_alias(
        &mut selected,
        ops,
        ordinal,
        same_decision_producer,
        || choice.aliases_before(db, ordinal),
    )?;
    let (resolved_program, resolved_arguments) = input.resolved_command();
    if seq <= issued.issue.sequence || selected != op || op["tool"] != "command.local"
        || input.effective_directory() != local::Directory::Scratch || !input.files.is_empty() || input.stdin.is_some() || input.stdin_text.is_some()
        || subject.delivery != edition || run["intent"] != json!(input) || run["receiving"] != json!(subject)
        || receipt.reference.kind != "command_run" || receipt.reference.handle() != text("receipt")?
        || !store::written_by(db, &receipt, check_call)? || receipt.body != *run
        || run["format"] != "local-project-run-v1" || run["host"]["directory_mode"] != "scratch"
        || !run["process_started"].is_boolean() || run["origin"] != "persona" || run["work"] != checking_work || run["actor"] != event.actor
        || run["invocation"] != check_call || run["operation"] != op["id"]
        || run["argv0"] != resolved_program || run["arguments"] != json!(resolved_arguments)
        || local::receiving_notice(subject, effect, &result, &digest) != *body
    {
        return Err(failure("Receiving notice differs from the issued edition or checking decision"));
    }
    // Match the actual staged selection without loading potentially large
    // designs just to discover a feedback address. A pre-launch failure can
    // have only an initial portion of the declared paths.
    let expected = input.project_inputs(db)?;
    let staged = run["files_supplied"].as_object().ok_or_else(|| failure("Missing staging record"))?;
    if staged.len() > expected.len() || (run["process_started"] == true && staged.len() != expected.len()) {
        return Err(failure("Different number of files in the receiving run"));
    }
    let mut matched = None;
    for (path, reference) in expected.into_iter().take(staged.len()) {
        let blob = workspace::byte_digest(db, &reference)?;
        let len = store::file_size(db, &path, &blob)?;
        if staged.get(&path).is_none_or(|file| file["reference"] != reference ||
            file["object"] != format!("object:{blob}") || file["bytes"].as_u64() != Some(len)) {
            return Err(failure("Staged file differs from the issued selection"));
        }
        if wanted == Some(&reference) {
            matched = Some(json!({"reference":reference,"path":path,"sha256":blob,"bytes":len}));
        }
    }
    if wanted.is_some() && matched.is_none() {
        return Err(failure("The receiving run did not stage the selected file revision"));
    }
    // The tool result in the checking activity precedes the notice to the issuer.
    let mut q = db.prepare_cached("SELECT e.seq,e.digest FROM events e JOIN objects b ON e.digest=b.digest
        WHERE e.work=?1 AND e.actor=?2 AND e.target=e.actor AND e.invocation=?3 AND e.kind='tool_result'
        AND CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.effect') END=?4")?;
    let mut rows = q.query(params![checking_work,event.actor,check_call,effect])?;
    let row = rows.next()?.ok_or_else(|| failure("No receiving result in the checking activity"))?;
    let n: i64 = row.get(0)?;
    let actual: Value = store::object(db, &row.get::<_,String>(1)?)?;
    if rows.next()?.is_some() || n <= issued.issue.sequence || n >= seq
        || actual["operation"] != op["id"] || actual["tool"] != op["tool"] || actual["result"] != body["result"]
    {
        return Err(failure("Checking result or event order is inconsistent"));
    }
    Ok((Link { call: issued.issue.invocation, operation: issued.operation, edition: edition.into(), issuer: issuer.into() }, matched))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn reordered_same_turn_delivery_alias_resolves_and_enforces_barriers() {
        // Reordered: command.local(ordinal=0) references result.deliver(ordinal=1).
        let ops = vec![
            json!({
                "id": "check1",
                "tool": "command.local",
                "input": {
                    "receiving": {"delivery": "$d1"},
                    "program": "echo",
                    "arguments": ["ok"]
                }
            }),
            json!({
                "id": "d1",
                "tool": "result.deliver",
                "input": {"title": "E1", "artifacts": []}
            }),
        ];
        let mut selected = ops[0].clone();
        resolve_receiving_delivery_alias(
            &mut selected,
            &ops,
            0,
            Some(("d1", "delivery:d-1@1")),
            || Ok(BTreeMap::from([("d1".to_owned(), "delivery:d-1@1".to_owned())])),
        )
        .expect("reordered command.local($d1) before result.deliver(d1) must resolve");
        assert_eq!(
            selected["input"]["receiving"]["delivery"],
            json!("delivery:d-1@1")
        );

        // Chained reordered: command.local($d1) -> result.deliver($a1) -> asset.save(a1).
        let chained_ops = vec![
            ops[0].clone(),
            json!({
                "id": "d1",
                "tool": "result.deliver",
                "input": {"title": "E1", "artifacts": ["$a1"]}
            }),
            json!({
                "id": "a1",
                "tool": "asset.save",
                "input": {"path": "out.txt", "text": "ok", "cues": ["c"]}
            }),
        ];
        let mut chained_selected = chained_ops[0].clone();
        resolve_receiving_delivery_alias(
            &mut chained_selected,
            &chained_ops,
            0,
            Some(("d1", "delivery:d-2@1")),
            || Ok(BTreeMap::from([("d1".to_owned(), "delivery:d-2@1".to_owned())])),
        )
        .expect("chained reordered receiving alias must resolve");
        assert_eq!(
            chained_selected["input"]["receiving"]["delivery"],
            json!("delivery:d-2@1")
        );

        // work.leave barrier prevents producer listed after work.leave from running before consumer.
        let barrier_ops = vec![
            ops[0].clone(),
            json!({"id": "leave1", "tool": "work.leave", "input": {"reason": "done"}}),
            ops[1].clone(),
        ];
        let mut barrier_selected = barrier_ops[0].clone();
        resolve_receiving_delivery_alias(
            &mut barrier_selected,
            &barrier_ops,
            0,
            Some(("d1", "delivery:d-1@1")),
            || Ok(BTreeMap::from([("d1".to_owned(), "delivery:d-1@1".to_owned())])),
        )
        .expect_err("producer after work.leave barrier must be rejected");

        // Non-result.deliver producer with matching id must be rejected.
        let wrong_tool_ops = vec![
            ops[0].clone(),
            json!({"id": "d1", "tool": "asset.save", "input": {"path": "a.txt", "text": "x", "cues": []}}),
        ];
        let mut wrong_tool_selected = wrong_tool_ops[0].clone();
        resolve_receiving_delivery_alias(
            &mut wrong_tool_selected,
            &wrong_tool_ops,
            0,
            Some(("d1", "delivery:d-1@1")),
            || Ok(BTreeMap::from([("d1".to_owned(), "delivery:d-1@1".to_owned())])),
        )
        .expect_err("non-result.deliver producer must be rejected");

        // Different decision (None) must be rejected.
        let mut diff_call_selected = ops[0].clone();
        resolve_receiving_delivery_alias(&mut diff_call_selected, &ops, 0, None, || {
            Ok(BTreeMap::new())
        })
        .expect_err("different issuing decision must be rejected");
    }
}
