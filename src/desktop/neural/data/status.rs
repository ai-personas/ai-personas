use super::{decode_verified_json, provider_failures, read_verified_json, SnapshotCache};
use ai_personas::neural::{self, store};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};

fn wake_check(db: &Connection, body: &Value) -> neural::Result<Value> {
    let part: neural::protocol::Participation = serde_json::from_value(body.clone())?;
    let source = store::wait_signal(db, &part)?;
    // Older timeline rows are cached across refreshes. Bind the link to the
    // event envelope in this read, not just to the number in the cache.
    let entry = match &source {
        Some(store::WaitSignal::Inbox { event } | store::WaitSignal::PeerPublication { event }) => {
            db.query_row("SELECT actor,target,kind,digest,invocation,created FROM events WHERE seq=?1 AND work=?2",
                rusqlite::params![event, part.work], |r| Ok(json!({"actor":r.get::<_,String>(0)?,"target":r.get::<_,String>(1)?,
                    "kind":r.get::<_,String>(2)?,"digest":r.get::<_,String>(3)?,"invocation":r.get::<_,Option<String>>(4)?,
                    "created":r.get::<_,i64>(5)?})))?
        }
        _ => Value::Null,
    };
    Ok(json!({"matched":source.is_some(), "source":source, "entry":entry}))
}

pub(super) fn enrich_status(db: &Connection, status: &mut Value) -> neural::Result<()> {
    provider_failures::for_holds(db, status)?;
    // Enrich the local inspector, not the participation body or the runner.
    // Use its actual arrival predicate at this same read transaction. Timers
    // and controls are independent; a match does not assert admission.
    for r in status["participation"].as_array_mut().into_iter().flatten() {
        if r["body"]["continuation"]["kind"] == "wait"
            && r["body"]["departure"].is_null()
            && r["body"]["closed_by_activity"].is_null()
            && r["body"]["declined"] != true
        {
            r["wake_check"] = wake_check(db, &r["body"])
                .unwrap_or_else(|error| json!({"error":error.to_string()}));
        }
    }
    if let Some(parts) = status["participation"]
        .as_array_mut()
        .filter(|parts| parts.len() > 1)
    {
        // A workspace-wide control can append events to every activity without
        // changing any person's participation. Read the committed revisions'
        // order once, starting from the current heads, in the same snapshot.
        let mut query = db.prepare(
            "SELECT h.id,v.rowid FROM heads h LEFT JOIN versions v USING(kind,id,revision,digest)
             WHERE h.kind='participation'",
        )?;
        let order = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, Option<i64>>>>()?;
        for part in parts {
            if let Some(sequence) = part["reference"]["id"]
                .as_str()
                .and_then(|id| order.get(id))
            {
                part["write_order"] = Value::from(*sequence);
            }
        }
    }
    let pause_summary = compute_pause_summary(status);
    status["pause_summary"] = pause_summary;
    Ok(())
}

