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
        let (digest, operation, result, call, ordinal): (String, String, String, String, i64) = {
            let mut stmt = db.prepare_cached(
                "SELECT e.digest,o.operation,o.result,i.id,o.ordinal FROM events e JOIN outbox o ON o.id=?4
                 AND o.invocation=e.invocation AND o.work=e.work AND o.actor=e.actor
                 JOIN invocations i ON i.id=o.invocation AND i.actor=e.actor AND i.work=e.work
                 WHERE e.seq=?1 AND e.work=?2 AND e.actor=?3 AND e.target=e.actor AND e.kind='tool_result'
                 AND o.state='completed' AND i.state='accepted'",
            )?;
            stmt.query_row(
                params![seq, seen.work, seen.actor, body["effect"].as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?
        };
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
        let size: i64 = {
            let mut stmt = db.prepare_cached("SELECT length(bytes) FROM objects WHERE digest=?1")?;
            stmt.query_row([reference.strip_prefix("object:")], |r| r.get(0))?
        };
        if e["digest"] != digest
            || e["invocation"] != call
            || e["experience"] != format!("experience:event-{seq}@1")
            || seq > seen.observation_through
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
    if !reference.starts_with("object:") {
        return Ok(None);
    }
    let continuity = tray::decision_continuity(&current.data);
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
    let call: Option<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT id FROM invocations WHERE actor=?1 AND work=?2 AND state='accepted'
             AND rowid < (SELECT rowid FROM invocations WHERE id=?3 AND actor=?1 AND work=?2) ORDER BY rowid DESC LIMIT 1",
        )?;
        stmt.query_row(
            params![current.actor, current.work, current.invocation],
            |r| r.get(0),
        )
        .optional()?
    };
    let Some(call) = call else {
        return Ok(None);
    };
    let accepted = provider_evidence::accepted(db, &current.actor, &call, true)?;
    observed(db, &accepted.snapshot, reference, Some(cues))
}

struct ToolCaptureCandidate {
    seq: i64,
    ev_actor: String,
    ev_digest: String,
    op_digest: String,
    res_digest: String,
    call: String,
    ordinal: i64,
    tool: String,
}

fn map_tool_capture_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<ToolCaptureCandidate> {
    Ok(ToolCaptureCandidate {
        seq: row.get(0)?,
        ev_actor: row.get(1)?,
        ev_digest: row.get(2)?,
        op_digest: row.get(3)?,
        res_digest: row.get(4)?,
        call: row.get(5)?,
        ordinal: row.get(6)?,
        tool: row.get(7)?,
    })
}

