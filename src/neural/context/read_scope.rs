//! Keep raw-object aliases from bypassing scoped history and note reads.
//! This is a structured-tool boundary, not an operating-system sandbox.
use super::*;

fn unavailable(reference: &str) -> Box<dyn std::error::Error + Send + Sync> {
    failure(format!("Reference {reference} is unavailable in this persona's read scope. Ask its author to share the exact record or the needed material explicitly."))
}

fn owner<'a>(kind: &str, body: &'a Value) -> Option<&'a str> {
    match kind {
        "provider_completion" => body["actor"].as_str(),
        "participation" => body["persona"].as_str(),
        "persona" => body["id"].as_str(),
        "character_use"
        | "decision_effects"
        | "relationship"
        | "candidate"
        | "development"
        | "assessment"
        | "adoption" => body["owner"].as_str(),
        _ => None,
    }
}
fn denied_to_personas(kind: &str) -> bool {
    matches!(
        kind,
        "config"
            | "operator_request"
            | "configuration_change"
            | "lane_c_reconciliation"
            | "restoration"
            | "persona_retirement"
    )
}
fn private_vault(kind: &str) -> bool {
    matches!(
        kind,
        "persona" | "candidate" | "development" | "assessment" | "adoption"
    )
}
fn internal(kind: &str) -> bool {
    matches!(
        kind,
        "provider_completion" | "participation" | "character_use" | "decision_effects"
    )
}
fn work_scoped(kind: &str) -> bool {
    matches!(kind, "project_view" | "command_run")
}
fn record_work<'a>(kind: &str, id: &'a str, body: Option<&'a Value>) -> Option<&'a str> {
    body.and_then(|b| b["work"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (kind == "project_view")
                .then(|| id.rsplit_once('/').map(|(work, _)| work))
                .flatten()
                .filter(|s| !s.is_empty())
        })
}
fn actor_in_birth(db: &rusqlite::Connection, actor: &str) -> Result<bool> {
    let Some(record) = store::head(db, "persona", actor)? else {
        return Ok(false);
    };
    Ok(record.body.get("model").is_none_or(Value::is_null))
}
fn published(db: &rusqlite::Connection, author: &str, digest: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM versions v JOIN objects o ON o.digest=v.digest
         WHERE v.kind='asset'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT),'$.owner')=?1
           AND json_extract(CAST(o.bytes AS TEXT),'$.blob')=?2)",
    )?;
    Ok(stmt.query_row(params![author, digest], |r| r.get(0))?)
}
fn shared(db: &rusqlite::Connection, author: &str, actor: &str, reference: &str, digest: &str) -> Result<bool> {
    Ok(super::super::relationships::disclosure(db,author,actor,reference)?.is_some()
        || published(db,author,digest)?)
}

pub(in crate::neural) fn lookup(db: &rusqlite::Connection, actor: Option<&str>, reference: &str) -> Result<()> {
    let Some(actor) = actor else {
        return Ok(());
    };
    let Some((kind, tail)) = reference.split_once(':') else {
        return Ok(());
    };
    if denied_to_personas(kind) {
        return Err(unavailable(reference));
    }
    if !internal(kind)
        && !private_vault(kind)
        && !work_scoped(kind)
        && kind != "relationship"
    {
        return Ok(());
    }
    let Some((id, revision)) = tail.rsplit_once('@') else {
        return Ok(());
    };
    let Ok(revision) = revision.parse::<i64>() else {
        return Ok(());
    };
    if reference != format!("{kind}:{id}@{revision}") {
        return Err(failure("Use a canonical exact reference copied from discovery"));
    }
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM versions WHERE kind=?1 AND id=?2 AND revision=?3)",
        params![kind, id, revision],
        |r| r.get(0),
    )?;
    if exists {
        Ok(())
    } else if kind == "persona" && (id.starts_with("candidate-") || actor_in_birth(db, actor)?) {
        Err(failure(format!(
            "No persona record matches {reference}; candidate handles use prefix candidate:<id>@1, not persona:"
        )))
    } else {
        Err(unavailable(reference))
    }
}