/// Compute consistent per-persona and workspace-level pause/cancel counts from
/// `status["personas"]`, `status["work"]`, `status["participation"]`, and
/// `status["controls"]`. Matches Stage/Ensemble Pulse semantics:
/// - Excludes `job:*` controls and retired personas.
/// - Expands `global`, `admission`, and `work:<id>` holds to the affected
///   non-retired personas instead of counting raw control rows.
/// - Deduplicates overlapping controls (e.g. `global` + `persona:<id>`).
/// - Prefers `canceled` over `paused`, and more specific scopes
///   (`persona:` > `work:` > `global` > `admission`) within the same state.
fn compute_pause_summary(status: &Value) -> Value {
    let rows = |key: &str| status[key].as_array().map(Vec::as_slice).unwrap_or(&[]);

    let mut paused_controls = 0usize;
    let mut canceled_controls = 0usize;
    let mut global_control: Option<(&str, &str)> = None;
    let mut admission_control: Option<(&str, &str)> = None;
    let mut work_controls: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut persona_controls: HashMap<&str, (&str, &str)> = HashMap::new();

    for ctrl in rows("controls") {
        let state = ctrl["state"].as_str().unwrap_or("");
        if !matches!(state, "paused" | "canceled") {
            continue;
        }
        let scope = ctrl["scope"].as_str().unwrap_or("");
        if scope.is_empty() || scope.starts_with("job:") {
            continue;
        }
        if state == "canceled" {
            canceled_controls += 1;
        } else {
            paused_controls += 1;
        }
        let reason = ctrl["last_failed_call"]["summary"]
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .or_else(|| {
                ctrl["reason"]
                    .as_str()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
            })
            .unwrap_or("");
        if scope == "global" {
            global_control = Some((state, reason));
        } else if scope == "admission" {
            admission_control = Some((state, reason));
        } else if let Some(wid) = scope.strip_prefix("work:") {
            if !wid.is_empty() {
                work_controls.insert(wid, (state, reason));
            }
        } else if let Some(pid) = scope.strip_prefix("persona:") {
            if !pid.is_empty() {
                persona_controls.insert(pid, (state, reason));
            }
        }
    }

    let mut open_works: HashSet<&str> = HashSet::new();
    for w in rows("work") {
        let body = &w["body"];
        let id = body["id"].as_str().unwrap_or("");
        if !id.is_empty() && body["phase"].as_str() != Some("dissolved") {
            open_works.insert(id);
        }
    }

    let mut has_open_part: HashSet<&str> = HashSet::new();
    let mut persona_active_works: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut work_active_members: HashMap<&str, Vec<&str>> = HashMap::new();

    for part in rows("participation") {
        let body = &part["body"];
        let pid = body["persona"].as_str().unwrap_or("");
        let wid = body["work"].as_str().unwrap_or("");
        if pid.is_empty() || wid.is_empty() || !open_works.contains(wid) {
            continue;
        }
        has_open_part.insert(pid);
        let closed = body["closed_by_activity"].is_string() || body["closed_by_activity"].is_object();
        let departed = body["departure"].is_string() || body["departure"].is_object();
        let declined = body["declined"] == true;
        if closed || departed || declined {
            continue;
        }
        let stopped = matches!(
            body["continuation"]["kind"].as_str(),
            Some("stop" | "stopped")
        ) && body["pending_resume"].is_null();
        if stopped {
            continue;
        }
        let p_works = persona_active_works.entry(pid).or_default();
        if !p_works.contains(&wid) {
            p_works.push(wid);
        }
        let w_members = work_active_members.entry(wid).or_default();
        if !w_members.contains(&pid) {
            w_members.push(pid);
        }
    }

    fn pick_better_hold<'a>(
        current: Option<(u8, u8, &'a str, String, &'a str)>,
        scope_rank: u8,
        state: &'a str,
        scope: String,
        reason: &'a str,
    ) -> Option<(u8, u8, &'a str, String, &'a str)> {
        let severity_rank = if state == "canceled" { 0 } else { 1 };
        let candidate = (severity_rank, scope_rank, state, scope, reason);
        match current {
            None => Some(candidate),
            Some(prev) if (candidate.0, candidate.1) < (prev.0, prev.1) => Some(candidate),
            Some(prev) => Some(prev),
        }
    }

    let mut seen_personas: HashSet<&str> = HashSet::new();
    let mut active_personas = 0usize;
    let mut paused_personas = 0usize;
    let mut canceled_personas = 0usize;
    let mut by_persona: BTreeMap<String, Value> = BTreeMap::new();
    let mut persona_state: HashMap<&str, &str> = HashMap::new();

    for p in rows("personas") {
        let body = &p["body"];
        let pid = body["id"].as_str().unwrap_or("");
        if pid.is_empty() || !seen_personas.insert(pid) {
            continue;
        }
        let retired = body["lifecycle"].as_str() == Some("retired") || body["retired"] == true;
        if retired {
            continue;
        }
        active_personas += 1;

        let active_works = persona_active_works
            .get(pid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if has_open_part.contains(pid) && active_works.is_empty() {
            continue;
        }

        let mut best: Option<(u8, u8, &str, String, &str)> = None;
        if let Some(&(state, reason)) = persona_controls.get(pid) {
            best = pick_better_hold(best, 0, state, format!("persona:{pid}"), reason);
        }
        for &wid in active_works {
            if let Some(&(state, reason)) = work_controls.get(wid) {
                best = pick_better_hold(best, 1, state, format!("work:{wid}"), reason);
            }
        }
        if let Some((state, reason)) = global_control {
            best = pick_better_hold(best, 2, state, "global".to_owned(), reason);
        }
        if let Some((state, reason)) = admission_control {
            best = pick_better_hold(best, 3, state, "admission".to_owned(), reason);
        }

        if let Some((_, _, state, scope, reason)) = best {
            if state == "canceled" {
                canceled_personas += 1;
            } else {
                paused_personas += 1;
            }
            persona_state.insert(pid, state);
            by_persona.insert(
                pid.to_owned(),
                json!({
                    "state": state,
                    "scope": scope,
                    "reason": reason,
                }),
            );
        }
    }

    let mut paused_works = 0usize;
    let mut canceled_works = 0usize;
    let mut by_work: BTreeMap<String, Value> = BTreeMap::new();
    for &wid in &open_works {
        let mut best: Option<(u8, u8, &str, String, &str)> = None;
        if let Some(&(state, reason)) = work_controls.get(wid) {
            best = pick_better_hold(best, 1, state, format!("work:{wid}"), reason);
        }
        if let Some((state, reason)) = global_control {
            best = pick_better_hold(best, 2, state, "global".to_owned(), reason);
        }
        if let Some((state, reason)) = admission_control {
            best = pick_better_hold(best, 3, state, "admission".to_owned(), reason);
        }
        let work_hold_state = if let Some((_, _, state, _, _)) = best {
            Some(state)
        } else if let Some(members) = work_active_members.get(wid).filter(|m| !m.is_empty()) {
            let mut all_held = true;
            let mut any_paused = false;
            let mut any_canceled = false;
            for &member in members {
                match persona_state.get(member).copied() {
                    Some("paused") => any_paused = true,
                    Some("canceled") => any_canceled = true,
                    _ => {
                        all_held = false;
                        break;
                    }
                }
            }
            if all_held && any_paused {
                Some("paused")
            } else if all_held && any_canceled {
                Some("canceled")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(state) = work_hold_state {
            if state == "canceled" {
                canceled_works += 1;
            } else {
                paused_works += 1;
            }
            by_work.insert(wid.to_owned(), json!(state));
        }
    }

    let global_state = global_control.map(|(state, _)| state);
    let admission_state = admission_control.map(|(state, _)| state);
    let workspace_canceled = global_state == Some("canceled")
        || admission_state == Some("canceled")
        || (active_personas > 0 && canceled_personas == active_personas);
    let workspace_paused = !workspace_canceled
        && (global_state == Some("paused")
            || admission_state == Some("paused")
            || (active_personas > 0
                && paused_personas + canceled_personas == active_personas
                && paused_personas > 0));

    json!({
        "active_personas": active_personas,
        "paused_personas": paused_personas,
        "canceled_personas": canceled_personas,
        "held_personas": paused_personas + canceled_personas,
        "open_works": open_works.len(),
        "paused_works": paused_works,
        "canceled_works": canceled_works,
        "paused_controls": paused_controls,
        "canceled_controls": canceled_controls,
        "global_state": global_state,
        "admission_state": admission_state,
        "workspace_paused": workspace_paused,
        "workspace_canceled": workspace_canceled,
        "by_persona": by_persona,
        "by_work": by_work,
    })
}

fn ensure_persona_origin(body: &mut Value) {
    if body.get("origin").is_none_or(Value::is_null) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("origin".into(), json!({"kind": "fresh_seed"}));
        }
    }
}

