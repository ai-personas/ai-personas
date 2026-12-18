//! Attributed feedback on an exact shared resource revision. Publishing also
//! creates an addressed experience in the reporting activity.
use super::{failure, id, store, Result};
use clap::Args;
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn default_note_kind() -> String {
    "note".to_owned()
}

fn extract_asset_id(asset_ref_or_id: &str) -> &str {
    let stripped = asset_ref_or_id
        .strip_prefix("asset:")
        .unwrap_or(asset_ref_or_id);
    stripped.rsplit_once('@').map_or(stripped, |(id, _)| id)
}

#[derive(Clone, Debug, Args, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Feedback {
    /// Exact asset revision that the observation concerns.
    pub reference: String,
    /// Your observation. Explain what happened and the limits of what you checked.
    pub text: String,
    /// Feedback kind: "warning" (enduring active warning attached inline on reads until resolved), "note" (default), or "resolved" (resolves an active warning named by reply_to).
    #[serde(default = "default_note_kind")]
    #[arg(long, default_value = "note")]
    #[schemars(extend("enum" = ["warning", "note", "resolved"]))]
    pub kind: String,
    /// Exact supporting references you choose to share, such as a run receipt or a derived asset.
    #[serde(default)]
    #[arg(long = "evidence")]
    pub evidence: Vec<String>,
    /// Optional exact asset_feedback reference on this revision, to answer its author (or resolve a warning when kind="resolved").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[arg(long)]
    pub reply_to: Option<String>,
}

#[derive(Clone, Debug, Args, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct History {
    /// Exact asset revision. Different revisions have their own reports.
    pub reference: String,
    #[serde(default)]
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    #[serde(default = "page_size")]
    #[arg(long, default_value_t = 20)]
    pub page_size: usize,
}

fn page_size() -> usize {
    20
}

fn asset(db: &Connection, reference: &str) -> Result<store::Record> {
    let asset = store::exact(db, reference)?;
    if asset.reference.kind != "asset" || asset.reference.handle() != reference {
        return Err(failure("Choose an exact shared asset revision"));
    }
    Ok(asset)
}

