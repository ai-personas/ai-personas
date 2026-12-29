//! Discovery, not a broadcast of a volunteer's report or an assignment to a peer.
use super::{failure, following, same_terms, store, Result};
use crate::neural::protocol::Participation;
use rusqlite::{params, params_from_iter, Connection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Args, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// Include completed, unable and withdrawn requests as well as active steps.
    #[arg(long)]
    #[serde(default)]
    include_closed: bool,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    offset: usize,
    #[arg(long, default_value_t = default_page_size())]
    #[serde(default = "default_page_size")]
    page_size: usize,
}

fn default_page_size() -> usize {
    20
}

fn ids(db: &Connection, work: Option<&str>) -> Result<BTreeSet<String>> {
    // Prefer the opening activity to a head's claim about where it belongs.
    // Even if the opening and its head are both lost, the addressed issue
    // notice can still identify a request. It cannot tell us its status now.
    let mut ids = BTreeSet::new();
    let mut issues = db.prepare_cached(if work.is_some() {
        "SELECT digest FROM events WHERE work=?1 AND target='user' AND kind='human_request'"
    } else {
        "SELECT digest FROM events WHERE target='user' AND kind='human_request'"
    })?;
    for digest in issues.query_map(params_from_iter(work), |r| r.get::<_, String>(0))? {
        if let Ok(notice) = store::object::<Value>(db, &digest?) {
            if let Some((id, 1)) = notice["reference"].as_str().and_then(following::address) {
                ids.insert(id.to_owned());
            }
        }
    }
    if let Some(work_id) = work {
        // Fast O(log N) lookup of openings authored by invocations in this work.
        let mut by_invocation = db.prepare_cached(
            "SELECT v.id FROM invocations i
             JOIN versions v ON v.kind='human_request' AND v.invocation=i.id
             WHERE i.work=?1 AND v.revision=1",
        )?;
        for id in by_invocation.query_map([work_id], |r| r.get::<_, String>(0))? {
            ids.insert(id?);
        }
        // Only inspect orphan heads/versions lacking a valid opening invocation row
        // (zero rows in healthy workspaces — avoids scanning other works' objects).
        let mut orphans = db.prepare_cached(
            "WITH orphan_sources AS (
                 SELECT h.id,h.digest FROM heads h
                 WHERE h.kind='human_request'
                   AND NOT EXISTS (
                       SELECT 1 FROM versions v1 JOIN invocations i ON i.id=v1.invocation
                       WHERE v1.kind='human_request' AND v1.id=h.id AND v1.revision=1
                   )
                 UNION ALL
                 SELECT v.id,v.digest FROM versions v
                 WHERE v.kind='human_request'
                   AND NOT EXISTS (
                       SELECT 1 FROM versions v1 JOIN invocations i ON i.id=v1.invocation
                       WHERE v1.kind='human_request' AND v1.id=v.id AND v1.revision=1
                   )
             )
             SELECT DISTINCT s.id FROM orphan_sources s JOIN objects o USING(digest)
             WHERE CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                   THEN json_extract(CAST(o.bytes AS TEXT),'$.work') END=?1",
        )?;
        for id in orphans.query_map([work_id], |r| r.get::<_, String>(0))? {
            ids.insert(id?);
        }
    } else {
        let mut all = db.prepare_cached(
            "SELECT id FROM heads WHERE kind='human_request'
             UNION SELECT id FROM versions WHERE kind='human_request'",
        )?;
        for id in all.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(id?);
        }
    }
    Ok(ids)
}

type WorkNoticedRevisions = BTreeMap<String, BTreeMap<String, i64>>;

/// Batch-load maximum revision noticed in `events` per `(request_id -> requester)`
/// for a single activity, avoiding an O(M * U) rescan of `user_message` events.
fn work_max_noticed_revisions(db: &Connection, work: &str) -> Result<WorkNoticedRevisions> {
    let mut max_rev: WorkNoticedRevisions = BTreeMap::new();
    let mut query = db.prepare_cached(
        "SELECT e.actor,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.reference') END
         FROM events e JOIN objects o USING(digest)
         WHERE e.work=?1 AND e.target='user' AND e.invocation IS NOT NULL
           AND e.kind IN ('human_request_packet','human_request_withdrawn')
         UNION ALL
         SELECT e.target,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.human_request') END
         FROM events e JOIN objects o USING(digest)
         WHERE e.work=?1 AND e.invocation IS NULL
           AND e.kind IN ('human_request_progress','user_message')",
    )?;
    let mut rows = query.query([work])?;
    while let Some(row) = rows.next()? {
        // Read only the address, never the operator's words or returned files.
        if let Some((id, revision)) = row.get_ref(1)?.as_str().ok().and_then(following::address) {
            let requester = row.get::<_, String>(0)?;
            let entry = max_rev
                .entry(id.to_owned())
                .or_default()
                .entry(requester)
                .or_insert(0);
            if revision > *entry {
                *entry = revision;
            }
        }
    }
    Ok(max_rev)
}