fn outcome_is_unfinished(body: &Value) -> bool {
    body["state"] != "withdrawn"
        && (body["state"] != "claimed_complete"
            || body["remaining"]
                .as_array()
                .is_some_and(|items| !items.is_empty()))
}

fn compute_outcome_ownership(
    outcomes: &[store::Record],
    participation: &[store::Record],
) -> neural::Result<BTreeMap<String, Value>> {
    let parts_by_id: HashMap<&str, &store::Record> = participation
        .iter()
        .map(|r| (r.reference.id.as_str(), r))
        .collect();
    let mut outcome_ownership = BTreeMap::new();
    for o in outcomes {
        let b = &o.body;
        let unfinished = outcome_is_unfinished(b);
        if b["owner"].is_null()
            && (b["released_by_departure"].is_string()
                || b["released_by_dissolution"].is_string())
        {
            outcome_ownership.insert(
                o.reference.handle(),
                json!({
                    "state": "unowned",
                    "follow_through_gap": unfinished,
                    "responsible": null,
                    "original_author": b["original_author"],
                    "departure": b["released_by_departure"],
                    "dissolution": b["released_by_dissolution"],
                    "accepted_handoff": null,
                    "accepted_responsibility": null,
                }),
            );
            continue;
        }
        let (Some(w), Some(owner)) = (b["work"].as_str(), b["owner"].as_str()) else {
            return Err(neural::failure("Incomplete outcome ownership"));
        };
        let part_key = format!("{w}/{owner}");
        let member = parts_by_id.get(part_key.as_str()).copied();
        let continuation = member.and_then(|r| r.body["continuation"]["kind"].as_str());
        let pending_resume = member.is_some_and(|r| !r.body["pending_resume"].is_null());
        let state = if b["state"] == "withdrawn" {
            "withdrawn"
        } else if !unfinished {
            "claimed_complete"
        } else if member.is_none_or(|r| {
            r.body["accepted"] != true
                || r.body["declined"] == true
                || r.body["departure"].is_string()
                || r.body["departure"].is_object()
                || r.body["closed_by_activity"].is_string()
                || r.body["closed_by_activity"].is_object()
        }) || (continuation == Some("stop") && !pending_resume)
        {
            "follow_through_gap"
        } else if continuation == Some("ready")
            || (pending_resume && matches!(continuation, Some("wait" | "stop")))
        {
            "ready_owner"
        } else if continuation == Some("wait") {
            "waiting_owner"
        } else {
            "follow_through_gap"
        };
        outcome_ownership.insert(
            o.reference.handle(),
            json!({
                "state": state,
                "follow_through_gap": state == "follow_through_gap",
                "responsible": owner,
                "continuation": continuation,
                "original_author": b.get("original_author").unwrap_or(&b["owner"]),
                "accepted_handoff": b["accepted_handoff"],
                "accepted_responsibility": b["accepted_responsibility"],
                "departure": b["released_by_departure"],
                "dissolution": b["released_by_dissolution"],
            }),
        );
    }
    Ok(outcome_ownership)
}