fn verify_tool_capture_candidate(
    db: &Connection,
    current: &Snapshot,
    reference: &str,
    digest: &str,
    size: i64,
    cand: &ToolCaptureCandidate,
) -> Result<Option<Value>> {
    // Load only `returned` first so we skip loading potentially large `op_digest`
    // payloads (e.g. `workspace.write` file bodies) unless `returned` matches `reference`.
    let returned: Value = store::object(db, &cand.res_digest)?;
    let tool = cand.tool.as_str();
    let pre_match: Option<(&'static str, Option<String>)> = match tool {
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
            if returned["object"] == reference
                && returned["sha256"] == digest
                && returned["bytes"].as_i64() == Some(size)
            {
                Some((
                    "object",
                    returned["path"].as_str().map(str::to_owned),
                ))
            } else {
                None
            }
        }
        "image.read" => {
            if returned["reference"] == reference
                && returned["image_blob"] == digest
                && returned["bytes"].as_i64() == Some(size)
                && returned["mime"].is_string()
                && returned["path"].is_string()
            {
                Some(("reference", None))
            } else {
                None
            }
        }
        "web.fetch" => {
            if returned["reference"] == reference
                && (returned["capture_complete"] == true || returned["body_complete"] == true)
            {
                Some((
                    "reference",
                    returned["final_url"].as_str().map(str::to_owned),
                ))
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
                Some((
                    "reference",
                    returned["final_url"].as_str().map(str::to_owned),
                ))
            } else if returned["links_reference"] == reference {
                Some((
                    "links_reference",
                    returned["final_url"].as_str().map(str::to_owned),
                ))
            } else if returned["screenshot_reference"] == reference {
                Some((
                    "screenshot_reference",
                    returned["final_url"].as_str().map(str::to_owned),
                ))
            } else {
                None
            }
        }
        _ => None,
    };
    let Some((field, mut source_path)) = pre_match else {
        return Ok(None);
    };
    let body: Value = store::object(db, &cand.ev_digest)?;
    let command: Value = store::object(db, &cand.op_digest)?;
    if matches!(tool, "workspace.write" | "workspace.edit") {
        let paths_match = match (
            returned["path"].as_str(),
            command["input"]["path"].as_str(),
        ) {
            (Some(ret_path), Some(cmd_path)) => {
                ret_path == cmd_path
                    || crate::neural::workspace::normalize_relative_path(ret_path)
                        .ok()
                        .zip(
                            crate::neural::workspace::normalize_relative_path(cmd_path).ok(),
                        )
                        .is_some_and(|(a, b)| a == b)
            }
            _ => false,
        };
        if !paths_match {
            return Ok(None);
        }
    } else if tool == "image.read" {
        source_path = command["input"]["path"].as_str().map(str::to_owned);
    }
    let acting = provider_evidence::accepted(db, &cand.ev_actor, &cand.call, true)?;
    let chosen = usize::try_from(cand.ordinal)
        .ok()
        .and_then(|idx| acting.response["operations"].get(idx));
    if body["context"] != "complete"
        || body["tool"].as_str() != Some(tool)
        || body["result"] != format!("object:{}", cand.res_digest)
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
        "event": format!("experience:event-{}@1", cand.seq),
        "invocation": format!("experience:{}@1", cand.call),
        "tool_result": format!("object:{}", cand.res_digest),
        "field": field,
        "object": reference,
        "bytes": size,
    });
    if cand.ev_actor != current.actor
        || matches!(tool, "web.fetch" | "web.search" | "web.browse")
    {
        witness["captured_by"] = json!(cand.ev_actor);
    }
    if let Some(path) = source_path {
        witness["source_path"] = json!(path);
    }
    Ok(Some(witness))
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
    let Some(size): Option<i64> = ({
        let mut stmt = db.prepare_cached("SELECT length(bytes) FROM objects WHERE digest=?1")?;
        stmt.query_row([digest], |r| r.get(0)).optional()?
    }) else {
        return Ok(None);
    };
    let own_cutoff = current.cursor.min(current.observation_through);
    let peer_cutoff = current.observation_through;
    let allow_shared_web = tray::participation(&current.data)["accepted"] == true
        || store::is_accepted_participant(db, &current.work, &current.actor)?;

    // Fast path: O(1) primary-key lookup via `object_provenance(digest, source_event_seq)`.
    let indexed_candidates: Vec<ToolCaptureCandidate> = {
        let mut stmt = db.prepare_cached(
            "SELECT e.seq, e.actor, e.digest, o.operation, o.result, i.id, o.ordinal,
                    json_extract(CAST(eb.bytes AS TEXT), '$.tool')
             FROM object_provenance p
             JOIN events e ON e.seq = p.source_event_seq
             JOIN objects eb ON eb.digest = e.digest
             JOIN outbox o ON o.invocation = e.invocation
              AND o.work = e.work
              AND o.actor = e.actor
              AND o.id = CASE WHEN json_valid(CAST(eb.bytes AS TEXT))
                              THEN json_extract(CAST(eb.bytes AS TEXT), '$.effect') END
             JOIN invocations i ON i.id = o.invocation
              AND i.actor = e.actor
              AND i.work = e.work
             WHERE p.digest = ?1
               AND p.work = ?2
               AND e.work = ?2
               AND e.target = e.actor
               AND e.kind = 'tool_result'
               AND o.state = 'completed'
               AND o.result IS NOT NULL
               AND i.state = 'accepted'
               AND i.rowid < (SELECT rowid FROM invocations WHERE id = ?5 AND actor = ?3 AND work = ?2)
               AND json_valid(CAST(eb.bytes AS TEXT))
               AND json_extract(CAST(eb.bytes AS TEXT), '$.context') = 'complete'
               AND (
                 (
                   e.actor = ?3
                   AND e.seq <= ?4
                   AND json_extract(CAST(eb.bytes AS TEXT), '$.tool') IN (
                       'workspace.bundle', 'workspace.write', 'workspace.edit', 'image.read',
                       'web.fetch', 'web.search', 'web.browse'
                   )
                 )
                 OR (
                   ?6
                   AND e.actor != ?3
                   AND e.seq <= ?7
                   AND json_extract(CAST(eb.bytes AS TEXT), '$.tool') IN (
                       'web.fetch', 'web.search', 'web.browse'
                   )
                 )
               )
             ORDER BY e.seq DESC",
        )?;
        let rows = stmt
            .query_map(
                params![
                    digest,
                    current.work,
                    current.actor,
                    own_cutoff,
                    current.invocation,
                    allow_shared_web,
                    peer_cutoff
                ],
                map_tool_capture_candidate,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for cand in &indexed_candidates {
        if let Some(witness) =
            verify_tool_capture_candidate(db, current, reference, digest, size, cand)?
        {
            return Ok(Some(witness));
        }
    }

    // Legacy fallback scan for unindexed captures written before `object_provenance`.
    let legacy_candidates: Vec<ToolCaptureCandidate> = {
        let mut stmt = db.prepare_cached(
            "SELECT e.seq, e.actor, e.digest, o.operation, o.result, i.id, o.ordinal,
                    json_extract(CAST(eb.bytes AS TEXT), '$.tool')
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
        let rows = stmt
            .query_map(
                params![
                    current.work,
                    current.actor,
                    own_cutoff,
                    current.invocation,
                    allow_shared_web,
                    peer_cutoff
                ],
                map_tool_capture_candidate,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for cand in &legacy_candidates {
        if let Some(witness) =
            verify_tool_capture_candidate(db, current, reference, digest, size, cand)?
        {
            return Ok(Some(witness));
        }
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
