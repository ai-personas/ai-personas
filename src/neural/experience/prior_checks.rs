//! Receiving runs completed before a later issue. The default requires the
//! whole file set; a reader can instead follow one explicitly selected revision.
use super::{receiving, Experience, EVENTS, VISIBLE};
use crate::neural::{activity_sources::delivery, failure, store, Result};
use clap::Args;
use rusqlite::{params, Connection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PriorChecks {
    /// Exact delivery whose earlier file checks you want to trace.
    pub delivery: String,
    /// Follow one exact issued asset revision, even in a different file set or dispatch.
    /// Omit for full-edition runs on the identical set of revisions at original paths.
    #[arg(long, value_name = "ASSET_REVISION")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long, default_value_t = page_size())]
    #[serde(default = "page_size")]
    pub page_size: usize,
}
fn page_size() -> usize {
    8
}

const SET: &str = "SELECT ref,NULL FROM issues WHERE ref!=?2 AND json_valid(body)
    AND (SELECT count(DISTINCT a.value) FROM json_each(body,'$.artifacts') a)=json_array_length(?3)
    AND NOT EXISTS(SELECT value FROM json_each(?3) EXCEPT SELECT value FROM json_each(body,'$.artifacts'))";
// A file being present in an edition does not mean every dispatch staged it.
// These predicates only locate candidates. The row reader verifies the actual
// choice, issue, receipt, staged files, notice and event order before display.
const FILE: &str = "SELECT ref,NULL FROM issues WHERE ref!=?2 AND json_valid(body)
    AND EXISTS(SELECT 1 FROM json_each(body,'$.artifacts') WHERE value=?3)
    UNION ALL
    SELECT ref,CAST(d.key AS INTEGER)+1 FROM issues,json_each(body,'$.dispatches') d WHERE ref!=?2 AND json_valid(body)
    AND EXISTS(SELECT 1 FROM json_each(d.value,'$.artifacts') WHERE value=?3)";

pub fn prior_checks(db: &Connection, actor: Option<&str>, query: &PriorChecks) -> Result<Value> {
    if query.page_size == 0 {
        return Err(failure("Choose a positive page size"));
    }
    let selected = delivery::edition(db, &query.delivery)?;
    let members: BTreeSet<_> = selected.members.iter().collect();
    let (candidates, key, scope) = if let Some(file) = &query.file {
        selected.verified_member(db, file)?;
        (FILE, file.clone(), "Earlier receiving runs that staged this exact file revision before this issue. Other files and instructions may differ. Staging does not establish what the process read or validated.")
    } else {
        (SET, serde_json::to_string(&members)?, "Earlier full-edition runs on the identical asset revisions at their original paths, before this issue. Instructions and judgments belong to their own editions.")
    };
    let mut items = Vec::new();
    let mut total = 0usize;
    let mut unverified_count = 0usize;
    if !members.is_empty() {
        let sql = format!(
            "WITH issues(ref,body) AS (
            SELECT 'delivery:'||v.id||'@'||v.revision,CAST(o.bytes AS TEXT)
            FROM versions v JOIN objects o ON o.digest=v.digest WHERE v.kind='delivery'
            AND json_valid(CAST(o.bytes AS TEXT))
        ), candidates(ref,slip) AS ({candidates})
        {EVENTS} JOIN objects notice ON notice.digest=e.digest
        JOIN candidates c ON
            c.ref=CASE WHEN json_valid(CAST(notice.bytes AS TEXT)) THEN json_extract(CAST(notice.bytes AS TEXT),'$.delivery') END
            AND c.slip IS CASE WHEN json_valid(CAST(notice.bytes AS TEXT)) THEN json_extract(CAST(notice.bytes AS TEXT),'$.dispatch') END
        WHERE e.kind='delivery_check' AND e.seq<?4 AND (?1 IS NULL OR {VISIBLE})
        ORDER BY e.seq DESC"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut rows = stmt.query(params![actor, query.delivery, key, selected.issue.sequence])?;
        while let Some(row) = rows.next()? {
            let e = Experience::row(row)?;
            let Ok(body) = store::object::<Value>(db, &e.digest) else {
                unverified_count += 1;
                continue;
            };
            let Ok((linked, staged)) = receiving::check(db, &e, &body, query.file.as_deref()) else {
                unverified_count += 1;
                continue;
            };
            let Ok(prior) = store::exact(db, &linked.edition) else {
                unverified_count += 1;
                continue;
            };
            if total >= query.offset && items.len() < query.page_size {
                let mut item = json!({
                    "observation": e.metadata()["reference"],
                    "earlier_edition": linked.edition,
                    "title": prior.body["title"],
                    "issuer": linked.issuer,
                    "checker": e.actor,
                    "checking_choice": format!("experience:{}@1", e.invocation.unwrap_or_default()),
                    "issued_by_choice": format!("experience:{}@1", linked.call),
                    "purpose": body["purpose"],
                    "program": body["program"],
                    "receipt": body["receipt"],
                    "process_started": body["process_started"],
                    "exit_code": body["exit_code"],
                    "success": body["success"],
                    "missing_outputs": body["missing_outputs"],
                    "timed_out": body["timed_out"],
                    "cancelled": body["cancelled"],
                    "error": body["error"],
                    "receiving_environment": body["receiving_environment"],
                });
                if let Some(staged) = staged {
                    item["staged_file"] = staged;
                    item["dispatch"] = body["dispatch"].clone();
                    item["files_staged"] = body["files_staged"].clone();
                }
                items.push(item);
            }
            total += 1;
        }
    }
    let mut report = json!({
        "delivery": query.delivery,
        "at_issue_event": selected.issue.sequence,
        "file_revisions": members.len(),
        "scope": scope,
        "total": total,
        "unverified_count": unverified_count,
        "offset": query.offset,
        "page_size": query.page_size,
        "items": items,
    });
    if let Some(file) = &query.file {
        report["file"] = json!(file);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::{commands::local, operations, protocol::PublicationKind, tools};
    use std::collections::BTreeMap;

    #[test]
    fn prior_checks_includes_prelaunch_failures_and_skips_unverified_candidates() {
        let dir = tempfile::tempdir().expect("tempdir");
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

            let blob_digest = store::put_bytes(tx, "text/plain", b"hello artifact")?;
            store::write(
                tx,
                "asset",
                "a1",
                0,
                &json!({
                    "path": "report.txt",
                    "blob": blob_digest,
                    "owner": "alice",
                    "work": "w1",
                    "last_content_author": "alice",
                }),
                Some("call-asset"),
            )?;

            // Issue delivery:d1@1 in call-d1.
            let deliver1 = tools::Deliver {
                title: "Draft 1".to_owned(),
                artifacts: vec!["asset:a1@1".to_owned()],
                dispatches: Vec::new(),
                review_inputs: Vec::new(),
                reviews: Vec::new(),
                scope: tools::DeliveryScope::ClaimedComplete,
                supported_use: "test run".to_owned(),
                evidence: Vec::new(),
                remaining: Vec::new(),
                outcomes: Vec::new(),
            };
            let op_d1 = json!({
                "id": "deliver1",
                "tool": "result.deliver",
                "input": serde_json::to_value(&deliver1)?,
            });
            let (snap_d1, resp_d1_digest, first_d1) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-d1",
                json!({
                    "work": {"reference": "work:w1@1"},
                    "tray_2_commission": {"new_events": []},
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([op_d1]),
                json!({"kind": "no_change"}),
                None,
            )?;
            let d1_body = operations::delivery_body(&deliver1, &snap_d1)?;
            store::write(tx, "delivery", "d1", 0, &d1_body, Some("call-d1"))?;
            let d1_notice = PublicationKind::Delivery.notice("delivery:d1@1", &d1_body);
            store::event(tx, "w1", "alice", "*", "delivery", &d1_notice, Some("call-d1"))?;
            let d1_tr_digest = store::put(
                tx,
                &json!({"reference": "delivery:d1@1", "user_accepted": false}),
            )?;
            let d1_tr_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "deliver1",
                    "tool": "result.deliver",
                    "result": format!("object:{d1_tr_digest}"),
                    "context": "complete",
                }),
                Some("call-d1"),
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_d1,
                &resp_d1_digest,
                first_d1,
                d1_tr_seq,
            )?;

            // Verified pre-launch failure receiving check on delivery:d1@1.
            let subject = local::Receiving {
                delivery: "delivery:d1@1".to_owned(),
                dispatch: None,
                purpose: "verify packaged output".to_owned(),
            };
            let run_input = local::Run {
                program: "missing-checker".to_owned(),
                command: None,
                directory: Some(local::Directory::Scratch),
                receiving: Some(subject.clone()),
                arguments: Vec::new(),
                files: BTreeMap::new(),
                outputs: Vec::new(),
                outputs_optional: Vec::new(),
                stdin: None,
                stdin_text: None,
                return_text: std::collections::BTreeSet::new(),
                timeout_seconds: None,
            };
            let op_chk = json!({
                "id": "chk1",
                "tool": "command.local",
                "input": serde_json::to_value(&run_input)?,
            });
            let (snap_chk, resp_chk_digest, first_chk) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-chk",
                json!({
                    "work": {"reference": "work:w1@1"},
                    "tray_2_commission": {"new_events": []},
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([op_chk.clone()]),
                json!({"kind": "no_change"}),
                None,
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_chk,
                &resp_chk_digest,
                first_chk,
                first_chk,
            )?;
            let run_body = json!({
                "format": "local-project-run-v1",
                "origin": "persona",
                "work": "w1",
                "actor": "alice",
                "invocation": "call-chk",
                "operation": "chk1",
                "argv0": "missing-checker",
                "arguments": [],
                "intent": serde_json::to_value(&run_input)?,
                "receiving": serde_json::to_value(&subject)?,
                "host": {
                    "directory_mode": "scratch",
                    "receiving_environment": {"kind": "local", "label": "scratch-host"},
                },
                "files_supplied": {},
                "process_started": false,
                "exit_code": null,
                "success": false,
                "timed_out": false,
                "cancelled": false,
                "missing_outputs": [],
                "error": "binary not found",
            });
            store::write(tx, "command_run", "run1", 0, &run_body, Some("call-chk"))?;
            let result_obj = json!({
                "receipt": "command_run:run1@1",
                "result": run_body,
            });
            let op_chk_digest = store::put(tx, &op_chk)?;
            let result_digest = store::put(tx, &result_obj)?;
            tx.execute(
                "INSERT INTO outbox(id,invocation,ordinal,work,actor,operation,state,result)
                 VALUES('eff-chk1','call-chk',0,'w1','alice',?1,'completed',?2)",
                params![op_chk_digest, result_digest],
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "chk1",
                    "tool": "command.local",
                    "effect": "eff-chk1",
                    "result": format!("object:{result_digest}"),
                    "context": "complete",
                }),
                Some("call-chk"),
            )?;
            let notice = local::receiving_notice(&subject, "eff-chk1", &result_obj, &result_digest);
            store::event(tx, "w1", "alice", "*", "delivery_check", &notice, Some("call-chk"))?;

            // Add an unverified candidate delivery_check on delivery:d1@1 (no outbox / bogus receipt).
            store::event(
                tx,
                "w1",
                "alice",
                "*",
                "delivery_check",
                &json!({
                    "delivery": "delivery:d1@1",
                    "dispatch": null,
                    "purpose": "corrupt check",
                    "checking_work": "w1",
                    "effect": "eff-missing",
                    "receipt": "command_run:missing@1",
                    "result": format!("object:{result_digest}"),
                    "process_started": true,
                }),
                Some("call-chk"),
            )?;

            // Issue later delivery:d2@1 on the identical asset revision set.
            let deliver2 = tools::Deliver {
                title: "Draft 2".to_owned(),
                artifacts: vec!["asset:a1@1".to_owned()],
                dispatches: Vec::new(),
                review_inputs: Vec::new(),
                reviews: Vec::new(),
                scope: tools::DeliveryScope::ClaimedComplete,
                supported_use: "test run 2".to_owned(),
                evidence: Vec::new(),
                remaining: Vec::new(),
                outcomes: Vec::new(),
            };
            let op_d2 = json!({
                "id": "deliver2",
                "tool": "result.deliver",
                "input": serde_json::to_value(&deliver2)?,
            });
            let (snap_d2, resp_d2_digest, first_d2) = super::super::test_support::stage_decision_prefix(
                tx,
                "w1",
                "alice",
                "call-d2",
                json!({
                    "work": {"reference": "work:w1@1"},
                    "tray_2_commission": {"new_events": []},
                    "tray_3_chosen_pages": {"selected_resources": []},
                    "tray_4_receipt": {},
                }),
                json!([op_d2]),
                json!({"kind": "no_change"}),
                None,
            )?;
            let d2_body = operations::delivery_body(&deliver2, &snap_d2)?;
            store::write(tx, "delivery", "d2", 0, &d2_body, Some("call-d2"))?;
            let d2_notice = PublicationKind::Delivery.notice("delivery:d2@1", &d2_body);
            store::event(tx, "w1", "alice", "*", "delivery", &d2_notice, Some("call-d2"))?;
            let d2_tr_digest = store::put(
                tx,
                &json!({"reference": "delivery:d2@1", "user_accepted": false}),
            )?;
            let d2_tr_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "deliver2",
                    "tool": "result.deliver",
                    "result": format!("object:{d2_tr_digest}"),
                    "context": "complete",
                }),
                Some("call-d2"),
            )?;
            super::super::test_support::finish_decision_effects(
                tx,
                &snap_d2,
                &resp_d2_digest,
                first_d2,
                d2_tr_seq,
            )?;
            Ok(())
        })
        .expect("create prior_checks test store");

        let report = prior_checks(
            &store.db,
            Some("alice"),
            &PriorChecks {
                delivery: "delivery:d2@1".to_owned(),
                file: None,
                offset: 0,
                page_size: 8,
            },
        )
        .expect("prior_checks must skip unverified candidates and return pre-launch failures");

        assert_eq!(report["total"], json!(1));
        assert_eq!(report["unverified_count"], json!(1));
        let items = report["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["earlier_edition"], json!("delivery:d1@1"));
        assert_eq!(items[0]["process_started"], json!(false));
        assert_eq!(items[0]["error"], json!("binary not found"));
        assert_eq!(items[0]["program"], json!("missing-checker"));
        assert_eq!(
            items[0]["receiving_environment"],
            json!({"kind": "local", "label": "scratch-host"})
        );
    }
}