/// Phase 0 fast status projection: one bulk `heads JOIN objects` read for core
/// operational records (including `agreement` and `agreement_position`) +
/// in-memory `outcome_ownership`/`handoffs`/`controls` + tiny `delivery_reviews`
/// and `delivery_package_reviews` + index-only counts + unfinished jobs,
/// deferring heavy `delivery_mandates`, `question_applications`, `development`,
/// and `installations` until Phase 1.
pub(super) fn fast_status(db: &Connection) -> neural::Result<(Value, PathBuf)> {
    let mut personas: Vec<store::Record> = Vec::new();
    let mut work: Vec<store::Record> = Vec::new();
    let mut participation: Vec<store::Record> = Vec::new();
    let mut outcomes: Vec<store::Record> = Vec::new();
    let mut deliveries: Vec<store::Record> = Vec::new();
    let mut handoffs_raw: Vec<store::Record> = Vec::new();
    let mut control_heads: BTreeMap<String, store::Record> = BTreeMap::new();
    let mut human_requests: Vec<store::Record> = Vec::new();
    let mut human_task_roles: Vec<store::Record> = Vec::new();
    let mut acceptances: Vec<store::Record> = Vec::new();
    let mut agreements: Vec<store::Record> = Vec::new();
    let mut agreement_positions: Vec<store::Record> = Vec::new();
    let mut adoptions: Vec<store::Record> = Vec::new();
    let mut package_reviews: Vec<store::Record> = Vec::new();
    let mut directory = PathBuf::new();

    {
        let mut q = db.prepare(
            "SELECT h.kind,h.id,h.revision,h.digest,o.bytes
             FROM heads h LEFT JOIN objects o ON o.digest=h.digest
             WHERE h.kind IN (
                 'persona','work','participation','outcome','delivery',
                 'handoff','control','human_request','human_task_role',
                 'acceptance','agreement','agreement_position','adoption','package_review','config'
             )
             ORDER BY h.kind,h.id",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let id: String = r.get(1)?;
            let revision: i64 = r.get(2)?;
            let digest: String = r.get(3)?;
            let bytes: Option<Vec<u8>> = r.get(4)?;
            let mut body = decode_verified_json(&digest, bytes)?;
            if kind == "config" {
                if id == "runtime" {
                    if let Some(dir) = body["working_directory"].as_str() {
                        directory = PathBuf::from(dir);
                    }
                }
                continue;
            }
            if kind == "persona" {
                ensure_persona_origin(&mut body);
            }
            let record = store::Record {
                reference: store::Reference {
                    kind: kind.clone(),
                    id: id.clone(),
                    revision,
                    digest,
                },
                body,
            };
            match kind.as_str() {
                "persona" => personas.push(record),
                "work" => work.push(record),
                "participation" => participation.push(record),
                "outcome" => outcomes.push(record),
                "delivery" => deliveries.push(record),
                "handoff" => handoffs_raw.push(record),
                "control" => {
                    control_heads.insert(id, record);
                }
                "human_request" => human_requests.push(record),
                "human_task_role" => human_task_roles.push(record),
                "acceptance" => acceptances.push(record),
                "agreement" => agreements.push(record),
                "agreement_position" => agreement_positions.push(record),
                "adoption" => adoptions.push(record),
                "package_review" => package_reviews.push(record),
                _ => {}
            }
        }
    }

    let mut controls = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT scope,state,revision,reason,updated FROM controls ORDER BY scope",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let scope: String = r.get(0)?;
            let state: String = r.get(1)?;
            let revision: i64 = r.get(2)?;
            let reason: String = r.get(3)?;
            let updated: i64 = r.get(4)?;
            let mut value = json!({
                "scope": scope,
                "state": state,
                "revision": revision,
                "reason": reason,
                "updated": updated,
                "record": Value::Null,
                "origin": Value::Null,
            });
            if let Some(record) = control_heads.get(value["scope"].as_str().unwrap_or("")) {
                if ["scope", "state", "revision", "reason", "updated"]
                    .iter()
                    .all(|field| record.body[*field] == value[*field])
                {
                    value["record"] = json!(record.reference.handle());
                    value["origin"] = record.body["origin"].clone();
                }
            }
            controls.push(value);
        }
    }

    let counts = {
        let mut q = db.prepare("SELECT state,COUNT(*) FROM invocations GROUP BY state")?;
        let map = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        map
    };
    let effect_counts = {
        let mut q = db.prepare("SELECT state,COUNT(*) FROM outbox GROUP BY state")?;
        let map = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        map
    };

    let mut jobs = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT h.id,h.revision,h.digest,o.bytes
             FROM heads h LEFT JOIN objects o ON o.digest=h.digest
             WHERE h.kind='job'
               AND o.bytes IS NOT NULL
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT),'$.state') IN ('running','submitted','uncertain')
             ORDER BY h.id",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let revision: i64 = r.get(1)?;
            let digest: String = r.get(2)?;
            let bytes: Option<Vec<u8>> = r.get(3)?;
            let mut body = decode_verified_json(&digest, bytes)?;
            body["reference"] = json!(format!("job:{id}@{revision}"));
            jobs.push(body);
        }
    }

    let outcome_ownership = compute_outcome_ownership(&outcomes, &participation)?;

    let outcomes_by_id: HashMap<&str, &store::Record> = outcomes
        .iter()
        .map(|r| (r.reference.id.as_str(), r))
        .collect();
    let works_by_id: HashMap<&str, &store::Record> =
        work.iter().map(|r| (r.reference.id.as_str(), r)).collect();
    let mut handoffs = Vec::with_capacity(handoffs_raw.len());
    for record in handoffs_raw {
        let mut body = record.body;
        if body["state"] == "offered" {
            let outcome_id = body["outcome_id"]
                .as_str()
                .ok_or_else(|| neural::failure("Missing offered outcome"))?;
            let work_id = body["work"]
                .as_str()
                .ok_or_else(|| neural::failure("Missing handoff activity"))?;
            let head = outcomes_by_id
                .get(outcome_id)
                .ok_or_else(|| neural::failure(format!("missing outcome:{outcome_id}")))?;
            let brief = works_by_id
                .get(work_id)
                .ok_or_else(|| neural::failure(format!("missing work:{work_id}")))?;
            body["basis_current"] = json!(
                head.reference.handle() == body["outcome"]
                    && head.body["owner"] == body["from"]
                    && brief.reference.handle() == body["brief"]
            );
        }
        body["reference"] = json!(record.reference.handle());
        handoffs.push(body);
    }

    let mut delivery_reviews = BTreeMap::<String, Value>::new();
    {
        let mut q = db.prepare(
            "SELECT v.id,v.revision,v.digest,v.created,o.bytes
             FROM versions v LEFT JOIN objects o ON o.digest=v.digest
             WHERE v.kind='acceptance' ORDER BY v.rowid",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let revision: i64 = r.get(1)?;
            let digest: String = r.get(2)?;
            let created: i64 = r.get(3)?;
            let bytes: Option<Vec<u8>> = r.get(4)?;
            let review = decode_verified_json(&digest, bytes)?;
            let delivery = review["delivery"]
                .as_str()
                .ok_or_else(|| neural::failure("Review is missing its exact delivery"))?;
            let count = delivery_reviews
                .get(delivery)
                .and_then(|v| v["decision_count"].as_u64())
                .unwrap_or(0);
            delivery_reviews.insert(
                delivery.to_owned(),
                json!({
                    "reference": format!("acceptance:{id}@{revision}"),
                    "reviewer": review["user"],
                    "accepted": review["accepted"],
                    "reason": review["reason"],
                    "created": created,
                    "reviewed_brief": review["reviewed_brief"],
                    "brief_at_review": review["brief_at_review"],
                    "decision_count": count + 1,
                }),
            );
        }
    }

    let delivery_package_reviews = store::delivery_package_reviews(db)?;

    let mut status = json!({
        "format": "neural-runtime-v2",
        "personas": personas,
        "work": work,
        "participation": participation,
        "human_task_roles": human_task_roles,
        "installations": [],
        "development": [],
        "question_applications": [],
        "acceptances": acceptances,
        "delivery_reviews": delivery_reviews,
        "delivery_package_reviews": delivery_package_reviews,
        "package_reviews": package_reviews,
        "delivery_mandates": {},
        "agreements": agreements,
        "agreement_positions": agreement_positions,
        "adoptions": adoptions,
        "outcomes": outcomes,
        "outcome_ownership": outcome_ownership,
        "handoffs": handoffs,
        "deliveries": deliveries,
        "human_requests": human_requests,
        "jobs": jobs,
        "invocations": counts,
        "operations": effect_counts,
        "controls": controls,
        "meaning": "Stored activity, authored judgments and retained deliveries; not an independent quality verdict.",
    });
    enrich_status(db, &mut status)?;
    Ok((status, directory))
}