/// A lost successor row plus a regressed head can agree with each other.
/// A later packet notice, withdrawal or addressed status return contradicts
/// that head, but does not supply the missing edition, its status or files.
fn later_notice(db: &Connection, record: &store::Record) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.reference') END
         FROM events e JOIN objects o USING(digest)
         WHERE e.work=?1 AND e.actor=?2 AND e.target='user' AND e.invocation IS NOT NULL
           AND e.kind IN ('human_request_packet','human_request_withdrawn')
         UNION ALL
         SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.human_request') END
         FROM events e JOIN objects o USING(digest)
         WHERE e.work=?1 AND e.target=?2 AND e.invocation IS NULL
           AND e.kind IN ('human_request_progress','user_message')",
    )?;
    let mut rows =
        query.query(params![record.body["work"].as_str(), record.body["requester"].as_str()])?;
    while let Some(row) = rows.next()? {
        // Read only the address, never the operator's words or returned files.
        if row
            .get_ref(0)?
            .as_str()
            .ok()
            .and_then(following::address)
            .is_some_and(|(id, revision)| {
                id == record.reference.id && revision > record.reference.revision
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// This is a register observation, not verification of the packet or a report.
/// Check the opening author, unchanged outside action, latest retained edition
/// and status/holder pair before giving anyone an actionable current address.
fn verified(db: &Connection, work: Option<&str>, id: &str) -> Result<store::Record> {
    verified_with_notices(db, work, id, None)
}

fn verified_with_notices(
    db: &Connection,
    work: Option<&str>,
    id: &str,
    work_notices: Option<&WorkNoticedRevisions>,
) -> Result<store::Record> {
    let head = store::required(db, "human_request", id)?;
    let body = &head.body;
    let first = store::exact(db, &format!("human_request:{id}@1"))?;
    let (revision, digest, authority): (i64, String, bool) = db.query_row(
        "SELECT v.revision,v.digest,i.work IS ?2 AND i.actor IS ?3 AND ?4 IS 'experience:'||i.id||'@1'
         FROM versions v JOIN versions opening ON opening.kind=v.kind AND opening.id=v.id AND opening.revision=1
         LEFT JOIN invocations i ON i.id=opening.invocation
         WHERE v.kind='human_request' AND v.id=?1 ORDER BY v.revision DESC LIMIT 1",
        params![id, body["work"].as_str(), body["requester"].as_str(), first.body["decision"].as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if following::address(&head.reference.handle()).is_none()
        || revision != head.reference.revision
        || digest != head.reference.digest
        || !authority
        || body["work"].as_str().is_none_or(|w| w.is_empty())
        || work.is_some_and(|w| body["work"] != w)
        || !same_terms(&first.body, body)
    {
        return Err(failure(
            "Request register does not match its retained terms and edition",
        ));
    }
    if !valid_status(body)
        || body["action"].as_str().is_none_or(|s| s.trim().is_empty())
    {
        return Err(failure(
            "Request status, requester or holder is unavailable",
        ));
    }
    let has_later = match work_notices {
        Some(notices) => body["requester"]
            .as_str()
            .and_then(|req| notices.get(&head.reference.id)?.get(req))
            .is_some_and(|&rev| rev > head.reference.revision),
        None => later_notice(db, &head)?,
    };
    if has_later {
        return Err(failure("A later update was recorded for this request, but its current edition is unavailable"));
    }
    Ok(head)
}

pub(super) fn current(db: &Connection, work: &str, id: &str) -> Result<store::Record> {
    verified(db, Some(work), id)
}

/// Recheck a Field desk selection in the *same read snapshot* used to export
/// its files. A historical export by exact address has no such current claim.
pub fn check_current_export(db: &Connection, reference: &str, digest: &str) -> Result<()> {
    let (id, selected) = following::address(reference)
        .ok_or_else(|| failure("Select an exact outside request edition"))?;
    let current = verified(db, None, id).map_err(|e| failure(format!(
        "Current request unavailable. Nothing was saved. Check the Field desk before exporting: {e}"
    )))?;
    if selected != current.reference.revision {
        return Err(failure(format!("You selected edition {selected}; the request is now at edition {}. Nothing was saved. Reopen the request to see its instructions and files.", current.reference.revision)));
    }
    if current.reference.digest != digest {
        return Err(failure("The request differs from the edition you selected. Nothing was saved. Reopen the request to inspect it."));
    }
    Ok(())
}

/// Resolve a write against the current register inside its transaction. Leave
/// historical reads on exact editions; they need no available head today.
pub(super) fn for_update(db: &Connection, reference: &str) -> Result<store::Record> {
    let (id, revision) = following::address(reference)
        .ok_or_else(|| failure("Select an exact human request revision"))?;
    let record = verified(db, None, id)?;
    if record.reference.revision != revision {
        return Err(failure(
            "This request changed. Read its latest status before responding",
        ));
    }
    Ok(record)
}

/// The Field desk needs full records for the verified editions only. Retain
/// separate diagnostics for unknown entries, never a stale response form.
pub(crate) fn workspace(db: &Connection) -> Result<(Vec<store::Record>, Vec<Value>)> {
    let mut records = Vec::new();
    let mut unavailable = Vec::new();
    let mut notices_by_work: BTreeMap<String, WorkNoticedRevisions> = BTreeMap::new();
    for id in ids(db, None)? {
        let work_name = store::head(db, "human_request", &id)
            .ok()
            .flatten()
            .and_then(|head| {
                head.body["work"]
                    .as_str()
                    .filter(|w| !w.is_empty())
                    .map(str::to_owned)
            });
        let work_notices = if let Some(work) = work_name {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                notices_by_work.entry(work.clone())
            {
                slot.insert(work_max_noticed_revisions(db, &work)?);
            }
            notices_by_work.get(&work)
        } else {
            None
        };
        match verified_with_notices(db, None, &id, work_notices) {
            Ok(record) => records.push(record),
            Err(e) => unavailable.push(json!({"request_id":id,"unavailable":e.to_string()})),
        }
    }
    Ok((records, unavailable))
}

pub(super) fn valid_status(body: &Value) -> bool {
    let named = |key: &str| body[key].as_str().is_some_and(|s| !s.trim().is_empty());
    let valid_holder = match body["state"].as_str() {
        Some("open" | "withdrawn") => body.get("claimed_by") == Some(&Value::Null),
        Some("in_progress" | "completed" | "unable") => named("claimed_by"),
        _ => false,
    };
    named("requester") && named("title") && valid_holder
}

pub(super) fn summary(record: &store::Record) -> Value {
    let body = &record.body;
    json!({"reference":record.reference.handle(),"title":body["title"],"requester":body["requester"],
        "state":body["state"],"claimed_by":body["claimed_by"]})
}

fn active(body: &Value) -> bool {
    matches!(body["state"].as_str(), Some("open" | "in_progress"))
}

/// The status-only page recorded by a lookup, independent of today's register.
/// Never turn a malformed return (or a report containing other material) into
/// an empty page or an edition link. The raw receipt remains inspectable.
pub fn entries_at_lookup<'a>(work: &str, page: &'a Value) -> Option<&'a [Value]> {
    let unknown = page.get("status_unavailable_count");
    if page["work"] != work
        || page.as_object()?.len() != 4 + usize::from(unknown.is_some())
        || unknown.is_some_and(|n| !n.is_u64())
    {
        return None;
    }
    let all = page["include_closed"].as_bool()?;
    let next = page.get("next_offset")?;
    let rows = page["requests"].as_array()?;
    if !next.is_null() && (rows.is_empty() || next.as_u64()? < rows.len() as u64) {
        return None;
    }
    let mut prior = None;
    for row in rows {
        let (id, _) = following::address(row["reference"].as_str()?)?;
        if prior.is_some_and(|p| p >= id)
            || row.as_object()?.len() != 5
            || !valid_status(row)
            || (!all && !active(row))
        {
            return None;
        }
        prior = Some(id);
    }
    Some(rows)
}

fn file_count(record: &store::Record) -> Option<usize> {
    record.body["artifacts"]
        .as_array()
        .filter(|files| {
            files
                .iter()
                .all(|f| f.as_str().is_some_and(|r| !r.is_empty()))
        })
        .map(Vec::len)
}

/// Operator observation, including the reason a known request is unavailable.
/// A closure retains exactly this projection and does not change any holder.
pub(crate) fn observations(db: &Connection, work: &str) -> Result<Vec<Value>> {
    let ids = ids(db, Some(work))?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let notices = work_max_noticed_revisions(db, work)?;
    Ok(ids
        .into_iter()
        .map(
            |id| match verified_with_notices(db, Some(work), &id, Some(&notices)) {
                Ok(record) => {
                    let mut step = summary(&record);
                    step["source"] = json!(format!("object:{}", record.reference.digest));
                    step["file_count"] = json!(file_count(&record));
                    step
                }
                Err(e) => json!({"request_id":id,"unavailable":e.to_string()}),
            },
        )
        .collect())
}

/// Keep unverified editions out of both the caller's open dependencies and the
/// peer directory. An unknown status is neither open nor closed. Only its count
/// is supplied: no guessed requester, selectable handle, note or file.
pub(in crate::neural) fn supply_into(
    db: &Connection,
    part: &Participation,
    recovering: bool,
    target: &mut serde_json::Map<String, Value>,
) -> Result<()> {
    let ids = ids(db, Some(&part.work))?;
    if ids.is_empty() {
        return Ok(());
    }
    let notices = work_max_noticed_revisions(db, &part.work)?;
    const MAX_PEER_OPEN_REQUESTS: usize = 24;
    let mut outside = json!({"lookup":"human.requests","activity":part.work});
    let mut own = Vec::new();
    let mut peer_open = Vec::new();
    let mut peer_open_total = 0usize;
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let ordinary = part.accepted && !recovering;
    let mut missing_comparisons = 0usize;
    let mut unavailable = 0usize;
    for id in ids {
        let Ok(record) = verified_with_notices(db, Some(&part.work), &id, Some(&notices)) else {
            unavailable += 1;
            continue;
        };
        if active(&record.body) {
            if record.body["requester"] == part.persona {
                let b = &record.body;
                let mut step = json!({"reference":record.reference.handle(),"title":b["title"],"state":b["state"],
                    "claimed_by":b["claimed_by"],"deliveries":b["deliveries"],"file_count":file_count(&record)});
                if ordinary {
                    step["action"] = b["action"].clone();
                    step["return_requested"] = b["return_requested"].clone();
                }
                own.push(step);
            } else if part.accepted {
                peer_open_total += 1;
                if ordinary && peer_open.len() < MAX_PEER_OPEN_REQUESTS {
                    // Public 5-field register summary only — never exposes the requester's
                    // private action/return instructions, attachments, or human reports.
                    peer_open.push(summary(&record));
                }
            }
        }
        match following::change(db, part, &record) {
            Ok(Some(change)) => changed.push(change),
            Ok(None)
                if ordinary
                    && record.body["requester"] != part.persona
                    && following::after(part, &id) == Some(record.reference.revision) =>
            {
                // Their selected dependency still has this public status. It
                // is neither an arrival nor access to the requester's report.
                unchanged.push(summary(&record));
            }
            Ok(None) => (),
            Err(_) => missing_comparisons += 1,
        }
    }
    if !unchanged.is_empty() {
        outside["unchanged_followed"] = json!(unchanged);
    }
    if !changed.is_empty() {
        outside["followed_editions"] = json!(changed);
    }
    if missing_comparisons != 0 {
        outside["followed_comparison_unavailable_count"] = json!(missing_comparisons);
    }
    if unavailable != 0 {
        outside["status_unavailable_count"] = json!(unavailable);
    }
    if part.accepted && recovering && peer_open_total > 0 {
        outside["peer_open_count"] = json!(peer_open_total);
    } else if ordinary && peer_open_total > peer_open.len() {
        outside["peer_open_human_requests_omitted_count"] =
            json!(peer_open_total - peer_open.len());
    }
    if !own.is_empty() {
        target.insert("open_human_requests".into(), json!(own));
    }
    if !peer_open.is_empty() {
        target.insert("peer_open_human_requests".into(), json!(peer_open));
    }
    target.insert("outside_steps".into(), outside);
    Ok(())
}

pub(crate) fn list(db: &Connection, work: &str, query: Lookup) -> Result<Value> {
    if query.page_size == 0 {
        return Err(failure("Choose a positive request page size"));
    }
    let ids = ids(db, Some(work))?;
    let notices = if ids.is_empty() {
        BTreeMap::new()
    } else {
        work_max_noticed_revisions(db, work)?
    };
    let mut entries = Vec::new();
    let mut matched = 0;
    let mut next = None;
    let mut unavailable = 0usize;
    for id in ids {
        let Ok(record) = verified_with_notices(db, Some(work), &id, Some(&notices)) else {
            unavailable += 1;
            continue;
        };
        if !query.include_closed && !active(&record.body) {
            continue;
        }
        if matched >= query.offset {
            if entries.len() < query.page_size {
                entries.push(summary(&record));
            } else {
                next.get_or_insert(matched);
            }
        }
        matched += 1;
    }
    let mut page = json!({"work":work,"requests":entries,"next_offset":next,"include_closed":query.include_closed});
    if unavailable != 0 {
        page["status_unavailable_count"] = json!(unavailable);
    }
    Ok(page)
}
