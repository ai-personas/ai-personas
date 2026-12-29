//! Explicit catalogue and in-document discovery. Search returns versioned
//! pointers. The caller decides whether to bring their bodies into context.
mod folders;
pub use folders::{folder, FolderQuery};

use super::{failure, store, Result};
use clap::Args;
use regex::RegexBuilder;
use rusqlite::{params, Connection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const MAX_LINEAGE_DEPTH: usize = 16;
const REGEX_SIZE_LIMIT: usize = 1 << 20;

fn page_size() -> usize {
    20
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// Literal text (case-insensitive), or a regular expression with --regex.
    #[arg(default_value = "")]
    #[serde(default)]
    pub query: String,
    /// Limit matches to revisions with the same retained bytes as this exact asset or object.
    #[arg(long)]
    #[serde(default)]
    pub same_content: Option<String>,
    #[arg(long)]
    #[serde(default)]
    pub regex: bool,
    /// Include retained earlier paths, cues and qualifications. Each hit is an exact revision.
    #[arg(long)]
    #[serde(default)]
    pub history: bool,
    /// Only revisions recorded by this persona, including metadata-only edits.
    #[arg(long)]
    #[serde(default)]
    pub author: Option<String>,
    /// Only revisions recorded in this activity.
    #[arg(long)]
    #[serde(default)]
    pub work: Option<String>,
    /// Limit matches to shared assets tagged with Community Pegboard metadata.
    #[arg(long)]
    #[serde(default)]
    pub pegboard_only: bool,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long, default_value_t = 20)]
    #[serde(default = "page_size")]
    pub page_size: usize,
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindText {
    /// An exact asset revision or immutable object containing UTF-8 text.
    pub reference: String,
    /// Literal string or regular expression to locate.
    pub query: String,
    #[arg(long)]
    #[serde(default)]
    pub regex: bool,
    /// Literal matching ignores case by default. Regex uses its own case flags.
    #[arg(long)]
    #[serde(default)]
    pub case_sensitive: bool,
    /// Return the selected source lines in this result, with overlapping text supplied once.
    #[arg(long)]
    #[serde(default)]
    pub excerpts: bool,
    /// Include this many whole lines before or after a match in its selectable range.
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub before: usize,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub after: usize,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long, default_value_t = 20)]
    #[serde(default = "page_size")]
    pub page_size: usize,
}

pub(super) fn classify_ending(
    db: &Connection,
    body: &Value,
    bytes_available: bool,
) -> &'static str {
    let tombstoned = body["blob"]
        .as_str()
        .filter(|s| !s.is_empty())
        .is_some_and(|blob| store::is_explicitly_deleted(db, blob).unwrap_or(false));
    let explicitly_deleted = tombstoned
        || body["deleted"].as_bool() == Some(true)
        || body["ending"].as_str() == Some("explicitly_deleted")
        || !body["deleted_by"].is_null()
        || !body["deleted_at"].is_null();
    if explicitly_deleted {
        "explicitly_deleted"
    } else if !bytes_available {
        "accidental_source_loss"
    } else if body["retired"].as_bool() == Some(true) {
        "retired"
    } else {
        "active"
    }
}

fn blob_exists(db: &Connection, body: &Value) -> Result<bool> {
    let Some(blob) = body["blob"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
        [blob],
        |r| r.get(0),
    )?)
}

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