fn escape_like_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(super) fn publish(
    db: &Connection,
    work: &str,
    author: &str,
    invocation: Option<&str>,
    feedback: &Feedback,
) -> Result<Value> {
    let kind = feedback.kind.trim();
    if !matches!(kind, "warning" | "note" | "resolved") {
        return Err(failure(
            "asset.feedback kind must be one of \"warning\", \"note\", or \"resolved\"",
        ));
    }
    if feedback.text.trim().is_empty() {
        return Err(failure(if kind == "resolved" {
            "Resolving a warning requires a non-empty explanation describing why or how the warning was resolved"
        } else {
            "Give the observation you want to share"
        }));
    }
    if kind == "resolved" && feedback.reply_to.is_none() {
        return Err(failure(
            "Resolving a warning requires reply_to naming the exact warning asset_feedback reference",
        ));
    }
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let scan = crate::secret_hygiene::scan_text("asset.feedback.text", &feedback.text, &live_secrets);
    if !scan.is_clean() {
        return Err(failure(scan.format_block_error(
            "asset.feedback",
            "Remove secrets or credentials from shared asset feedback before publishing.",
        )));
    }
    store::required(db, "work", work)?;
    let source = asset(db, &feedback.reference)?;
    let owner = source.body["last_content_author"]
        .as_str()
        .or(source.body["owner"].as_str())
        .ok_or_else(|| failure("The asset has no recorded content author"))?;
    super::operations::check_shared_evidence(db, invocation.map(|_| author), &feedback.evidence)?;
    let (recipient, recipient_kind) = if let Some(parent) = &feedback.reply_to {
        let report = store::exact(db, parent)?;
        if kind == "resolved" {
            let parent_asset_id = report.body["asset_id"]
                .as_str()
                .or_else(|| report.body["asset"].as_str().map(extract_asset_id));
            if report.reference.kind != "asset_feedback"
                || report.reference.handle() != *parent
                || parent_asset_id != Some(source.reference.id.as_str())
            {
                return Err(failure(
                    "Resolve an exact warning feedback report on the same asset",
                ));
            }
            if report.body["kind"].as_str() != Some("warning") {
                return Err(failure(
                    "kind=\"resolved\" must reply_to an existing warning feedback record",
                ));
            }
        } else if report.reference.kind != "asset_feedback"
            || report.reference.handle() != *parent
            || report.body["asset"] != feedback.reference
        {
            return Err(failure(
                "Answer an exact feedback report on the same asset revision",
            ));
        }
        let who = report.body["author"]
            .as_str()
            .ok_or_else(|| failure("Missing feedback author"))?;
        let author_kind = report.body["author_kind"]
            .as_str()
            .ok_or_else(|| failure("Missing feedback authorship"))?;
        (who.to_owned(), author_kind.to_owned())
    } else {
        (owner.to_owned(), "persona".to_owned())
    };
    let revision_call: Option<String> = db.query_row(
        "SELECT invocation FROM versions WHERE kind='asset' AND id=?1 AND revision=?2",
        params![source.reference.id, source.reference.revision],
        |r| r.get(0),
    )?;
    let key = id("feedback")?;
    let reference = format!("asset_feedback:{key}@1");
    let mut report = json!({"reference":reference,"asset":feedback.reference,"asset_id":source.reference.id,"path":source.body["path"],
        "kind":kind,"content_author":owner,"content_decision":source.body["origin_decision"],"revision_decision":revision_call,
        "author":author,"author_kind":if invocation.is_some(){"persona"}else{"operator"},
        "work":work,"decision":invocation,"recipient":recipient,"recipient_kind":recipient_kind,
        "text":feedback.text,"evidence":feedback.evidence,"reply_to":feedback.reply_to});
    // Persona IDs cannot contain a colon. Operator display names may coincide
    // with a persona, so route the event using a distinct address.
    let sender = if invocation.is_some() {
        author.to_owned()
    } else {
        format!("operator:{author}")
    };
    let target = if recipient_kind == "operator" {
        format!("operator:{recipient}")
    } else {
        recipient.clone()
    };
    let sequence = store::event(
        db,
        work,
        &sender,
        &target,
        "asset_feedback",
        &report,
        invocation,
    )?;
    report["sequence"] = json!(sequence);
    report["experience"] = json!(format!("experience:event-{sequence}@1"));
    store::write(db, "asset_feedback", &key, 0, &report, invocation)?;
    Ok(
        json!({"reference":reference,"asset":feedback.reference,"kind":kind,"recipient":recipient,"recipient_kind":recipient_kind,
        "experience":format!("experience:event-{sequence}@1")}),
    )
}

const REPORTS: &str =
    "FROM versions v JOIN objects o ON o.digest=v.digest WHERE v.kind='asset_feedback' AND json_valid(CAST(o.bytes AS TEXT))";
const ASSET: &str = " AND json_extract(CAST(o.bytes AS TEXT),'$.asset')=?1";