pub(in crate::neural) fn record(db: &rusqlite::Connection, actor: Option<&str>, record: &store::Record) -> Result<()> {
    let Some(actor) = actor else {
        return Ok(());
    };
    let kind = record.reference.kind.as_str();
    let handle = record.reference.handle();
    if denied_to_personas(kind) {
        return Err(unavailable(&handle));
    }
    if work_scoped(kind) {
        let allowed = match record_work(kind, &record.reference.id, Some(&record.body)) {
            Some(work) => store::is_accepted_participant(db, work, actor)?,
            None => false,
        };
        return if allowed {
            Ok(())
        } else {
            Err(unavailable(&handle))
        };
    }
    if !internal(kind) && !private_vault(kind) && kind != "relationship" {
        return Ok(());
    }
    let author = owner(kind, &record.body).ok_or_else(|| unavailable(&handle))?;
    if actor == author {
        return Ok(());
    }
    let allowed = match kind {
        "relationship" => {
            super::super::relationships::disclosure(db, author, actor, &handle)?.is_some()
        }
        k if private_vault(k) => false,
        _ => shared(db, author, actor, &handle, &record.reference.digest)?,
    };
    if allowed {
        Ok(())
    } else {
        Err(unavailable(&handle))
    }
}

fn is_work_scoped_tool(tool: &str) -> bool {
    matches!(
        tool,
        "web.search"
            | "web.browse"
            | "web.fetch"
            | "command.local"
            | "command.run"
            | "asset.import"
            | "workcell.dispatch"
    ) || tool.starts_with("workspace.")
}

fn actor_accepted_at_seq(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    seq: i64,
) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1 FROM events accepted
            JOIN objects accept_body ON accept_body.digest = accepted.digest
            WHERE accepted.work = ?1
              AND accepted.actor = ?2
              AND accepted.kind = 'invitation_response'
              AND accepted.seq <= ?3
              AND json_valid(CAST(accept_body.bytes AS TEXT))
              AND json_type(CAST(accept_body.bytes AS TEXT), '$.accept') = 'true'
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.actor = ?2
                    AND ended.kind IN ('participation_left', 'invitation_response')
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.target = ?2
                    AND ended.kind IN ('invitation', 'persona_retired')
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.kind = 'activity_dissolved'
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
        )",
    )?;
    Ok(stmt.query_row(params![work, actor, seq], |r| r.get(0))?)
}

/// Authorize work-scoped objects (such as shared `recent_web_evidence` captures)
/// when `actor` is an active invited or accepted participant in `work`, was
/// accepted in `work` at `source_event_seq`, or was accepted before dissolution.
fn actor_authorized_for_work_object(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    source_event_seq: i64,
) -> Result<bool> {
    if let Some(part) = store::head(db, "participation", &format!("{work}/{actor}"))? {
        let declined = part.body["declined"].as_bool() == Some(true);
        let departed = !part.body["departure"].is_null();
        let closed = !part.body["closed_by_activity"].is_null();
        if !declined && !departed && !closed {
            return Ok(true);
        }
        if part.body["accepted"].as_bool() == Some(true) && closed {
            return Ok(true);
        }
    }
    actor_accepted_at_seq(db, work, actor, source_event_seq)
}

