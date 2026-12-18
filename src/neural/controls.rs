//! Current execution controls and their attributed, immutable history.
//! Changing eligibility never changes a participation's wait or explicit stop.
use super::{failure, now, store, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub enum Origin<'a> {
    Operator(&'a str),
    Runtime,
    Persona(&'a str),
}

impl<'a> Origin<'a> {
    fn attribution(self) -> (&'static str, &'a str) {
        match self {
            Self::Operator(actor) => ("operator", actor),
            Self::Runtime => ("runtime", "runtime"),
            Self::Persona(actor) => ("persona", actor),
        }
    }
}

fn row(db: &Connection, scope: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT state,revision,reason,updated FROM controls WHERE scope=?1",
            [scope],
            |r| {
                Ok(json!({"scope":scope,"state":r.get::<_,String>(0)?,
            "revision":r.get::<_,i64>(1)?,"reason":r.get::<_,String>(2)?,
            "updated":r.get::<_,i64>(3)?}))
            },
        )
        .optional()?)
}

/// A retained record is linked only when it still describes the actual row.
/// An older, unjournaled value does not acquire invented authorship or history.
pub fn current(db: &Connection, scope: &str) -> Result<Option<Value>> {
    let Some(mut value) = row(db, scope)? else {
        return Ok(None);
    };
    value["record"] = Value::Null;
    value["origin"] = Value::Null;
    if let Some(record) = store::head(db, "control", scope)? {
        if ["scope", "state", "revision", "reason", "updated"]
            .iter()
            .all(|field| record.body[*field] == value[*field])
        {
            value["record"] = json!(record.reference.handle());
            value["origin"] = record.body["origin"].clone();
        }
    }
    Ok(Some(value))
}

pub fn relevant(db: &Connection, work: &str, actor: &str) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    for scope in [
        "global".into(),
        "admission".into(),
        format!("work:{work}"),
        format!("persona:{actor}"),
    ] {
        if let Some(value) = for_activity(db, work, &scope)? {
            values.push(value);
        }
    }
    Ok(values)
}

/// Older participant resumes also wrote a persona-wide running control.
/// Its scheduling state applies everywhere. Its human message belongs only
/// to the activity named in the original resume event.
pub fn for_activity(db: &Connection, work: &str, scope: &str) -> Result<Option<Value>> {
    let Some(mut control)=current(db,scope)? else {return Ok(None);};
    if scope.starts_with("persona:") && control["state"]=="running" {
        if let Some(reference)=control["record"].as_str() {
            let origin:Option<String>=db.query_row(
                "SELECT e.work FROM events e JOIN objects o ON o.digest=e.digest WHERE e.kind='explicit_resume'
                 AND json_valid(CAST(o.bytes AS TEXT))
                 AND json_extract(CAST(o.bytes AS TEXT),'$.control')=?1 ORDER BY e.seq LIMIT 1",
                [reference], |row|row.get(0)).optional()?;
            if origin.as_deref().is_some_and(|origin|origin!=work) {
                control.as_object_mut().unwrap().remove("reason");
                control["resume_message_belongs_to_work"]=json!(origin);
            }
        }
    }
    Ok(Some(control))
}

fn recipients(db: &Connection, scope: &str) -> Result<Vec<(String, String)>> {
    if matches!(scope, "global" | "admission") {
        let mut statement = db.prepare("SELECT id FROM heads WHERE kind='work' ORDER BY id")?;
        let works = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        return Ok(works.into_iter().map(|work| (work, "*".into())).collect());
    }
    let (kind, key) = scope
        .split_once(':')
        .ok_or_else(|| failure("unknown control scope"))?;
    let record = store::required(db, kind, key)?;
    match kind {
        "work" => Ok(vec![(key.into(), "*".into())]),
        "persona" => store::list(db, "participation")?
            .into_iter()
            .filter(|p| p.body["persona"] == key)
            .map(|p| {
                Ok((
                    p.body["work"]
                        .as_str()
                        .ok_or_else(|| failure("participation work missing"))?
                        .into(),
                    key.into(),
                ))
            })
            .collect(),
        "job" => Ok(vec![(
            record.body["work"]
                .as_str()
                .ok_or_else(|| failure("job work missing"))?
                .into(),
            record.body["owner"]
                .as_str()
                .ok_or_else(|| failure("job owner missing"))?
                .into(),
        )]),
        _ => Err(failure("unknown control scope")),
    }
}