fn harvest_status_records(
    status: &Value,
    head_records: &mut HashMap<(String, String, i64, String), store::Record>,
) {
    for key in [
        "personas",
        "work",
        "participation",
        "human_task_roles",
        "installations",
        "development",
        "acceptances",
        "agreements",
        "agreement_positions",
        "adoptions",
        "outcomes",
        "deliveries",
    ] {
        for item in status[key].as_array().into_iter().flatten() {
            if let Ok(record) = serde_json::from_value::<store::Record>(item.clone()) {
                let k = (
                    record.reference.kind.clone(),
                    record.reference.id.clone(),
                    record.reference.revision,
                    record.reference.digest.clone(),
                );
                head_records.insert(k, record);
            }
        }
    }
}

/// Steady-state status loader that caches verified head records by `(kind, id, revision, digest)`
/// and memoizes expensive `delivery_mandates`, `delivery_reviews`, `delivery_package_reviews`,
/// `human_requests`, and `question_applications` projections across rapid commits.
pub(super) fn load_status_cached(
    db: &Connection,
    cache: &mut SnapshotCache,
) -> neural::Result<(Value, PathBuf)> {
    let mut all_heads: Vec<(String, String, i64, String)> = Vec::new();
    let mut delivery_sig: Vec<(String, i64, String)> = Vec::new();
    let mut work_rev_sig: Vec<(String, i64)> = Vec::new();
    let mut package_review_sig: Vec<(String, i64, String)> = Vec::new();
    let mut hr_heads_sig: Vec<(String, i64, String)> = Vec::new();
    let mut dev_heads_sig: Vec<(String, i64, String)> = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT kind,id,revision,digest FROM heads
             WHERE kind IN (
                 'persona','work','participation','human_task_role','installation',
                 'development','acceptance','agreement','agreement_position','adoption',
                 'outcome','delivery','handoff','job','control','human_request',
                 'package_review','config'
             )
             ORDER BY kind,id",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let id: String = r.get(1)?;
            let revision: i64 = r.get(2)?;
            let digest: String = r.get(3)?;
            match kind.as_str() {
                "delivery" => delivery_sig.push((id.clone(), revision, digest.clone())),
                "work" => work_rev_sig.push((id.clone(), revision)),
                "package_review" => package_review_sig.push((id.clone(), revision, digest.clone())),
                "human_request" => hr_heads_sig.push((id.clone(), revision, digest.clone())),
                "development" => dev_heads_sig.push((id.clone(), revision, digest.clone())),
                _ => {}
            }
            all_heads.push((kind, id, revision, digest));
        }
    }

    let hr_versions_max_rowid: i64 = db.query_row(
        "SELECT COALESCE(MAX(rowid),0) FROM versions WHERE kind='human_request'",
        [],
        |r| r.get(0),
    )?;
    // Five O(log N) covering-index MAX lookups on `events_kind_seq(kind, seq)`.
    let hr_events_max_seq: i64 = db.query_row(
        "SELECT MAX(s) FROM (
             SELECT COALESCE(MAX(seq),0) AS s FROM events WHERE kind='human_request'
             UNION ALL SELECT COALESCE(MAX(seq),0) FROM events WHERE kind='human_request_packet'
             UNION ALL SELECT COALESCE(MAX(seq),0) FROM events WHERE kind='human_request_withdrawn'
             UNION ALL SELECT COALESCE(MAX(seq),0) FROM events WHERE kind='human_request_progress'
             UNION ALL SELECT COALESCE(MAX(seq),0) FROM events WHERE kind='user_message'
         )",
        [],
        |r| r.get(0),
    )?;
    let qu_max_rowid: i64 = db.query_row(
        "SELECT COALESCE(MAX(rowid),0) FROM versions WHERE kind='question_use'",
        [],
        |r| r.get(0),
    )?;
    let cursor: i64 = if qu_max_rowid == 0 {
        0
    } else {
        db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?
    };
    let acceptance_sig: (i64, i64) = db.query_row(
        "SELECT COUNT(*),COALESCE(MAX(rowid),0) FROM versions WHERE kind='acceptance'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let hr_key = (hr_heads_sig, hr_versions_max_rowid, hr_events_max_seq);
    let qa_key = (qu_max_rowid, dev_heads_sig, cursor);
    let hr_hit = cache.status_parts.human_requests_key.as_ref() == Some(&hr_key);
    let qa_hit = qu_max_rowid == 0 || cache.status_parts.question_apps_key.as_ref() == Some(&qa_key);

    if !hr_hit || !qa_hit {
        let mut status = store::status(db)?;
        if !status["adoptions"].is_array() {
            status["adoptions"] = json!(store::list(db, "adoption")?);
        }
        for p in status["personas"].as_array_mut().into_iter().flatten() {
            if let Some(body) = p.get_mut("body") {
                ensure_persona_origin(body);
            }
        }
        let outcome_unfinished: HashMap<String, bool> = status["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                let id = o["reference"]["id"].as_str()?;
                let rev = o["reference"]["revision"].as_i64()?;
                Some((format!("outcome:{id}@{rev}"), outcome_is_unfinished(&o["body"])))
            })
            .collect();
        if let Some(ownership) = status["outcome_ownership"].as_object_mut() {
            for (handle, entry) in ownership.iter_mut() {
                if entry["state"] == "unowned" {
                    let unfinished = outcome_unfinished.get(handle).copied().unwrap_or(false);
                    entry["follow_through_gap"] = json!(unfinished);
                }
            }
        }
        let sp = &mut cache.status_parts;
        sp.human_requests = status["human_requests"].clone();
        sp.unavailable_human_requests = status.get("unavailable_human_requests").cloned();
        sp.human_requests_key = Some(hr_key);
        sp.question_applications = status["question_applications"].clone();
        sp.question_apps_key = Some(qa_key);
        sp.delivery_mandates = status["delivery_mandates"].clone();
        sp.delivery_mandates_key = Some((delivery_sig.clone(), work_rev_sig));
        sp.delivery_reviews = status["delivery_reviews"].clone();
        sp.delivery_reviews_key = Some(acceptance_sig);
        sp.delivery_package_reviews = status["delivery_package_reviews"].clone();
        sp.delivery_package_reviews_key = Some((package_review_sig, delivery_sig));
        harvest_status_records(&status, &mut sp.head_records);
        let directory = if let Some(cfg) = store::head(db, "config", "runtime")? {
            let dir = cfg.body["working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_default();
            let k = (
                cfg.reference.kind.clone(),
                cfg.reference.id.clone(),
                cfg.reference.revision,
                cfg.reference.digest.clone(),
            );
            sp.head_records.insert(k, cfg);
            dir
        } else {
            PathBuf::new()
        };
        return Ok((status, directory));
    }

    let mut personas: Vec<store::Record> = Vec::new();
    let mut work: Vec<store::Record> = Vec::new();
    let mut participation: Vec<store::Record> = Vec::new();
    let mut human_task_roles: Vec<store::Record> = Vec::new();
    let mut installations: Vec<store::Record> = Vec::new();
    let mut development: Vec<store::Record> = Vec::new();
    let mut acceptances: Vec<store::Record> = Vec::new();
    let mut agreements: Vec<store::Record> = Vec::new();
    let mut agreement_positions: Vec<store::Record> = Vec::new();
    let mut adoptions: Vec<store::Record> = Vec::new();
    let mut package_reviews: Vec<store::Record> = Vec::new();
    let mut outcomes: Vec<store::Record> = Vec::new();
    let mut deliveries: Vec<store::Record> = Vec::new();
    let mut handoffs_raw: Vec<store::Record> = Vec::new();
    let mut jobs_raw: Vec<store::Record> = Vec::new();
    let mut control_heads: BTreeMap<String, store::Record> = BTreeMap::new();
    let mut directory = PathBuf::new();
    let mut active_head_keys: HashSet<(String, String, i64, String)> =
        HashSet::with_capacity(all_heads.len());

    for (kind, id, revision, digest) in all_heads {
        if kind == "human_request" {
            continue;
        }
        if kind == "config" && id != "runtime" {
            continue;
        }
        let key = (kind.clone(), id.clone(), revision, digest.clone());
        let record = if let Some(cached) = cache.status_parts.head_records.get(&key) {
            cached.clone()
        } else {
            let mut body = read_verified_json(db, &digest)?;
            if kind == "persona" {
                ensure_persona_origin(&mut body);
            }
            let built = store::Record {
                reference: store::Reference {
                    kind: kind.clone(),
                    id: id.clone(),
                    revision,
                    digest,
                },
                body,
            };
            cache.status_parts.head_records.insert(key.clone(), built.clone());
            built
        };
        active_head_keys.insert(key);
        match kind.as_str() {
            "config" => {
                if let Some(dir) = record.body["working_directory"].as_str() {
                    directory = PathBuf::from(dir);
                }
            }
            "persona" => personas.push(record),
            "work" => work.push(record),
            "participation" => participation.push(record),
            "human_task_role" => human_task_roles.push(record),
            "installation" => installations.push(record),
            "development" => development.push(record),
            "acceptance" => acceptances.push(record),
            "agreement" => agreements.push(record),
            "agreement_position" => agreement_positions.push(record),
            "adoption" => adoptions.push(record),
            "package_review" => package_reviews.push(record),
            "outcome" => outcomes.push(record),
            "delivery" => deliveries.push(record),
            "handoff" => handoffs_raw.push(record),
            "job" => jobs_raw.push(record),
            "control" => {
                control_heads.insert(id, record);
            }
            _ => {}
        }
    }
    cache
        .status_parts
        .head_records
        .retain(|k, _| active_head_keys.contains(k));

    let mut controls = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT scope,state,revision,reason,updated FROM controls ORDER BY scope",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let scope: String = r.get(0)?;
            let state: String = r.get(1)?;
            let revision: i64 = r.get(2)?;
            let reason: String = r.get(3)?;
            let updated: i64 = r.get(4)?;
            let mut value = json!({
                "scope": scope,
                "state": state,
                "revision": revision,
                "reason": reason,
                "updated": updated,
                "record": Value::Null,
                "origin": Value::Null,
            });
            if let Some(record) = control_heads.get(value["scope"].as_str().unwrap_or("")) {
                if ["scope", "state", "revision", "reason", "updated"]
                    .iter()
                    .all(|field| record.body[*field] == value[*field])
                {
                    value["record"] = json!(record.reference.handle());
                    value["origin"] = record.body["origin"].clone();
                }
            }
            controls.push(value);
        }
    }

    let counts = {
        let mut q = db.prepare("SELECT state,COUNT(*) FROM invocations GROUP BY state")?;
        let map = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        map
    };
    let effect_counts = {
        let mut q = db.prepare("SELECT state,COUNT(*) FROM outbox GROUP BY state")?;
        let map = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        map
    };

    let outcome_ownership = compute_outcome_ownership(&outcomes, &participation)?;

    let outcomes_by_id: HashMap<&str, &store::Record> = outcomes
        .iter()
        .map(|r| (r.reference.id.as_str(), r))
        .collect();
    let works_by_id: HashMap<&str, &store::Record> =
        work.iter().map(|r| (r.reference.id.as_str(), r)).collect();
    let mut handoffs = Vec::with_capacity(handoffs_raw.len());
    for record in handoffs_raw {
        let mut body = record.body;
        if body["state"] == "offered" {
            let outcome_id = body["outcome_id"]
                .as_str()
                .ok_or_else(|| neural::failure("Missing offered outcome"))?;
            let work_id = body["work"]
                .as_str()
                .ok_or_else(|| neural::failure("Missing handoff activity"))?;
            let head = outcomes_by_id
                .get(outcome_id)
                .ok_or_else(|| neural::failure(format!("missing outcome:{outcome_id}")))?;
            let brief = works_by_id
                .get(work_id)
                .ok_or_else(|| neural::failure(format!("missing work:{work_id}")))?;
            body["basis_current"] = json!(
                head.reference.handle() == body["outcome"]
                    && head.body["owner"] == body["from"]
                    && brief.reference.handle() == body["brief"]
            );
        }
        body["reference"] = json!(record.reference.handle());
        handoffs.push(body);
    }

    let jobs: Vec<Value> = jobs_raw
        .into_iter()
        .map(|record| {
            let mut body = record.body;
            body["reference"] = json!(record.reference.handle());
            body
        })
        .collect();

    let mandates_key = (delivery_sig.clone(), work_rev_sig);
    let delivery_mandates = if cache.status_parts.delivery_mandates_key.as_ref() == Some(&mandates_key) {
        cache.status_parts.delivery_mandates.clone()
    } else {
        let fresh = json!(store::delivery_mandates(db, None)?);
        cache.status_parts.delivery_mandates = fresh.clone();
        cache.status_parts.delivery_mandates_key = Some(mandates_key);
        fresh
    };

    let delivery_reviews = if cache.status_parts.delivery_reviews_key == Some(acceptance_sig) {
        cache.status_parts.delivery_reviews.clone()
    } else {
        let fresh = json!(store::delivery_reviews(db)?);
        cache.status_parts.delivery_reviews = fresh.clone();
        cache.status_parts.delivery_reviews_key = Some(acceptance_sig);
        fresh
    };

    let pkg_reviews_key = (package_review_sig, delivery_sig);
    let delivery_package_reviews =
        if cache.status_parts.delivery_package_reviews_key.as_ref() == Some(&pkg_reviews_key) {
            cache.status_parts.delivery_package_reviews.clone()
        } else {
            let fresh = json!(store::delivery_package_reviews(db)?);
            cache.status_parts.delivery_package_reviews = fresh.clone();
            cache.status_parts.delivery_package_reviews_key = Some(pkg_reviews_key);
            fresh
        };

    let question_applications = if qu_max_rowid == 0 {
        json!([])
    } else {
        cache.status_parts.question_applications.clone()
    };

    let mut status = json!({
        "format": "neural-runtime-v2",
        "personas": personas,
        "work": work,
        "participation": participation,
        "human_task_roles": human_task_roles,
        "installations": installations,
        "development": development,
        "question_applications": question_applications,
        "acceptances": acceptances,
        "delivery_reviews": delivery_reviews,
        "delivery_package_reviews": delivery_package_reviews,
        "package_reviews": package_reviews,
        "delivery_mandates": delivery_mandates,
        "agreements": agreements,
        "agreement_positions": agreement_positions,
        "adoptions": adoptions,
        "outcomes": outcomes,
        "outcome_ownership": outcome_ownership,
        "handoffs": handoffs,
        "deliveries": deliveries,
        "human_requests": cache.status_parts.human_requests.clone(),
        "jobs": jobs,
        "invocations": counts,
        "operations": effect_counts,
        "controls": controls,
        "meaning": "Stored activity, authored judgments and retained deliveries; not an independent quality verdict.",
    });
    if let Some(unavailable) = cache.status_parts.unavailable_human_requests.as_ref() {
        status["unavailable_human_requests"] = unavailable.clone();
    }
    Ok((status, directory))
}