fn event_visible_to_actor(
    db: &rusqlite::Connection,
    work: &str,
    seq: i64,
    event_actor: &str,
    target: &str,
    kind: &str,
    invocation: Option<&str>,
    actor: &str,
) -> Result<bool> {
    if (event_actor == actor && invocation.is_some()) || target == actor {
        return Ok(true);
    }
    if target == "user" && matches!(kind, "reply" | "message") && invocation.is_some() {
        let invited_in_work: bool = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events invitation
                    WHERE invitation.work = ?1
                      AND invitation.target = ?2
                      AND invitation.kind = 'invitation'
                )",
            )?;
            stmt.query_row(params![work, actor], |r| r.get(0))?
        };
        if invited_in_work {
            return Ok(true);
        }
    }
    if target == "*" {
        let invited: bool = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events invitation
                    WHERE invitation.work = ?1
                      AND invitation.target = ?2
                      AND invitation.kind = 'invitation'
                      AND invitation.seq <= ?3
                )",
            )?;
            stmt.query_row(params![work, actor, seq], |r| r.get(0))?
        };
        if invited {
            if matches!(
                kind,
                "requirements_amended"
                    | "activity_dissolved"
                    | "activity_reopened"
                    | "invitation_response"
            ) {
                return Ok(true);
            }
            if actor_accepted_at_seq(db, work, actor, seq)? {
                return Ok(true);
            }
        }
        if matches!(kind, "invitation_response" | "participation_left") {
            let notice_ref = format!("experience:event-{seq}@1");
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events notice
                    JOIN objects body ON body.digest = notice.digest
                    WHERE notice.target = ?1
                      AND notice.actor = ?2
                      AND notice.invocation IS ?3
                      AND notice.kind IN ('request_joined', 'request_declined', 'request_left')
                      AND json_valid(CAST(body.bytes AS TEXT))
                      AND json_extract(CAST(body.bytes AS TEXT), '$.source') = ?4
                )",
            )?;
            if stmt.query_row(params![actor, event_actor, invocation, notice_ref], |r| {
                r.get::<_, bool>(0)
            })? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn model_package_owner(db: &rusqlite::Connection, model_digest: &str) -> Result<Option<String>> {
    if let Ok(raw) = store::bytes_arc(db, model_digest) {
        if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
            if let Some(p) = val["persona"].as_str().filter(|s| !s.is_empty()) {
                return Ok(Some(p.to_owned()));
            }
        }
    }
    let mut stmt = db.prepare_cached(
        "SELECT v.kind, v.id,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.owner') END
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind IN ('persona', 'candidate', 'adoption')
           AND json_valid(CAST(o.bytes AS TEXT))
           AND (json_extract(CAST(o.bytes AS TEXT), '$.model') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.wrapper_digest') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.prior_wrapper_digest') = ?1)
         LIMIT 1",
    )?;
    let found: Option<(String, String, Option<String>)> = stmt
        .query_row([model_digest], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(found.and_then(|(kind, id, owner)| {
        if kind == "persona" {
            Some(id)
        } else {
            owner
        }
    }))
}

fn vault_referenced_owners(db: &rusqlite::Connection, digest: &str) -> Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT v.kind, v.id,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.owner') END
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind IN ('persona', 'candidate', 'adoption', 'assessment')
           AND json_valid(CAST(o.bytes AS TEXT))
           AND (json_extract(CAST(o.bytes AS TEXT), '$.model') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.wrapper_digest') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.prior_wrapper_digest') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.baseline') = 'object:' || ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.candidate_baseline') = 'object:' || ?1)",
    )?;
    let rows = stmt
        .query_map([digest], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut owners = Vec::new();
    for (kind, id, owner) in rows {
        if kind == "persona" {
            owners.push(id);
        } else if let Some(o) = owner.filter(|s| !s.is_empty()) {
            owners.push(o);
        }
    }
    Ok(owners)
}