fn supersede_pending_outbox_for_cancel(
    db: &Connection,
    scope: &str,
    control_ref: &str,
    reason: &str,
) -> Result<()> {
    let rows: Vec<(String, String, String, String, String)> = if scope == "global" {
        let mut stmt = db.prepare(
            "SELECT id, work, actor, invocation, operation FROM outbox
             WHERE state = 'pending'
             ORDER BY rowid",
        )?;
        let collected = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    } else if let Some(work_id) = scope.strip_prefix("work:") {
        let mut stmt = db.prepare(
            "SELECT id, work, actor, invocation, operation FROM outbox
             WHERE work = ?1 AND state = 'pending'
             ORDER BY rowid",
        )?;
        let collected = stmt
            .query_map([work_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    } else if let Some(actor_id) = scope.strip_prefix("persona:") {
        let mut stmt = db.prepare(
            "SELECT id, work, actor, invocation, operation FROM outbox
             WHERE actor = ?1 AND state = 'pending'
             ORDER BY rowid",
        )?;
        let collected = stmt
            .query_map([actor_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    } else {
        return Ok(());
    };
    let cancel_reason = if reason.trim().is_empty() {
        "Canceled by execution control before dispatch."
    } else {
        reason
    };
    for (outbox_id, outbox_work, outbox_actor, outbox_invocation, op_digest) in rows {
        let op: super::protocol::Operation = store::object(db, &op_digest)?;
        let receipt = store::put(
            db,
            &json!({
                "dispatched": false,
                "success": false,
                "canceled": true,
                "automatic_retry": false,
                "control": control_ref,
                "scope": scope,
                "reason": cancel_reason,
            }),
        )?;
        let changed = db.execute(
            "UPDATE outbox SET state = 'superseded', result = ?2 WHERE id = ?1 AND state = 'pending'",
            params![outbox_id, receipt],
        )?;
        if changed == 1 {
            store::clear_outbox_claims_for(db, &outbox_id)?;
            store::event(
                db,
                &outbox_work,
                &outbox_actor,
                &outbox_actor,
                "tool_result",
                &json!({
                    "operation": op.id,
                    "tool": op.tool,
                    "effect": outbox_id,
                    "result": format!("object:{receipt}"),
                    "context": "complete",
                    "canceled_by_control": control_ref,
                }),
                Some(&outbox_invocation),
            )?;
        }
    }
    Ok(())
}

/// Call within the same transaction as the action causing the control change.
/// Record the observed previous row without asserting who originally wrote it.
pub fn change(
    db: &Connection,
    scope: &str,
    state: &str,
    reason: &str,
    origin: Origin<'_>,
    invocation: Option<&str>,
) -> Result<store::Reference> {
    let (kind, actor) = origin.attribution();
    if !matches!(state, "running" | "paused" | "canceled") {
        return Err(failure("invalid control state"));
    }
    let targets = recipients(db, scope)?;
    let previous = current(db, scope)?;
    let revision = previous
        .as_ref()
        .and_then(|p| p["revision"].as_i64())
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| failure("control revision overflow"))?;
    let updated = now();
    db.execute("INSERT INTO controls VALUES(?1,?2,?3,?4,?5) ON CONFLICT(scope) DO UPDATE SET state=excluded.state,revision=excluded.revision,reason=excluded.reason,updated=excluded.updated",
        params![scope,state,revision,reason,updated])?;
    let expected = store::head(db, "control", scope)?.map_or(0, |r| r.reference.revision);
    let body = json!({"scope":scope,"state":state,"revision":revision,"reason":reason,
        "updated":updated,"origin":{"kind":kind,"actor":actor},"invocation":invocation,
        "previous":previous,"stopped_participations_resumed":false,
        "meaning":"Execution control state, not a terminal execution receipt. This change alone does not alter a participation's continuation."});
    let reference = store::write(db, "control", scope, expected, &body, invocation)?;
    let event = json!({"control":reference.handle(),"scope":scope,"state":state,
        "revision":revision,"reason":reason,"origin":body["origin"],
        "stopped_participations_resumed":false,"meaning":body["meaning"]});
    for (work, target) in targets {
        store::event(
            db,
            &work,
            actor,
            &target,
            "control_changed",
            &event,
            invocation,
        )?;
    }
    if state == "canceled" {
        supersede_pending_outbox_for_cancel(db, scope, &reference.handle(), reason)?;
    }
    if let Some(root) = db
        .path()
        .filter(|p| !p.is_empty())
        .and_then(|p| std::path::Path::new(p).parent())
        .filter(|p| !p.as_os_str().is_empty())
    {
        super::runner::notify_control_change(root);
    }
    Ok(reference)
}
