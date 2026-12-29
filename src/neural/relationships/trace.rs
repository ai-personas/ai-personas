//! Offline evidence of what reached an observer's accepted decisions for one exact note.
use super::{read_note, store, Result};
use crate::neural::tray;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn matches_ref(value: &Value, reference: &str, aliases: &BTreeMap<String, String>) -> bool {
    value.as_str().is_some_and(|s| {
        s == reference || aliases.get(s).is_some_and(|resolved| resolved == reference)
    })
}

fn decision_aliases(
    db: &Connection,
    invocation: &str,
    actor: Option<&str>,
    decision: &Value,
) -> Result<BTreeMap<String, String>> {
    let mut aliases = BTreeMap::new();
    if let Some(actor) = actor {
        let mut stmt = db.prepare_cached(
            "SELECT e.digest FROM events e
             WHERE e.invocation=?1 AND e.actor=?2 AND e.target=?2 AND e.kind='tool_result'
             ORDER BY e.seq",
        )?;
        let digests: Vec<String> = stmt
            .query_map(params![invocation, actor], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for digest in digests {
            if let Ok(tr_body) = store::object::<Value>(db, &digest) {
                let Some(op_id) = tr_body["operation"].as_str() else {
                    continue;
                };
                let Some(result_digest) = tr_body["result"]
                    .as_str()
                    .and_then(|r| r.strip_prefix("object:"))
                else {
                    continue;
                };
                if let Ok(res_body) = store::object::<Value>(db, result_digest) {
                    if let Some(resolved_ref) = res_body["reference"].as_str() {
                        aliases.insert(format!("${op_id}"), resolved_ref.to_owned());
                    }
                }
            }
        }
    }
    for op in decision["operations"].as_array().into_iter().flatten() {
        if matches!(op["tool"].as_str(), Some("asset.read" | "persona.read")) {
            if let (Some(op_id), Some(target_ref)) =
                (op["id"].as_str(), op["input"]["reference"].as_str())
            {
                aliases
                    .entry(format!("${op_id}"))
                    .or_insert_with(|| target_ref.to_owned());
            }
        }
    }
    Ok(aliases)
}

pub fn trace(db: &Connection, reference: &str) -> Result<Value> {
    let note = store::exact(db, reference)?;
    read_note(db, None, &note, reference)?;
    let owner = &note.body["owner"];
    let mut calls = db.prepare("SELECT i.id,i.work,i.snapshot,i.response,strftime('%Y-%m-%d %H:%M UTC',i.updated,'unixepoch')
        FROM invocations i JOIN objects s ON i.snapshot=s.digest JOIN objects r ON i.response=r.digest
        WHERE i.actor=?1 AND i.state='accepted' AND (instr(s.bytes,CAST(?2 AS BLOB))>0 OR
        instr(r.bytes,CAST(?2 AS BLOB))>0 OR i.id=?3) ORDER BY i.updated DESC,i.rowid DESC")?;
    let mut rows = calls.query(params![
        owner.as_str(),
        reference,
        note.body["decision"].as_str()
    ])?;
    let mut decisions = Vec::new();
    let (mut cues, mut full, mut read_requests) = (0, 0, 0);
    while let Some(row) = rows.next()? {
        let (id, work, source, response, utc): (String, String, String, String, String) = (
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        );
        let snap: Value = store::object(db, &source)?;
        let decision: Value = store::object(db, &response)?;
        let data = &snap["data"];
        let mut signals = BTreeSet::new();
        if note.body["decision"] == id {
            signals.insert("authored");
        }
        let whole = |resource: &Value| {
            resource["reference"] == reference && resource["record"] == note.body
        };
        if !tray::has_context_recovery(data) {
            let in_notes = tray::relationship_notes(data)
                .iter()
                .any(|r| r["reference"] == reference);
            let in_peers = tray::peers_or_participants(data)
                .iter()
                .any(|p| p["your_relationship_note"] == reference);
            if in_notes || in_peers {
                cues += 1;
                signals.insert("cue");
            }
            let mut received = false;
            for resource in super::super::context::supplied_resources(data) {
                if whole(resource.value) {
                    signals.insert(match resource.via {
                        "selection" => "selected_body",
                        "asset.read" | "persona.read" => "read_body",
                        _ => "returned_body",
                    });
                    received = true;
                }
            }
            full += usize::from(received);
        }
        let aliases = decision_aliases(db, &id, owner.as_str(), &decision)?;
        if decision["next_context"]["references"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| {
                matches_ref(r, reference, &aliases)
                    || matches_ref(&r["reference"], reference, &aliases)
            })
        {
            signals.insert("selected_for_next");
        }
        for op in decision["operations"].as_array().into_iter().flatten() {
            let input = &op["input"];
            match op["tool"].as_str() {
                Some("asset.read" | "persona.read")
                    if matches_ref(&input["reference"], reference, &aliases) =>
                {
                    signals.insert("requested_read");
                }
                Some("relationship.record" | "relationship.retire")
                    if matches_ref(&input["base"], reference, &aliases) =>
                {
                    signals.insert("revised_from");
                }
                Some("peer.message" | "work.respond")
                    if input["references"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|r| matches_ref(r, reference, &aliases)) =>
                {
                    signals.insert("cited_in_message");
                }
                _ => {}
            }
        }
        if signals.contains("requested_read") {
            read_requests += 1;
        }
        if !signals.is_empty() {
            decisions.push(
                json!({"decision":format!("experience:{id}@1"),"input":format!("object:{source}"),
                "work":work,"accepted_utc":utc,"signals":signals}),
            );
        }
    }
    let mut shared=db.prepare("SELECT i.id,i.actor,i.work,i.snapshot,strftime('%Y-%m-%d %H:%M UTC',i.updated,'unixepoch')
        FROM invocations i JOIN objects s ON i.snapshot=s.digest WHERE i.state='accepted' AND i.actor<>?1
        AND instr(s.bytes,CAST(?2 AS BLOB))>0 ORDER BY i.updated DESC,i.rowid DESC")?;
    let mut other = shared.query(params![owner.as_str(), reference])?;
    let mut recipient_inputs = Vec::new();
    while let Some(row) = other.next()? {
        let (call, reader, work, source, utc): (String, String, String, String, String) = (
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        );
        let snapshot: Value = store::object(db, &source)?;
        if tray::has_context_recovery(&snapshot["data"]) {
            continue;
        }
        if let Some(shared) = super::super::context::supplied_resources(&snapshot["data"])
            .into_iter()
            .map(|r| r.value)
            .find(|v| {
                v["reference"] == reference
                    && v["record"] == note.body
                    && v["shared_by"] == *owner
                    && v["shared_via"].is_string()
            })
        {
            recipient_inputs.push(json!({"reader":reader,"work":work,"shared_via":shared["shared_via"],"accepted_utc":utc,
                "input":format!("object:{source}"),"decision":format!("experience:{call}@1")}));
        }
    }
    Ok(
        json!({"reference":reference,"owner":owner,"counterpart":note.body["counterpart"],"decisions":decisions,
        "recipient_inputs":recipient_inputs,"cue_decisions":cues,"body_decisions":full,"read_request_decisions":read_requests}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::relationships::Contact;

    #[test]
    fn trace_matches_persona_read_work_respond_aliases_and_peer_note_cues() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let counterpart = Contact::persona("bob");
        let key = crate::store::sha256_bytes(
            &serde_json::to_vec(&("alice", &counterpart)).expect("serialize key"),
        );
        let note_body = json!({
            "owner": "alice",
            "counterpart": counterpart,
            "status": "current",
            "interpretation": "reliable partner",
            "scope": "w1",
            "work": "w1",
            "decision": "inv-author"
        });
        let note_ref = store::write(db, "relationship", &key, 0, &note_body, Some("inv-author"))
            .expect("write note")
            .handle();

        // Decision 1: authors note via op "r1" and cites "$r1" in work.respond and next_context.
        let snap1 = store::put(db, &json!({"data": {"tray_2_commission": {"peers": [], "new_events": []}}}))
            .expect("snap1");
        let resp1 = store::put(
            db,
            &json!({
                "operations": [
                    {"id": "r1", "tool": "relationship.record", "input": {}},
                    {"id": "m1", "tool": "work.respond", "input": {"references": ["$r1"]}}
                ],
                "next_context": {"references": ["$r1"]}
            }),
        )
        .expect("resp1");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,created,updated) VALUES('inv-author','w1','alice','accepted',?1,?2,1,1)",
            params![snap1, resp1],
        )
        .expect("inv-author");
        let tr_res_digest = store::put(db, &json!({"reference": note_ref, "record": note_body}))
            .expect("tr result");
        store::event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "r1", "tool": "relationship.record", "result": format!("object:{tr_res_digest}")}),
            Some("inv-author"),
        )
        .expect("tool_result");

        // Decision 2: receives cue via peers[].your_relationship_note, reads body via persona.read,
        // and calls persona.read on the note.
        let snap2 = store::put(
            db,
            &json!({
                "data": {
                    "tray_2_commission": {
                        "peers": [{"persona": "bob", "your_relationship_note": note_ref}],
                        "new_events": [{
                            "kind": "tool_result",
                            "body": {"tool": "persona.read"},
                            "supplied_result": {"reference": note_ref, "record": note_body}
                        }]
                    }
                }
            }),
        )
        .expect("snap2");
        let resp2 = store::put(
            db,
            &json!({
                "operations": [
                    {"id": "rd1", "tool": "persona.read", "input": {"reference": note_ref}}
                ],
                "next_context": {"references": []}
            }),
        )
        .expect("resp2");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,created,updated) VALUES('inv-read','w1','alice','accepted',?1,?2,2,2)",
            params![snap2, resp2],
        )
        .expect("inv-read");

        let report = trace(db, &note_ref).expect("trace");
        assert_eq!(report["cue_decisions"], json!(1));
        assert_eq!(report["body_decisions"], json!(1));
        assert_eq!(report["read_request_decisions"], json!(1));

        let decisions = report["decisions"].as_array().expect("decisions array");
        assert_eq!(decisions.len(), 2);
        let author_dec = decisions
            .iter()
            .find(|d| d["decision"] == json!("experience:inv-author@1"))
            .expect("author decision");
        let author_signals: BTreeSet<&str> = author_dec["signals"]
            .as_array()
            .expect("signals")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(author_signals.contains("authored"));
        assert!(author_signals.contains("cited_in_message"));
        assert!(author_signals.contains("selected_for_next"));

        let read_dec = decisions
            .iter()
            .find(|d| d["decision"] == json!("experience:inv-read@1"))
            .expect("read decision");
        let read_signals: BTreeSet<&str> = read_dec["signals"]
            .as_array()
            .expect("signals")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(read_signals.contains("cue"));
        assert!(read_signals.contains("read_body"));
        assert!(read_signals.contains("requested_read"));
    }
}
