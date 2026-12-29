//! A caller cannot turn a file or an owner label into an adoptable candidate.
//! Bind the exact candidate edition to the private receipt of the issuing choice,
//! preserving separate `wrapper_digest` and `numerical_digest` verification.
use crate::neural::{failure, provider_evidence::Accepted, store, Result};
use crate::persona_model::{FeatureContract, ModelPackage};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct IssuedDigests {
    pub wrapper_digest: String,
    pub numerical_digest: String,
}

pub(super) fn receipt(
    db: &Connection,
    source: &Accepted,
    record: &store::Record,
    proposed: &ModelPackage,
    contract: &FeatureContract,
    op: (&str, &str),
) -> Result<Option<IssuedDigests>> {
    let s = &source.snapshot;
    let wrapper_digest = proposed.digest().map_err(failure)?;
    let numerical_digest = proposed.numerical_digest(contract).map_err(failure)?;
    let mut first = s.observation_through;
    let mut last = None;
    if s.model.is_some() {
        let effects = store::exact(db, &format!("decision_effects:{}@1", s.invocation))?;
        let resp: String = db.query_row(
            "SELECT response FROM invocations WHERE id=?1",
            [&s.invocation],
            |r| r.get(0),
        )?;
        if !store::written_by(db, &effects, &s.invocation)?
            || effects.body["owner"] != s.actor
            || effects.body["work"] != s.work
            || effects.body["model"] != json!(s.model)
            || effects.body["response"] != format!("object:{resp}")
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
    let (tool, id) = op;
    let mut q = db.prepare_cached(
        "SELECT seq, digest FROM events WHERE work=?1 AND actor=?2 AND target=?2 AND invocation=?3 AND kind='tool_result'",
    )?;
    let mut rows = q.query(params![s.work, s.actor, s.invocation])?;
    let handle = record.reference.handle();
    let body = &record.body;
    let mut found = false;
    let mut matched_op_rows = 0usize;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        if seq <= first || last.is_some_and(|bound| seq > bound) {
            continue;
        }
        let event: Value = store::object(db, &row.get::<_, String>(1)?)?;
        if event["tool"] != tool || event["operation"] != id {
            continue;
        }
        matched_op_rows += 1;
        if matched_op_rows > 1 || event["context"] != "complete" {
            return Err(failure(
                "The candidate differs from its unique issuing receipt",
            ));
        }
        let reference = event["result"]
            .as_str()
            .and_then(|s| s.strip_prefix("object:"))
            .ok_or_else(|| failure("Missing original candidate receipt"))?;
        let result: Value = store::object(db, reference)?;
        if result["candidate"] != handle {
            continue;
        }
        if result["active"] != false
            || result["model"] != body["model"]
            || body["model"] != wrapper_digest
            || result["model_object"] != format!("object:{wrapper_digest}")
            || result["probes"] != body["probes"]
            || result["numerical"] != body["numerical"]
            || body["numerical"] != numerical_digest
            || result["numerical_change"] != body["numerical_change"]
        {
            return Err(failure(
                "The candidate differs from its unique issuing receipt",
            ));
        }
        found = true;
    }
    Ok(found.then_some(IssuedDigests {
        wrapper_digest,
        numerical_digest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::context::Snapshot;
    use std::collections::BTreeMap;

    fn test_accepted(work: &str, actor: &str, invocation: &str) -> Accepted {
        Accepted {
            input_digest: "input-digest".to_owned(),
            receipt_digest: "receipt-digest".to_owned(),
            snapshot: Snapshot {
                contract_object: "object:contract".to_owned(),
                invocation: invocation.to_owned(),
                persona_revision: 1,
                participation_revision: 1,
                work: work.to_owned(),
                actor: actor.to_owned(),
                epoch: 0,
                model: None,
                cursor: 0,
                observation_through: 0,
                work_delivery_head: None,
                data: json!({}),
                data_order: Vec::new(),
                nested_data_order: BTreeMap::new(),
                supplied_references: Vec::new(),
                tool_names: Vec::new(),
                image_blobs: Vec::new(),
            },
            response: json!({}),
            binding: "provider_completion",
        }
    }

    #[test]
    fn receipt_requires_complete_context_and_unique_operation_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: "alice".to_owned(),
            contract: contract.digest().expect("contract digest"),
            predecessor: None,
            hidden_units: 0,
            parameters: Vec::new(),
            intent: "initial".to_owned(),
            evidence: Vec::new(),
        };
        let wrapper = pkg.digest().expect("wrapper");
        let numerical = pkg.numerical_digest(&contract).expect("numerical");
        let cand_body = json!({
            "owner": "alice",
            "model": wrapper,
            "numerical": numerical,
            "numerical_change": null,
            "probes": []
        });
        let result_body = json!({
            "candidate": "candidate:c1@1",
            "active": false,
            "model": wrapper,
            "model_object": format!("object:{wrapper}"),
            "probes": [],
            "numerical": numerical,
            "numerical_change": null
        });

        let s = store::Store::create(dir.path(), |tx| {
            let result_digest = store::put(tx, &result_body)?;
            store::write(tx, "candidate", "c1", 0, &cand_body, Some("call-1"))?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "op-incomplete",
                    "tool": "persona.initialize",
                    "result": format!("object:{result_digest}"),
                    "context": "partial"
                }),
                Some("call-1"),
            )?;
            store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({
                    "operation": "op-valid",
                    "tool": "persona.initialize",
                    "result": format!("object:{result_digest}"),
                    "context": "complete"
                }),
                Some("call-1"),
            )?;
            Ok(())
        })
        .expect("store");
        let db = &s.db;
        let record = store::exact(db, "candidate:c1@1").expect("candidate");
        let source = test_accepted("w1", "alice", "call-1");

        // Incomplete context must fail.
        assert!(receipt(
            db,
            &source,
            &record,
            &pkg,
            &contract,
            ("persona.initialize", "op-incomplete"),
        )
        .is_err());

        // Complete unique receipt succeeds.
        let ok = receipt(
            db,
            &source,
            &record,
            &pkg,
            &contract,
            ("persona.initialize", "op-valid"),
        )
        .expect("valid receipt");
        assert!(ok.is_some());

        // Adding a duplicate tool_result for the same operation must fail.
        let result_digest = store::put(db, &result_body).expect("put result");
        store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({
                "operation": "op-valid",
                "tool": "persona.initialize",
                "result": format!("object:{result_digest}"),
                "context": "complete"
            }),
            Some("call-1"),
        )
        .expect("dup event");
        assert!(receipt(
            db,
            &source,
            &record,
            &pkg,
            &contract,
            ("persona.initialize", "op-valid"),
        )
        .is_err());
    }
}
