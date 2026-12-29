//! Deliberate retrieval of a past choice should not make its author guess which
//! event happened afterwards. Return addresses, not a lesson or a claim that
//! chronological neighbors were caused by the choice. Never used to build an assessment arm.
use super::{Experience, VISIBLE};
use crate::neural::{failure, store, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_RECENT_PER_KIND: usize = 8;

fn is_bookkeeping_or_churn(kind: &str) -> bool {
    matches!(
        kind,
        "control_changed"
            | "configuration_changed"
            | "inference_recovery_scheduled"
            | "context_recovery_scheduled"
            | "output_recovery_scheduled"
            | "peer_paused"
            | "provider_failover"
            | "workspace_connection_changed"
            | "appraisal_selected"
            | "delegated_task_claimed"
            | "delegated_task_progress"
    )
}

struct KindBucket {
    count: i64,
    first: i64,
    latest: i64,
    recent: VecDeque<i64>,
}

impl KindBucket {
    fn new(seq: i64) -> Self {
        let mut recent = VecDeque::with_capacity(MAX_RECENT_PER_KIND);
        recent.push_back(seq);
        Self {
            count: 1,
            first: seq,
            latest: seq,
            recent,
        }
    }

    fn record(&mut self, seq: i64) {
        self.count += 1;
        self.latest = seq;
        if self.recent.len() == MAX_RECENT_PER_KIND {
            self.recent.pop_front();
        }
        self.recent.push_back(seq);
    }
}

pub(super) fn index(db: &Connection, choice: &Experience) -> Result<Option<Value>> {
    let Some(effects) = store::head(db, "decision_effects", &choice.id)? else {
        return Ok(None);
    };
    if !store::written_by(db, &effects, &choice.id)?
        || effects.body["owner"] != choice.actor
        || effects.body["work"] != choice.work
        || effects.body["response"] != format!("object:{}", choice.digest)
    {
        return Err(failure(
            "The recorded effects do not belong to this decision",
        ));
    }
    let last = effects.body["last_event"]
        .as_i64()
        .ok_or_else(|| failure("Missing decision boundary"))?;
    let address = |n: i64| format!("experience:event-{n}@1");

    let mut q = db.prepare_cached(
        "SELECT e.seq,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.tool') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.operation') END
         FROM events e JOIN objects o ON e.digest=o.digest
         WHERE e.actor=?1 AND e.target=?1 AND e.work=?2 AND e.invocation=?3 AND e.kind='tool_result'
         ORDER BY e.seq",
    )?;
    let mut direct_rows = q
        .query_map(params![choice.actor, choice.work, choice.id], |r| {
            let seq: i64 = r.get(0)?;
            Ok((
                seq,
                json!({
                    "experience": address(seq),
                    "tool": r.get::<_, Option<String>>(1)?,
                    "operation": r.get::<_, Option<String>>(2)?,
                }),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut delegated_q = db.prepare_cached(
        "SELECT e.seq,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.task_id') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.surface') END,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.status') END
         FROM events e
         JOIN objects o ON e.digest=o.digest
         JOIN delegated_tasks dt ON dt.task_id=CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.task_id') END
         WHERE e.work=?2 AND e.target=?1 AND e.kind='delegated_task_completed' AND e.invocation IS NULL
           AND e.actor='workcell:'||dt.task_id
           AND (dt.result_digest IS NULL OR dt.result_digest=e.digest)
           AND dt.work=?2 AND dt.actor=?1 AND dt.invocation=?3
         ORDER BY e.seq",
    )?;
    let mut direct_delegated_seqs = BTreeSet::new();
    for row in delegated_q.query_map(params![choice.actor, choice.work, choice.id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })? {
        let (seq, task_id, surface, status) = row?;
        direct_delegated_seqs.insert(seq);
        direct_rows.push((
            seq,
            json!({
                "experience": address(seq),
                "tool": "workcell.dispatch",
                "kind": "delegated_task_completed",
                "task_id": task_id,
                "surface": surface,
                "status": status,
            }),
        ));
    }
    direct_rows.sort_by_key(|(seq, _)| *seq);
    let direct: Vec<Value> = direct_rows.into_iter().map(|(_, v)| v).collect();

    // Older/later results of the very same operation (including delegated workcells
    // dispatched by this choice) are direct, regardless of when asynchronous dispatch
    // finished. Don't count them again as later checks.
    let sql = format!(
        "SELECT e.seq, e.actor, e.kind, e.invocation
         FROM events e
         WHERE e.work=?2 AND e.seq>?3 AND {VISIBLE}
           AND ((e.actor=?1 AND e.target=?1 AND e.kind='tool_result' AND e.invocation IS NOT NULL AND e.invocation<>?4)
             OR ((e.actor<>?1 OR e.invocation IS NULL) AND e.target IN (?1,'*')))
         ORDER BY e.seq ASC"
    );
    let mut query = db.prepare_cached(&sql)?;
    let mut rows = query.query(params![choice.actor, choice.work, last, choice.id])?;

    let mut tool_count = 0i64;
    let mut tool_first = None;
    let mut tool_latest = None;
    let mut bookkeeping_count = 0i64;
    let mut recv_count = 0i64;
    let mut recv_first = None;
    let mut recv_latest = None;
    let mut by_kind: BTreeMap<String, KindBucket> = BTreeMap::new();

    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        if direct_delegated_seqs.contains(&seq) {
            continue;
        }
        let actor: String = row.get(1)?;
        let kind: String = row.get(2)?;
        let invocation: Option<String> = row.get(3)?;
        if actor == choice.actor && invocation.is_some() {
            tool_count += 1;
            tool_first.get_or_insert(seq);
            tool_latest = Some(seq);
        } else if is_bookkeeping_or_churn(&kind) {
            bookkeeping_count += 1;
        } else {
            recv_count += 1;
            recv_first.get_or_insert(seq);
            recv_latest = Some(seq);
            by_kind
                .entry(kind)
                .and_modify(|bucket| bucket.record(seq))
                .or_insert_with(|| KindBucket::new(seq));
        }
    }

    let mut view = json!({
        "decision_effects": effects.reference.handle(),
        "after_event": last,
        "operation_results": direct,
        "bookkeeping_count": bookkeeping_count,
        "meaning": "Addresses, not bodies. Later does not mean caused by this choice. Directly linked replies are in linked_responses_now. Select the choice and an outcome together to interpret them.",
    });
    if let (Some(first), Some(latest)) = (tool_first, tool_latest) {
        view["later_tool_observations"] = json!({
            "count": tool_count,
            "first": address(first),
            "latest": address(latest),
        });
    }
    if let (Some(first), Some(latest)) = (recv_first, recv_latest) {
        let mut kind_map = serde_json::Map::new();
        for (kind, bucket) in by_kind {
            kind_map.insert(
                kind,
                json!({
                    "count": bucket.count,
                    "first": address(bucket.first),
                    "latest": address(bucket.latest),
                    "recent": bucket.recent.into_iter().map(address).collect::<Vec<_>>(),
                }),
            );
        }
        view["later_received_in_activity"] = json!({
            "count": recv_count,
            "first": address(first),
            "latest": address(latest),
            "by_kind": kind_map,
        });
    }
    Ok(Some(view))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_sources_attaches_workcell_results_filters_churn_and_partitions_by_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut resp_digest = String::new();
        let mut tool_seq = 0i64;
        let mut user1_seq = 0i64;
        let mut review_seq = 0i64;
        let mut completed_seq = 0i64;
        let mut user2_seq = 0i64;
        let mut later_tool_seq = 0i64;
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
                Some("call-0"),
            )?;

            let snap_digest = store::put(tx, &json!({"invocation": "call-1"}))?;
            resp_digest = store::put(tx, &json!({"invocation": "call-1", "operations": []}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                 VALUES('call-1','w1','alice','accepted',?1,?2,NULL,1000,1000)",
                params![snap_digest, resp_digest],
            )?;
            let first_exclusive = tx.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| {
                r.get::<_, i64>(0)
            })?;
            tool_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "op1", "tool": "workcell.dispatch", "result": format!("object:{resp_digest}")}),
                Some("call-1"),
            )?;
            store::write(
                tx,
                "decision_effects",
                "call-1",
                0,
                &json!({
                    "owner": "alice",
                    "work": "w1",
                    "response": format!("object:{resp_digest}"),
                    "first_event_exclusive": first_exclusive,
                    "last_event": tool_seq,
                }),
                Some("call-1"),
            )?;

            let brief_digest = store::put(tx, &json!({"brief": "run benchmark"}))?;
            let wc_result = json!({
                "task_id": "wc_deadbeef",
                "surface": "claude",
                "status": "failed",
                "summary": "benchmark failed",
                "artifacts": [],
            });
            let wc_digest = store::put(tx, &wc_result)?;
            tx.execute(
                "INSERT INTO delegated_tasks(
                    task_id, work, actor, invocation, outbox_id, surface, status,
                    brief_digest, result_digest, lease_token_hash, lease_expires_at,
                    pid, proc_start_ticks, revision, created, updated
                 ) VALUES('wc_deadbeef','w1','alice','call-1',NULL,'claude','failed',?1,?2,'hash',9999,NULL,NULL,2,1000,1001)",
                params![brief_digest, wc_digest],
            )?;

            // Substantive intermediate events and churn after decision boundary.
            user1_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "first note"}),
                None,
            )?;
            review_seq = store::event(
                tx,
                "w1",
                "bob",
                "*",
                "package_review",
                &json!({"reference": "package_review:r1@1", "criterion": "fit", "verdict": "concerns"}),
                Some("call-bob-1"),
            )?;
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES('w1','workcell:wc_deadbeef','alice','delegated_task_completed',?1,NULL,1002)",
                params![wc_digest],
            )?;
            completed_seq = tx.last_insert_rowid();

            for kind in [
                "delegated_task_claimed",
                "delegated_task_progress",
                "control_changed",
                "configuration_changed",
                "inference_recovery_scheduled",
                "peer_paused",
            ] {
                store::event(tx, "w1", "runtime", "*", kind, &json!({"note": kind}), None)?;
            }

            user2_seq = store::event(
                tx,
                "w1",
                "dev",
                "alice",
                "user_message",
                &json!({"text": "follow up note"}),
                None,
            )?;
            later_tool_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"operation": "op2", "tool": "asset.read", "result": format!("object:{resp_digest}")}),
                Some("call-2"),
            )?;
            Ok(())
        })
        .expect("create outcome_sources test store");

        let choice = Experience {
            id: "call-1".to_owned(),
            work: "w1".to_owned(),
            actor: "alice".to_owned(),
            target: "alice".to_owned(),
            kind: "accepted_decision".to_owned(),
            digest: resp_digest,
            invocation: Some("call-1".to_owned()),
            created: 1000,
        };
        let out = index(&store.db, &choice)
            .expect("index outcome sources")
            .expect("some outcome index");

        let op_results = out["operation_results"]
            .as_array()
            .expect("operation_results array");
        assert_eq!(op_results.len(), 2);
        assert_eq!(
            op_results[0]["experience"],
            json!(format!("experience:event-{tool_seq}@1"))
        );
        assert_eq!(
            op_results[1]["experience"],
            json!(format!("experience:event-{completed_seq}@1"))
        );
        assert_eq!(op_results[1]["kind"], json!("delegated_task_completed"));
        assert_eq!(op_results[1]["task_id"], json!("wc_deadbeef"));
        assert_eq!(op_results[1]["status"], json!("failed"));

        assert_eq!(out["bookkeeping_count"], json!(6));

        let later = &out["later_received_in_activity"];
        assert_eq!(later["count"], json!(3));
        assert_eq!(
            later["first"],
            json!(format!("experience:event-{user1_seq}@1"))
        );
        assert_eq!(
            later["latest"],
            json!(format!("experience:event-{user2_seq}@1"))
        );
        assert_eq!(
            later["by_kind"]["package_review"]["recent"],
            json!([format!("experience:event-{review_seq}@1")])
        );
        assert_eq!(
            later["by_kind"]["user_message"]["recent"],
            json!([
                format!("experience:event-{user1_seq}@1"),
                format!("experience:event-{user2_seq}@1"),
            ])
        );
        assert_eq!(
            out["later_tool_observations"]["latest"],
            json!(format!("experience:event-{later_tool_seq}@1"))
        );
    }
}