/// Count and address only. Reading an asset does not load later commentary,
/// while enduring asset-wide active warnings always remain visible.
pub(super) fn cue(db: &Connection, reference: &str) -> Result<Option<Value>> {
    let revision_row: Option<(i64, String)> = db
        .query_row(
            &format!(
                "SELECT COUNT(*) OVER (),v.id {REPORTS}{ASSET} ORDER BY v.rowid DESC LIMIT 1"
            ),
            [reference],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let warnings = active_warnings(db, reference)?;
    match (revision_row, warnings.is_empty()) {
        (None, true) => Ok(None),
        (Some((count, id)), true) => Ok(Some(json!({
            "count": count,
            "latest": format!("asset_feedback:{id}@1"),
        }))),
        (Some((count, id)), false) => Ok(Some(json!({
            "count": count,
            "latest": format!("asset_feedback:{id}@1"),
            "active_warning_count": warnings.len(),
            "active_warnings": &warnings,
        }))),
        (None, false) => {
            let latest = warnings
                .last()
                .and_then(|w| w["reference"].as_str())
                .map(str::to_owned);
            Ok(Some(json!({
                "count": 0,
                "latest": latest,
                "active_warning_count": warnings.len(),
                "active_warnings": &warnings,
            })))
        }
    }
}

/// Unresolved `"warning"` feedback items for `asset_id` (accepting either a bare
/// asset ID or an exact `asset:<id>@<rev>` handle), ordered oldest-first so Tray 3
/// (`chosen_pages`) can attach enduring active warning tags inline on every read.
pub fn active_warnings(db: &Connection, asset_id: &str) -> Result<Vec<Value>> {
    let target_id = extract_asset_id(asset_id);
    if target_id.is_empty() {
        return Ok(Vec::new());
    }
    let like_pattern = format!("asset:{}@%", escape_like_literal(target_id));
    let rows: Vec<(i64, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT v.created, v.digest
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'asset_feedback'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND (
                 json_extract(CAST(o.bytes AS TEXT), '$.asset_id') = ?1
                 OR json_extract(CAST(o.bytes AS TEXT), '$.asset') LIKE ?2 ESCAPE '\\'
               )
             ORDER BY v.rowid ASC",
        )?;
        let collected = stmt
            .query_map(params![target_id, like_pattern], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        collected
    };
    let mut warnings: Vec<(i64, Value)> = Vec::new();
    let mut resolved = BTreeSet::<String>::new();
    for (created, digest) in rows {
        let report: Value = store::object(db, &digest)?;
        let report_asset_id = report["asset_id"]
            .as_str()
            .or_else(|| report["asset"].as_str().map(extract_asset_id));
        if report_asset_id != Some(target_id) {
            continue;
        }
        match report["kind"].as_str().unwrap_or("note") {
            "warning" => warnings.push((created, report)),
            "resolved" => {
                if let Some(target_ref) = report["reply_to"].as_str() {
                    resolved.insert(target_ref.to_owned());
                }
            }
            _ => {}
        }
    }
    let mut active = Vec::new();
    for (created, report) in warnings {
        let Some(reference) = report["reference"].as_str() else {
            continue;
        };
        if resolved.contains(reference) {
            continue;
        }
        active.push(json!({
            "reference": reference,
            "asset": report["asset"],
            "asset_id": target_id,
            "kind": "warning",
            "author": report["author"],
            "author_kind": report["author_kind"],
            "work": report["work"],
            "text": report["text"],
            "evidence": report["evidence"],
            "experience": report["experience"],
            "created": created,
        }));
    }
    Ok(active)
}

const MAX_LINEAGE_DEPTH: usize = 16;

fn adapted_from_raw(body: &Value) -> Option<&str> {
    body["pegboard"]["adapted_from"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body["pegboard_lineage"]["adapted_from"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

fn resolve_asset_record(db: &Connection, raw: &str) -> Option<store::Record> {
    if raw.starts_with("asset:") && raw.contains('@') {
        store::exact(db, raw)
            .ok()
            .filter(|r| r.reference.kind == "asset")
    } else if let Some(bare_id) = raw.strip_prefix("asset:") {
        store::head(db, "asset", bare_id).ok().flatten()
    } else {
        None
    }
}

/// Walk transitive `adapted_from` ancestors (up to depth 16, with cycle detection)
/// and return all active warnings from ancestor assets, deduplicated by warning reference.
pub fn ancestor_active_warnings(db: &Connection, asset_ref_or_id: &str) -> Result<Vec<Value>> {
    let start_record = if asset_ref_or_id.starts_with("asset:") {
        resolve_asset_record(db, asset_ref_or_id)
    } else {
        store::head(db, "asset", extract_asset_id(asset_ref_or_id))
            .ok()
            .flatten()
    };
    let Some(start) = start_record else {
        return Ok(Vec::new());
    };
    ancestor_active_warnings_for_body(db, Some(&start.reference.id), &start.body)
}

pub(crate) fn ancestor_active_warnings_for_body(
    db: &Connection,
    self_asset_id: Option<&str>,
    body: &Value,
) -> Result<Vec<Value>> {
    let mut visited = BTreeSet::<String>::new();
    if let Some(id) = self_asset_id.filter(|s| !s.is_empty()) {
        visited.insert(id.to_owned());
    }
    let mut seen_warning_refs = BTreeSet::<String>::new();
    let mut all_warnings = Vec::new();
    let mut current_raw = adapted_from_raw(body).map(str::to_owned);
    let mut depth = 0usize;
    while let Some(raw) = current_raw {
        if depth >= MAX_LINEAGE_DEPTH {
            break;
        }
        depth += 1;
        let Some(record) = resolve_asset_record(db, &raw) else {
            break;
        };
        if !visited.insert(record.reference.id.clone()) {
            break;
        }
        for mut w in active_warnings(db, &record.reference.id)? {
            let dedup_key = w["reference"].as_str().unwrap_or("").to_owned();
            if dedup_key.is_empty() || seen_warning_refs.insert(dedup_key) {
                w["ancestor_depth"] = json!(depth);
                w["ancestor_reference"] = json!(record.reference.handle());
                all_warnings.push(w);
            }
        }
        current_raw = adapted_from_raw(&record.body).map(str::to_owned);
    }
    Ok(all_warnings)
}

pub fn history(db: &Connection, query: &History) -> Result<Value> {
    let source = asset(db, &query.reference)?;
    if query.page_size == 0 {
        return Err(failure("Use a positive page size"));
    }
    let total = db.query_row(
        &format!("SELECT COUNT(*) {REPORTS}{ASSET}"),
        [&query.reference],
        |r| r.get::<_, i64>(0),
    )?;
    let mut statement = db.prepare(&format!(
        "SELECT v.created,v.digest,strftime('%Y-%m-%d %H:%M UTC',v.created,'unixepoch') {REPORTS}{ASSET} ORDER BY v.rowid DESC LIMIT ?2 OFFSET ?3"
    ))?;
    let rows = statement.query_map(
        params![
            query.reference,
            i64::try_from(query.page_size).unwrap_or(i64::MAX),
            i64::try_from(query.offset).unwrap_or(i64::MAX)
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut reports = Vec::new();
    for row in rows {
        let (time, digest, utc) = row?;
        let report: Value = store::object(db, &digest)?;
        reports.push(json!({"time":time,"time_utc":utc,"report":report}));
    }
    let warnings = active_warnings(db, &source.reference.id)?;
    let ancestor_warnings =
        ancestor_active_warnings_for_body(db, Some(&source.reference.id), &source.body)?;
    let mut out = json!({"asset":source.reference.handle(),"path":source.body["path"],"content_author":source.body.get("last_content_author").or(source.body.get("owner")),
        "total":total,"offset":query.offset,"reports":reports,"active_warning_count":warnings.len(),"active_warnings":&warnings});
    if !ancestor_warnings.is_empty() {
        out["ancestor_active_warnings"] = json!(ancestor_warnings);
    }
    Ok(out)
}

/// A report can refer to the decision that authored the content, wrote an exact
/// revision, delivered that revision, or published the report being answered.
pub(super) fn responses(db: &Connection, actor: &str, call: &str) -> Result<Vec<Value>> {
    let sql=format!("WITH answered AS (SELECT 'asset_feedback:'||id||'@'||revision AS handle FROM versions
        WHERE kind='asset_feedback' AND invocation=?2), delivered AS (SELECT part.value AS handle FROM versions d
        JOIN objects b ON b.digest=d.digest JOIN json_each(CAST(b.bytes AS TEXT),'$.artifacts') part
        WHERE d.kind='delivery' AND d.invocation=?2)
        SELECT v.digest,json_extract(CAST(o.bytes AS TEXT),'$.reply_to') IN (SELECT handle FROM answered) {REPORTS}
        AND json_extract(CAST(o.bytes AS TEXT),'$.recipient_kind')='persona' AND json_extract(CAST(o.bytes AS TEXT),'$.recipient')=?1
        AND (json_extract(CAST(o.bytes AS TEXT),'$.author_kind')='operator' OR json_extract(CAST(o.bytes AS TEXT),'$.author')<>?1)
        AND (json_extract(CAST(o.bytes AS TEXT),'$.content_decision')=?2 OR json_extract(CAST(o.bytes AS TEXT),'$.revision_decision')=?2
        OR json_extract(CAST(o.bytes AS TEXT),'$.asset') IN (SELECT handle FROM delivered)
        OR json_extract(CAST(o.bytes AS TEXT),'$.reply_to') IN (SELECT handle FROM answered)) ORDER BY v.rowid");
    let mut statement = db.prepare(&sql)?;
    let rows = statement.query_map([actor, call], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<bool>>(1)?.unwrap_or(false),
        ))
    })?;
    let mut replies = Vec::new();
    for row in rows {
        let (digest, answered) = row?;
        let r: Value = store::object(db, &digest)?;
        replies.push(json!({"experience":r["experience"],"sequence":r["sequence"],"author":r["author"],
            "author_kind":r["author_kind"],"kind":"asset_feedback","relation":if answered{"feedback_reply"}else{"asset_feedback"},
            "target":if answered{&r["reply_to"]}else{&r["asset"]},"report":r["reference"],"work":r["work"]}));
    }
    Ok(replies)
}