fn resolve_asset_ref(db: &Connection, raw: &str) -> Option<store::Record> {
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

fn collect_non_empty_strings(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_non_empty_strings(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_non_empty_strings(v, out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn join_non_empty_strings(val: &Value) -> String {
    let mut parts = Vec::new();
    collect_non_empty_strings(val, &mut parts);
    parts.join(" ")
}

fn build_pegboard_search_text(body: &Value, ancestor: Option<&Value>) -> String {
    let mut parts = Vec::new();
    if body["pegboard"].is_object() {
        collect_non_empty_strings(&body["pegboard"], &mut parts);
    }
    if body["pegboard_lineage"].is_object() {
        collect_non_empty_strings(&body["pegboard_lineage"], &mut parts);
    }
    if let Some(anc) = ancestor {
        let mut push_str = |v: Option<&str>| {
            if let Some(s) = v.map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(s.to_owned());
            }
        };
        if let Some(chain) = anc["lineage"].as_array() {
            for node in chain {
                push_str(node["reference"].as_str());
                push_str(node["id"].as_str());
                push_str(node["path"].as_str());
                push_str(node["title"].as_str());
            }
        } else {
            push_str(anc["reference"].as_str());
            push_str(anc["id"].as_str());
            push_str(anc["path"].as_str());
            push_str(anc["title"].as_str());
        }
    }
    parts.join(" ")
}

pub(super) fn resolve_adapted_from(db: &Connection, body: &Value) -> Result<Option<Value>> {
    resolve_adapted_from_for(db, None, body)
}

fn resolve_adapted_from_for(
    db: &Connection,
    self_asset_id: Option<&str>,
    body: &Value,
) -> Result<Option<Value>> {
    let Some(first_raw) = adapted_from_raw(body).map(str::to_owned) else {
        return Ok(None);
    };
    let mut visited = BTreeSet::<String>::new();
    if let Some(id) = self_asset_id.filter(|s| !s.is_empty()) {
        visited.insert(id.to_owned());
    }
    let mut lineage = Vec::<Value>::new();
    let mut cycle_detected = false;
    let mut depth_limit_reached = false;
    let mut current_raw = Some(first_raw.clone());
    let mut depth = 0usize;

    while let Some(raw) = current_raw {
        if depth >= MAX_LINEAGE_DEPTH {
            depth_limit_reached = true;
            break;
        }
        depth += 1;
        let Some(record) = resolve_asset_ref(db, &raw) else {
            lineage.push(json!({
                "depth": depth,
                "reference": raw,
                "resolved": false,
            }));
            break;
        };
        let ancestor_id = record.reference.id.clone();
        if !visited.insert(ancestor_id.clone()) {
            cycle_detected = true;
            break;
        }
        let ancestor_author = record.body["last_content_author"].as_str();
        let ancestor_bytes_available = blob_exists(db, &record.body)?;
        let ancestor_ending = classify_ending(db, &record.body, ancestor_bytes_available);
        let ancestor_title = record.body["pegboard"]["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut node = json!({
            "depth": depth,
            "id": ancestor_id,
            "reference": record.reference.handle(),
            "resolved": true,
            "path": record.body["path"],
            "owner": record.body["owner"],
            "created_by": record.body["created_by"],
            "author": ancestor_author,
            "ending": ancestor_ending,
            "bytes_available": ancestor_bytes_available,
        });
        if let Some(title) = ancestor_title {
            node["title"] = json!(title);
        }
        lineage.push(node);
        current_raw = adapted_from_raw(&record.body).map(str::to_owned);
    }

    let ancestor_warnings =
        crate::neural::asset_feedback::ancestor_active_warnings_for_body(db, self_asset_id, body)?;

    let mut info = match lineage.first() {
        Some(first) if first["resolved"] == true => {
            let mut obj = json!({
                "id": first["id"],
                "reference": first["reference"],
                "resolved": true,
                "path": first["path"],
                "owner": first["owner"],
                "created_by": first["created_by"],
                "author": first["author"],
                "ending": first["ending"],
                "bytes_available": first["bytes_available"],
            });
            if let Some(title) = first.get("title") {
                obj["title"] = title.clone();
            }
            obj
        }
        _ => json!({
            "reference": first_raw,
            "resolved": false,
        }),
    };
    if lineage.len() > 1 || cycle_detected || depth_limit_reached {
        info["lineage"] = json!(lineage);
    }
    if cycle_detected {
        info["cycle_detected"] = json!(true);
    }
    if depth_limit_reached {
        info["depth_limit_reached"] = json!(true);
    }
    if !ancestor_warnings.is_empty() {
        info["active_warnings"] = json!(ancestor_warnings);
    }
    Ok(Some(info))
}

pub fn catalog(db: &Connection, lookup: &Catalog) -> Result<Value> {
    catalog_for(db, None, lookup)
}

pub fn catalog_for(db: &Connection, actor: Option<&str>, lookup: &Catalog) -> Result<Value> {
    if lookup.page_size == 0 {
        return Err(failure("Use a positive page size"));
    }
    let re = lookup
        .regex
        .then(|| {
            RegexBuilder::new(&lookup.query)
                .size_limit(REGEX_SIZE_LIMIT)
                .build()
        })
        .transpose()?;
    let literal = lookup.query.to_lowercase();
    let literal_tokens: Vec<&str> = if re.is_none() {
        literal.split_whitespace().collect()
    } else {
        Vec::new()
    };
    let matches = |s: &str| {
        re.as_ref()
            .map_or_else(|| s.to_lowercase().contains(&literal), |r| r.is_match(s))
    };
    let matches_combined = |s: &str| {
        if let Some(r) = re.as_ref() {
            return r.is_match(s);
        }
        let lower = s.to_lowercase();
        lower.contains(&literal)
            || (literal_tokens.len() > 1
                && literal_tokens.iter().all(|token| lower.contains(token)))
    };
    let matching_blob = lookup
        .same_content
        .as_deref()
        .map(|reference| -> Result<String> {
            if reference.starts_with("object:") || actor.is_some() {
                return Ok(super::context::byte_resource_for(db, actor, reference)?.digest);
            }
            let asset = store::exact(db, reference)?;
            if asset.reference.kind != "asset" || asset.reference.handle() != reference {
                return Err(failure(
                    "Choose an exact asset revision or immutable object",
                ));
            }
            asset.body["blob"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| failure("Missing asset content"))
        })
        .transpose()?;
    let mut query = db.prepare(
        "SELECT v.id,v.revision,v.digest,h.revision,h.digest,i.actor,i.work
        FROM versions v JOIN heads h ON h.kind=v.kind AND h.id=v.id
        JOIN objects o ON o.digest=v.digest LEFT JOIN invocations i ON i.id=v.invocation
        WHERE v.kind='asset' AND (?1 OR v.revision=h.revision)
        AND (?2 IS NULL OR i.actor=?2) AND (?3 IS NULL OR i.work=?3)
        AND (?4 IS NULL OR (json_valid(CAST(o.bytes AS TEXT)) AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.blob') END=?4))
        ORDER BY CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.path') END,v.id,v.revision DESC",
    )?;
    let mut rows = query.query(params![
        lookup.history,
        lookup.author,
        lookup.work,
        matching_blob
    ])?;
    let (mut scanned, mut total) = (0usize, 0usize);
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let (id, rev, digest, current, head_digest): (String, i64, String, i64, String) = (
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        );
        let body: Value = store::object(db, &digest)?;
        let author: Option<String> = row.get(5)?;
        let work: Option<String> = row.get(6)?;
        let has_pegboard = body["pegboard"].is_object();
        if lookup.pegboard_only && !has_pegboard {
            continue;
        }
        scanned += 1;
        let path = body["path"].as_str().unwrap_or("");
        let owner = body["owner"].as_str().unwrap_or("");
        let kind = body["resource"]["kind"].as_str().unwrap_or("");
        let cues = join_non_empty_strings(&body["cues"]);
        let qualifications = join_non_empty_strings(&body["qualifications"]);
        let has_lineage = has_pegboard || body["pegboard_lineage"].is_object();
        let resolved_ancestor = if has_lineage {
            resolve_adapted_from_for(db, Some(&id), &body)?
        } else {
            None
        };
        let pegboard_text = if has_lineage {
            build_pegboard_search_text(&body, resolved_ancestor.as_ref())
        } else {
            String::new()
        };
        let mut fields = Vec::new();
        for (name, value) in [
            ("path", path),
            ("owner", owner),
            ("kind", kind),
            ("cues", &cues),
            ("qualifications", &qualifications),
        ] {
            if matches(value) {
                fields.push(name);
            }
        }
        if (has_lineage && !pegboard_text.is_empty() && matches(&pegboard_text))
            || (has_pegboard && lookup.query.is_empty())
        {
            fields.push("pegboard");
        }
        if fields.is_empty() {
            let combined = if !pegboard_text.is_empty() {
                format!("{path} {owner} {kind} {cues} {qualifications} {pegboard_text}")
            } else {
                format!("{path} {owner} {kind} {cues} {qualifications}")
            };
            if !matches_combined(&combined) {
                continue;
            }
            fields.push("combined_metadata");
        }
        if total >= lookup.offset && items.len() < lookup.page_size {
            let head: Value = if rev == current {
                body.clone()
            } else {
                store::object(db, &head_digest)?
            };
            let bytes_available = blob_exists(db, &body)?;
            let ending = classify_ending(db, &body, bytes_available);
            let current_ending = if rev == current {
                ending
            } else {
                let head_bytes_available = blob_exists(db, &head)?;
                classify_ending(db, &head, head_bytes_available)
            };
            let mut item = json!({"reference":format!("asset:{id}@{rev}"),"path":path,"owner":owner,"kind":body["resource"]["kind"],
                "created_by":body["created_by"],"revision_author":author,"revision_work":work,"cues":body["cues"],"retired":body["retired"],
                "bytes_available":bytes_available,"ending":ending,"current_ending":current_ending,
                "qualification_count":body["qualifications"].as_array().map(Vec::len),"source_count":body["resource"]["sources"].as_array().map(Vec::len),
                "matched_fields":fields,"current_reference":format!("asset:{id}@{current}"),"current_path":head["path"],"currently_retired":head["retired"]});
            let warnings = crate::neural::asset_feedback::active_warnings(db, &id)?;
            if !warnings.is_empty() {
                item["active_warnings"] = json!(warnings);
            }
            if has_pegboard {
                item["pegboard"] = body["pegboard"].clone();
            }
            if let Some(ancestor) = resolved_ancestor {
                if let Some(ancestor_warnings) = ancestor.get("active_warnings").cloned() {
                    item["ancestor_active_warnings"] = ancestor_warnings;
                }
                item["adapted_from_credit"] = ancestor;
            }
            items.push(item);
        }
        total += 1;
    }
    let next = lookup.offset.saturating_add(items.len());
    Ok(
        json!({"scope":if lookup.history{"all retained matching revisions"}else{"current asset revisions"},
        "author":lookup.author,"work":lookup.work,"same_content":lookup.same_content,"pegboard_only":lookup.pegboard_only,
        "surface":["path","owner","kind","cues","qualifications","pegboard"],
        "scanned_revisions":scanned,"total":total,"offset":lookup.offset,"page_size":lookup.page_size,
        "next_offset":(next<total).then_some(next),"items":items,"body_supplied":false}),
    )
}

/// Metadata about other registrations of the bytes just read. Equal content alone
/// establishes neither a preferred name nor the applicability of a peer's qualification.
pub(super) fn other_registrations(db: &Connection, blob: &str, id: &str) -> Result<Option<Value>> {
    let mut statement = db.prepare(
        "SELECT h.id,h.revision,o.bytes FROM heads h JOIN objects o ON o.digest=h.digest
        WHERE h.kind='asset' AND h.id<>?1
          AND json_valid(CAST(o.bytes AS TEXT))
          AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.blob') END=?2
        ORDER BY h.id",
    )?;
    let mut rows = statement.query(params![id, blob])?;
    let mut count = 0;
    let mut registration = None;
    while let Some(row) = rows.next()? {
        count += 1;
        if count == 1 {
            let bytes: Vec<u8> = row.get(2)?;
            let body: Value = serde_json::from_slice(&bytes)?;
            let id: String = row.get(0)?;
            let revision: i64 = row.get(1)?;
            registration = Some(
                json!({"reference":format!("asset:{id}@{revision}"),"path":body["path"],
                "owner":body["owner"],"retired":body["retired"],"qualifications":body["qualifications"]}),
            );
        } else {
            registration = None;
        }
    }
    Ok((count>0).then(||json!({"other_current_registrations":count,"single_registration":registration,
        "catalog_lookup":{"same_content":format!("object:{blob}"),"history":true},
        "meaning":"The bytes match. Each registration retains its own name, history and qualifications."})))
}

/// Search within the same byte-read scope as an exact read. `None` is operator inspection.
pub fn find(db: &Connection, actor: Option<&str>, search: &FindText) -> Result<Value> {
    if search.query.is_empty() || search.page_size == 0 {
        return Err(failure("Provide search text and a positive page size"));
    }
    let regex = if search.regex {
        RegexBuilder::new(&search.query)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()?
    } else {
        RegexBuilder::new(&regex::escape(&search.query))
            .case_insensitive(!search.case_sensitive)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()?
    };
    let super::context::ByteResource { digest: blob, asset, bytes } =
        super::context::byte_resource_for(db, actor, &search.reference)?;
    let metadata = asset.as_ref().map(|a| json!({"path":a["path"],"qualifications":a["qualifications"],"retired":a["retired"]}));
    let mut report = json!({"reference":search.reference,"blob":format!("object:{blob}"),"source_bytes":bytes.len(),
        "bytes_available":true,"metadata":metadata,"body_supplied":false,"offset":search.offset,"page_size":search.page_size});
    if search.reference.starts_with("asset:") {
        let warnings = crate::neural::asset_feedback::active_warnings(db, &search.reference)?;
        if !warnings.is_empty() {
            report["active_warnings"] = json!(warnings);
        }
    }
    if let Some(ref a) = asset {
        report["ending"] = json!(classify_ending(db, a, true));
        if let Some(ancestor) = resolve_adapted_from(db, a)? {
            if let Some(ancestor_warnings) = ancestor.get("active_warnings").cloned() {
                report["ancestor_active_warnings"] = ancestor_warnings;
            }
            report["adapted_from_credit"] = ancestor;
        }
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) if !text.contains('\0') => text,
        _ => {
            report["searchable"] = json!(false);
            report["reason"] = json!("The retained bytes are binary or invalid UTF-8");
            return Ok(report);
        }
    };
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
    let line_at = |at: usize| starts.partition_point(|start| *start <= at) - 1;
    let mut items = Vec::new();
    let mut total = 0usize;
    let mut excerpts: Vec<(usize, usize)> = Vec::new();
    for hit in regex.find_iter(text) {
        if total >= search.offset && items.len() < search.page_size {
            let first = line_at(hit.start());
            let last = line_at(hit.end().saturating_sub(1).max(hit.start()));
            let start = starts[first.saturating_sub(search.before)];
            let end = starts
                .get(last.saturating_add(search.after).saturating_add(1))
                .copied()
                .unwrap_or(bytes.len());
            let mut item = json!({"match_bytes":[hit.start(),hit.end()],"match_lines":[first+1,last+1],
                "selection":{"reference":search.reference,"start":start,"end":end}});
            if search.excerpts {
                // Matches and their fixed line windows arrive in source order.
                if let Some((_, prior_end)) = excerpts
                    .last_mut()
                    .filter(|(_, prior_end)| start <= *prior_end)
                {
                    *prior_end = (*prior_end).max(end);
                } else {
                    excerpts.push((start, end));
                }
                item["excerpt_index"] = json!(excerpts.len() - 1);
            }
            items.push(item);
        }
        total += 1;
    }
    let next = search.offset.saturating_add(items.len());
    report["searchable"] = json!(true);
    report["scanned_text_bytes"] = json!(bytes.len());
    report["total"] = json!(total);
    report["next_offset"] = json!((next < total).then_some(next));
    if search.excerpts {
        report["body_supplied"] = json!(!excerpts.is_empty());
        report["returned_text_bytes"] = json!(excerpts
            .iter()
            .map(|(start, end)| end - start)
            .sum::<usize>());
        report["supplied_excerpts"] = json!(excerpts.into_iter().map(|(start, end)| json!({
            "reference": search.reference, "range":[start,end], "bytes": bytes.len(), "text": &text[start..end]
        })).collect::<Vec<_>>());
    }
    report["items"] = json!(items);
    Ok(report)
}
