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
    let mut first = s.observation_through.unwrap_or(s.cursor);
    let mut last = None;
    if s.model.is_some() && store::head(db, "decision_effects", &s.invocation)?.is_some() {
        let effects = store::exact(db, &format!("decision_effects:{}@1", s.invocation))?;
        let resp: String = db.query_row(
            "SELECT response FROM invocations WHERE id=?1",
            [&s.invocation],
            |r| r.get(0),
        )?;
        if !store::written_by(db, &effects, &s.invocation)?
            || effects.body["owner"] != s.actor
            || effects.body["work"] != s.work
            || effects
                .body
                .get("model")
                .is_none_or(|v| *v != json!(s.model))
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
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        if seq <= first || last.is_some_and(|bound| seq > bound) {
            continue;
        }
        let event: Value = store::object(db, &row.get::<_, String>(1)?)?;
        if event["tool"] != tool || event["operation"] != id {
            continue;
        }
        let reference = event["result"]
            .as_str()
            .and_then(|s| s.strip_prefix("object:"))
            .ok_or_else(|| failure("Missing original candidate receipt"))?;
        let result: Value = store::object(db, reference)?;
        if result["candidate"] != handle {
            continue;
        }
        if found
            || result["active"] != false
            || result["model"] != body["model"]
            || body["model"] != wrapper_digest
            || result["model_object"] != format!("object:{wrapper_digest}")
            || result["probes"] != body["probes"]
            || result["numerical"] != body["numerical"]
            || body
                .get("numerical")
                .is_some_and(|v| *v != numerical_digest)
            || result["numerical_change"] != body["numerical_change"]
            || result
                .get("wrapper_digest")
                .is_some_and(|v| *v != wrapper_digest)
            || body
                .get("wrapper_digest")
                .is_some_and(|v| *v != wrapper_digest)
            || result
                .get("numerical_digest")
                .is_some_and(|v| *v != numerical_digest)
            || body
                .get("numerical_digest")
                .is_some_and(|v| *v != numerical_digest)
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