/// A roster-only read carries its witness alongside the bytes, never inside them.
pub(in crate::neural) fn object(db: &rusqlite::Connection, actor: Option<&str>, digest: &str, reference: &str) -> Result<Option<Value>> {
    let Some(actor) = actor else {
        return Ok(None);
    };
    if !super::super::is_sha256_hex(digest) {
        return Err(failure(format!(
            "Malformed object reference {reference:?}: digest must be a 64-character lowercase hex SHA-256 hash (copy the exact object:<sha256> handle from a receipt or discovery result)."
        )));
    }
    let obj_meta: Option<(String, i64)> = {
        let mut stmt =
            db.prepare_cached("SELECT media, length(bytes) FROM objects WHERE digest=?1")?;
        stmt.query_row([digest], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
    };
    let exists = obj_meta.is_some();
    let handles: Vec<(String, String, String)> = {
        let mut records = db.prepare_cached(
            "SELECT kind, id, revision FROM versions WHERE digest=?1
             AND kind IN (
                 'config','operator_request','configuration_change','lane_c_reconciliation','restoration','persona_retirement',
                 'persona','candidate','development','assessment','adoption',
                 'project_view','command_run',
                 'relationship','provider_completion','participation','character_use','decision_effects'
             )",
        )?;
        let rows = records
            .query_map([digest], |r| {
                let kind: String = r.get(0)?;
                let id: String = r.get(1)?;
                let rev: i64 = r.get(2)?;
                Ok((kind.clone(), id.clone(), format!("{kind}:{id}@{rev}")))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    // Host configuration and operator control records are unconditionally denied to personas.
    if handles.iter().any(|(kind, _, _)| denied_to_personas(kind)) {
        return Err(unavailable(reference));
    }
    let mut protected = false;
    for (kind, id, handle) in handles {
        protected = true;
        if work_scoped(&kind) {
            let body_opt = if exists {
                Some(store::exact(db, &handle)?.body)
            } else {
                None
            };
            if let Some(work) = record_work(&kind, &id, body_opt.as_ref()) {
                if store::is_accepted_participant(db, work, actor)? {
                    return Ok(None);
                }
            }
            continue;
        }
        let author_opt = if exists {
            let record = store::exact(db, &handle)?;
            owner(&record.reference.kind, &record.body).map(str::to_owned)
        } else if kind == "persona" {
            Some(id)
        } else {
            None
        };
        let author = author_opt.ok_or_else(|| unavailable(reference))?;
        if author == actor {
            return Ok(None);
        }
        let allowed = match kind.as_str() {
            k if private_vault(k) => false,
            "relationship" => {
                super::super::relationships::disclosure(db, &author, actor, &handle)?.is_some()
                    || super::super::relationships::disclosure(db, &author, actor, reference)?
                        .is_some()
            }
            _ => {
                shared(db, &author, actor, &handle, digest)?
                    || super::super::relationships::disclosure(db, &author, actor, reference)?
                        .is_some()
            }
        };
        if allowed {
            return Ok(None);
        }
    }
    // Primary indexed provenance lookup first (avoids unnecessary vault scans and
    // skips JSON parsing on non-JSON / oversized blobs).
    let prov_rows: Vec<(String, String, String, Option<String>, String, i64)> = {
        let mut stmt = db.prepare_cached(
            "SELECT work, actor, kind, tool, visibility, source_event_seq
             FROM object_provenance
             WHERE digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    // Protect raw ModelPackage and Evaluation JSON blobs referenced by any persona's private vault.
    // Only read & JSON-parse when objects.media starts with "application/json" and length <= 256 KiB.
    const MAX_VAULT_JSON_BYTES: i64 = 262_144;
    let is_small_json = obj_meta.as_ref().is_some_and(|(media, len)| {
        media.starts_with("application/json") && (0..=MAX_VAULT_JSON_BYTES).contains(len)
    });
    if is_small_json {
        if let Ok(raw) = store::bytes_arc(db, digest) {
            if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                let is_model_package = val["persona"].is_string()
                    && val["contract"].is_string()
                    && val["parameters"].is_array()
                    && val["hidden_units"].is_u64();
                if is_model_package {
                    if val["persona"].as_str() == Some(actor) {
                        return Ok(None);
                    }
                    return Err(unavailable(reference));
                }
                let is_evaluation = val["model"].is_string()
                    && val["contract"].is_string()
                    && val["appraisal"].is_object()
                    && val["outputs"].is_object();
                if is_evaluation {
                    let owner = val["model"]
                        .as_str()
                        .map(|m| model_package_owner(db, m))
                        .transpose()?
                        .flatten();
                    if owner.as_deref() == Some(actor) {
                        return Ok(None);
                    }
                    return Err(unavailable(reference));
                }
            }
        }
    }
    // Skip expensive vault-reference table scan when `object_provenance` already confirms
    // non-vault `tool_output`/`work` provenance.
    let confirmed_non_vault_prov = !prov_rows.is_empty()
        && prov_rows.iter().all(|(_, _, kind, tool, vis, _)| {
            matches!(kind.as_str(), "tool_output" | "tool_result")
                && matches!(vis.as_str(), "work" | "public")
                && tool.as_deref() != Some("persona.assess")
        });
    if !confirmed_non_vault_prov {
        let ref_owners = vault_referenced_owners(db, digest)?;
        if !ref_owners.is_empty() {
            if ref_owners.iter().any(|o| o == actor) {
                return Ok(None);
            }
            return Err(unavailable(reference));
        }
    }
    let mut roster_works = BTreeSet::<String>::new();
    if !prov_rows.is_empty() {
        protected = true;
        for (prov_work, prov_actor, _prov_kind, prov_tool, visibility, source_event_seq) in
            &prov_rows
        {
            if prov_actor == actor {
                return Ok(None);
            }
            match visibility.as_str() {
                "public" => return Ok(None),
                "work" => {
                    if actor_authorized_for_work_object(db, prov_work, actor, *source_event_seq)? {
                        return Ok(None);
                    }
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
                "private" => {
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
                _ => {
                    if prov_tool.as_deref().is_some_and(is_work_scoped_tool)
                        && actor_authorized_for_work_object(
                            db,
                            prov_work,
                            actor,
                            *source_event_seq,
                        )?
                    {
                        return Ok(None);
                    }
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
            }
        }
    }
    // Check `direct_events` even if `prov_rows` is non-empty (when `prov_rows` did not
    // grant access) so content-hash deduplication cannot shadow an otherwise visible event.
    let direct_events: Vec<(i64, String, String, String, String, Option<String>)> = {
        let mut stmt = db.prepare_cached(
            "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.invocation
             FROM events e
             WHERE e.digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    if !direct_events.is_empty() {
        protected = true;
        for (seq, ev_work, ev_actor, target, kind, invocation) in &direct_events {
            if target == "user"
                && matches!(kind.as_str(), "reply" | "message")
                && invocation.is_some()
            {
                roster_works.insert(ev_work.clone());
            }
            if event_visible_to_actor(
                db,
                ev_work,
                *seq,
                ev_actor,
                target,
                kind,
                invocation.as_deref(),
                actor,
            )? {
                return Ok(None);
            }
            if kind == "delegated_task_completed"
                && actor_authorized_for_work_object(db, ev_work, actor, *seq)?
            {
                return Ok(None);
            }
            if shared(db, ev_actor, actor, reference, digest)? {
                return Ok(None);
            }
        }
    }
    // Fall through to legacy unindexed tool_result wrappers (guarded by json_valid())
    // whenever neither `object_provenance` nor `direct_events` granted access, so
    // cross-work content-hash deduplication cannot shadow an otherwise visible capture.
    {
        let legacy_tools: Vec<(i64, String, String, String, Option<String>, Option<String>)> = {
            let mut stmt = db.prepare_cached(
                "SELECT e.seq, e.work, e.actor, e.target, e.invocation,
                        json_extract(CAST(o.bytes AS TEXT), '$.tool')
                 FROM events e
                 JOIN objects o ON o.digest = e.digest
                 WHERE e.kind = 'tool_result'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT), '$.result') = 'object:' || ?1",
            )?;
            let rows = stmt
                .query_map([digest], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if !legacy_tools.is_empty() {
            protected = true;
            for (seq, ev_work, ev_actor, target, invocation, tool) in &legacy_tools {
                if ev_actor == actor {
                    return Ok(None);
                }
                if tool.as_deref().is_some_and(is_work_scoped_tool)
                    && actor_authorized_for_work_object(db, ev_work, actor, *seq)?
                {
                    return Ok(None);
                }
                if event_visible_to_actor(
                    db,
                    ev_work,
                    *seq,
                    ev_actor,
                    target,
                    "tool_result",
                    invocation.as_deref(),
                    actor,
                )? {
                    return Ok(None);
                }
                if shared(db, ev_actor, actor, reference, digest)? {
                    return Ok(None);
                }
            }
        }
    }
    let authors: Vec<String> = {
        let mut calls=db.prepare_cached("SELECT actor FROM invocations WHERE snapshot=?1 OR response=?1 OR receipt=?1")?;
        let rows = calls.query_map([digest],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for author in &authors {
        protected=true;
        if author==actor || shared(db,author,actor,reference,digest)? {return Ok(None)}
    }
    if protected {
        if reference == format!("object:{digest}") {
            for work in &roster_works {
                if let Some(basis) = super::roster::witness(db, actor, work, reference)? { return Ok(Some(basis)); }
            }
        }
        return Err(unavailable(reference));
    }
    if !exists
        && !reference.starts_with("asset:")
        && !store::is_explicitly_deleted(db, digest)?
    {
        let known_version: bool = {
            let mut stmt =
                db.prepare_cached("SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1)")?;
            stmt.query_row([digest], |r| r.get(0))?
        };
        if !known_version {
            return Err(unavailable(reference));
        }
    }
    Ok(None)
}
