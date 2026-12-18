//! A command returns an index of the files it captured, not their bodies.
//! Continuity already links the receipts seen in the preceding accepted choice.
//! Resolve a deliberately named byte object against that observation on demand;
//! don't replay an output list, infer a host filename or grow supplied_references.
use crate::neural::{commands, context::Snapshot, failure, provider_evidence, store, tray, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

/// One witness that these exact bytes were captured. There may be multiple
/// paths/runs with identical bytes; this is not a claim of original authorship.
pub(in crate::neural) fn observed(
    db: &Connection,
    seen: &Snapshot,
    reference: &str,
    linked: Option<&[Value]>,
) -> Result<Option<Value>> {
    if seen.model.is_none() || tray::has_context_recovery(&seen.data) {
        return Ok(None);
    }
    for e in tray::new_events(&seen.data) {
        let body = &e["body"];
        let tool = &body["tool"];
        if e["kind"] != "tool_result"
            || e["actor"] != seen.actor
            || e["target"] != seen.actor
            || body["context"] != "complete"
            || !matches!(tool.as_str(), Some("command.local" | "command.run"))
            || linked.is_some_and(|p| {
                !p.iter()
                    .any(|v| &v["tool"] == tool && v["result"] == body["result"])
            })
        {
            continue;
        }
        let supplied = &e["supplied_result"];
        let Some((path, file)) = supplied["result"]["outputs"]
            .as_object()
            .into_iter()
            .flatten()
            .find(|(_, file)| file["object"] == reference)
        else {
            continue;
        };
        let receipt = supplied["receipt"]
            .as_str()
            .ok_or_else(|| failure("Missing observed command receipt"))?;
        let seq = e["event"]
            .as_i64()
            .ok_or_else(|| failure("Missing command result event"))?;
        let (digest, operation, result, call, ordinal): (String, String, String, String, i64) = db.query_row(
            "SELECT e.digest,o.operation,o.result,i.id,o.ordinal FROM events e JOIN outbox o ON o.id=?4
             AND o.invocation=e.invocation AND o.work=e.work AND o.actor=e.actor
             JOIN invocations i ON i.id=o.invocation AND i.actor=e.actor AND i.work=e.work
             WHERE e.seq=?1 AND e.work=?2 AND e.actor=?3 AND e.target=e.actor AND e.kind='tool_result'
             AND o.state='completed' AND i.state='accepted'",
            params![seq, seen.work, seen.actor, body["effect"].as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let command: Value = store::object(db, &operation)?;
        let returned: Value = store::object(db, &result)?;
        let record = store::exact(db, receipt)?;
        let run = &record.body;
        let acting = provider_evidence::accepted(db, &seen.actor, &call, true)?;
        let chosen = &acting.response["operations"][usize::try_from(ordinal)?];
        let intent = if tool == "command.local" {
            if run["format"] != "local-project-run-v1" || run["process_started"] != true {
                return Err(failure("No launched local command for this capture"));
            }
            json!(commands::local::Run::deserialize(&command["input"])?)
        } else {
            if run["format"] != "portable-command-run-v1" {
                return Err(failure("No portable command receipt for this capture"));
            }
            json!(commands::Run::deserialize(&command["input"])?)
        };
        let size: i64 = db.query_row(
            "SELECT length(bytes) FROM objects WHERE digest=?1",
            [reference.strip_prefix("object:")],
            |r| r.get(0),
        )?;
        if e["digest"] != digest
            || e["invocation"] != call
            || e["experience"] != format!("experience:event-{seq}@1")
            || seq > seen.observation_through.unwrap_or(seen.cursor)
            || body != &store::object::<Value>(db, &digest)?
            || body["result"] != format!("object:{result}")
            || command["tool"] != *tool
            || command["id"] != body["operation"]
            || record.reference.kind != "command_run"
            || record.reference.handle() != receipt
            || !store::written_by(db, &record, &call)?
            || returned["receipt"] != receipt
            || &returned["result"] != run
            || run["actor"] != seen.actor
            || run["work"] != seen.work
            || run["origin"] != "persona"
            || run["invocation"] != call
            || run["operation"] != command["id"]
            || acting.snapshot.work != seen.work
            || chosen["id"] != command["id"]
            || chosen["tool"] != *tool
            || chosen["input"]["outputs"] != command["input"]["outputs"]
            || chosen["input"]["outputs_optional"] != command["input"]["outputs_optional"]
            || run["intent"] != intent
            || [
                "format",
                "actor",
                "work",
                "origin",
                "invocation",
                "operation",
            ]
            .iter()
            .any(|k| supplied["result"][k] != run[k])
            || run["outputs"] != supplied["result"]["outputs"]
            || file["bytes"].as_i64() != Some(size)
            || (!command["input"]["outputs"]
                .as_array()
                .is_some_and(|names| names.iter().any(|p| p == path))
                && !command["input"]["outputs_optional"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|p| p == path)))
        {
            return Err(failure(
                "The observed file capture differs from its completed command receipt",
            ));
        }
        return Ok(Some(
            json!({"seen_in":format!("experience:{}@1", seen.invocation),"event":e["experience"],
            "command_receipt":receipt,"path":path,"object":reference,"bytes":size}),
        ));
    }
    Ok(None)
}

fn previous_command(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
) -> Result<Option<Value>> {
    let continuity = tray::decision_continuity(&current.data);
    let prior = &continuity["previous_work_decision"];
    let Some(cues) =
        continuity["same_tool_sequence"]["results_available_to_previous_decision"].as_array()
    else {
        return Ok(None);
    };
    if !cues
        .iter()
        .any(|c| matches!(c["tool"].as_str(), Some("command.local" | "command.run")))
    {
        return Ok(None);
    }
    let row: Option<(String, String, String)> = db
        .query_row(
            "SELECT id,snapshot,response FROM invocations WHERE actor=?1 AND work=?2 AND state='accepted'
         AND rowid < (SELECT rowid FROM invocations WHERE id=?3 AND actor=?1 AND work=?2) ORDER BY rowid DESC LIMIT 1",
            params![current.actor, current.work, current.invocation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((call, input, response)) = row else {
        return Ok(None);
    };
    if prior["invocation"] != call
        || prior["request"] != format!("object:{input}")
        || prior["response"] != format!("object:{response}")
    {
        return Ok(None);
    }
    let accepted = provider_evidence::accepted(db, &current.actor, &call, true)?;
    observed(db, &accepted.snapshot, reference, Some(cues))
}

/// Verify a byte object emitted by a completed workspace/image/web tool receipt
/// in this activity at or before `current`'s observation boundary. Accepted
/// participants in the same activity may also register verified shared web
/// captures (`web.fetch`, `web.search`, `web.browse`) produced by peers,
/// preserving `captured_by` provenance.
fn recorded_tool_capture(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
) -> Result<Option<Value>> {
    let Some(digest) = reference.strip_prefix("object:") else {
        return Ok(None);
    };
    let Some(size): Option<i64> = db
        .query_row(
            "SELECT length(bytes) FROM objects WHERE digest=?1",
            [digest],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let own_cutoff = current
        .observation_through
        .map_or(current.cursor, |through| current.cursor.min(through));
    let peer_cutoff = current.observation_through.unwrap_or(current.cursor);
    let allow_shared_web = tray::participation(&current.data)["accepted"] == true
        || store::is_accepted_participant(db, &current.work, &current.actor)?;
    let mut stmt = db.prepare(
        "SELECT e.seq, e.actor, e.digest, o.operation, o.result, i.id, o.ordinal
         FROM events e
         JOIN objects eb ON eb.digest = e.digest
         JOIN outbox o ON o.invocation = e.invocation
          AND o.work = e.work
          AND o.actor = e.actor
          AND o.id = CASE WHEN json_valid(CAST(eb.bytes AS TEXT))
                          THEN json_extract(CAST(eb.bytes AS TEXT), '$.effect') END
         JOIN invocations i ON i.id = o.invocation
          AND i.actor = e.actor
          AND i.work = e.work
         WHERE e.work = ?1
           AND e.target = e.actor
           AND e.kind = 'tool_result'
           AND o.state = 'completed'
           AND o.result IS NOT NULL
           AND i.state = 'accepted'
           AND i.rowid < (SELECT rowid FROM invocations WHERE id = ?4 AND actor = ?2 AND work = ?1)
           AND json_valid(CAST(eb.bytes AS TEXT))
           AND json_extract(CAST(eb.bytes AS TEXT), '$.context') = 'complete'
           AND (
             (
               e.actor = ?2
               AND e.seq <= ?3
               AND json_extract(CAST(eb.bytes AS TEXT), '$.tool') IN (
                   'workspace.bundle', 'workspace.write', 'workspace.edit', 'image.read',
                   'web.fetch', 'web.search', 'web.browse'
               )
             )
             OR (
               ?5
               AND e.actor != ?2
               AND e.seq <= ?6
               AND json_extract(CAST(eb.bytes AS TEXT), '$.tool') IN (
                   'web.fetch', 'web.search', 'web.browse'
               )
             )
           )
         ORDER BY e.seq DESC",
    )?;
    let mut rows = stmt.query(params![
        current.work,
        current.actor,
        own_cutoff,
        current.invocation,
        allow_shared_web,
        peer_cutoff
    ])?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let ev_actor: String = row.get(1)?;
        let ev_digest: String = row.get(2)?;
        let op_digest: String = row.get(3)?;
        let res_digest: String = row.get(4)?;
        let call: String = row.get(5)?;
        let ordinal: i64 = row.get(6)?;
        let body: Value = store::object(db, &ev_digest)?;
        let Some(tool) = body["tool"].as_str() else {
            continue;
        };
        let command: Value = store::object(db, &op_digest)?;
        let returned: Value = store::object(db, &res_digest)?;
        let matched = match tool {
            "workspace.bundle" => {
                if returned["reference"] == reference {
                    (returned["format"] == "zip" && returned["bytes"].as_i64() == Some(size))
                        .then_some(("reference", None))
                } else if returned["manifest"] == reference {
                    (returned["format"] == "zip" && returned["reference"].is_string())
                        .then_some(("manifest", None))
                } else {
                    None
                }
            }
            "workspace.write" | "workspace.edit" => {
                if returned["object"] == reference {
                    let paths_match = match (
                        returned["path"].as_str(),
                        command["input"]["path"].as_str(),
                    ) {
                        (Some(ret_path), Some(cmd_path)) => {
                            ret_path == cmd_path
                                || crate::neural::workspace::normalize_relative_path(ret_path)
                                    .ok()
                                    .zip(
                                        crate::neural::workspace::normalize_relative_path(cmd_path)
                                            .ok(),
                                    )
                                    .is_some_and(|(a, b)| a == b)
                        }
                        _ => false,
                    };
                    (returned["sha256"] == digest
                        && returned["bytes"].as_i64() == Some(size)
                        && paths_match)
                        .then(|| ("object", returned["path"].as_str()))
                } else {
                    None
                }
            }
            "image.read" => {
                if returned["reference"] == reference {
                    (returned["image_blob"] == digest
                        && returned["bytes"].as_i64() == Some(size)
                        && returned["mime"].is_string()
                        && returned["path"].is_string())
                    .then(|| ("reference", command["input"]["path"].as_str()))
                } else {
                    None
                }
            }
            "web.fetch" => {
                if returned["reference"] == reference && returned["body_complete"] == true {
                    Some(("reference", returned["final_url"].as_str()))
                } else {
                    None
                }
            }
            "web.search" => {
                if returned["reference"] == reference {
                    Some(("reference", None))
                } else {
                    None
                }
            }
            "web.browse" => {
                if returned["reference"] == reference {
                    Some(("reference", returned["final_url"].as_str()))
                } else if returned["links_reference"] == reference {
                    Some(("links_reference", returned["final_url"].as_str()))
                } else if returned["screenshot_reference"] == reference {
                    Some(("screenshot_reference", returned["final_url"].as_str()))
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some((field, source_path)) = matched else {
            continue;
        };
        let acting = provider_evidence::accepted(db, &ev_actor, &call, true)?;
        let chosen = usize::try_from(ordinal)
            .ok()
            .and_then(|idx| acting.response["operations"].get(idx));
        if body["context"] != "complete"
            || body["result"] != format!("object:{res_digest}")
            || command["tool"] != tool
            || command["id"] != body["operation"]
            || acting.snapshot.work != current.work
            || acting.snapshot.model.is_none()
            || chosen.is_none_or(|op| {
                op["id"] != command["id"]
                    || op["tool"] != tool
                    || op["input"] != command["input"]
            })
        {
            return Err(failure(
                "The observed tool capture differs from its completed receipt",
            ));
        }
        let mut witness = json!({
            "tool": tool,
            "event": format!("experience:event-{seq}@1"),
            "invocation": format!("experience:{call}@1"),
            "tool_result": format!("object:{res_digest}"),
            "field": field,
            "object": reference,
            "bytes": size,
        });
        if ev_actor != current.actor || matches!(tool, "web.fetch" | "web.search" | "web.browse") {
            witness["captured_by"] = json!(ev_actor);
        }
        if let Some(path) = source_path {
            witness["source_path"] = json!(path);
        }
        return Ok(Some(witness));
    }
    Ok(None)
}

pub(in crate::neural) fn previous(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
) -> Result<Option<Value>> {
    if current.model.is_none() || tray::has_context_recovery(&current.data) {
        return Ok(None);
    }
    if let Some(witness) = previous_command(db, current, reference)? {
        return Ok(Some(witness));
    }
    recorded_tool_capture(db, current, reference)
}
