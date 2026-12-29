//! Explicit, activity-local working sources. Only an accepted open operation
//! reads the host. Later requests use the selected edition's immutable bytes.
use super::{hash_file_streaming, read_file, read_file_capped, stat_regular_file};
use crate::neural::{context, failure, store, Result};
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, VecDeque},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub(crate) const MAX_OPEN_FILES: usize = 16;
pub(crate) const MAX_TOTAL_OPEN_BYTES: usize = 256 * 1024;
pub const MAX_SINGLE_UNRANGED_INLINE_OPEN_FILE_BYTES: usize = 24 * 1024;
pub const INLINE_OPEN_SUPPLY_BUDGET_FRONTIER: usize = 48 * 1024;
pub const INLINE_OPEN_SUPPLY_BUDGET_CONSTRAINED: usize = 16 * 1024;

pub(crate) struct OpenFilesSupply {
    pub summary: Value,
    pub stale_entries: Vec<Value>,
    pub stale_paths: BTreeSet<String>,
    pub supplied_open_bytes: usize,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Open {
    /// Replace your open text sources for this activity. [] closes all.
    pub paths: Vec<Source>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum Source {
    File(String),
    /// An exact UTF-8 byte range, end exclusive.
    Range {
        path: String,
        start: usize,
        end: usize,
    },
}

impl Source {
    fn parts(&self) -> (&str, Option<(usize, usize)>) {
        match self {
            Self::File(path) => (path, None),
            Self::Range { path, start, end } => (path, Some((*start, *end))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenedFile {
    pub path: String,
    pub reference: String,
    #[serde(default)]
    pub sha256: String,
    pub bytes: usize,
    pub start: usize,
    pub end: usize,
    pub ranged: bool,
}

fn is_not_found_error(err: &crate::neural::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == ErrorKind::NotFound)
}

fn normalize_lookup_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest.to_owned();
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest.to_owned();
        } else {
            break;
        }
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn is_skipped_diagnostic_entry(name: &str, is_dir: bool) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if is_dir && matches!(lower.as_str(), "target" | "node_modules" | "__pycache__") {
        return true;
    }
    crate::secret_hygiene::is_sensitive_workspace_filename(name)
        || lower.starts_with(".env")
        || lower.ends_with(".key")
        || lower.ends_with(".pem")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || matches!(lower.as_str(), "id_rsa" | "id_ed25519" | "id_ecdsa")
}

fn path_has_skipped_segment(path: &str) -> bool {
    let mut parts = path.split('/').filter(|p| !p.is_empty()).peekable();
    while let Some(part) = parts.next() {
        let is_dir = parts.peek().is_some();
        if is_skipped_diagnostic_entry(part, is_dir) {
            return true;
        }
    }
    false
}

pub(crate) fn find_active_studio_asset_by_path(
    db: &Connection,
    work: &str,
    path: &str,
) -> Result<Option<(String, String, String)>> {
    let norm_path = normalize_lookup_path(path);
    if norm_path.is_empty() {
        return Ok(None);
    }
    let mut stmt = db.prepare_cached(
        "SELECT h.id, h.revision,
                COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.path'), ''),
                COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.owner'), '')
         FROM heads h
         JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'asset'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
           AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.retired'), 0) = 0
           AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.deleted'), 0) = 0
           AND json_extract(CAST(o.bytes AS TEXT), '$.path') = ?2
         ORDER BY h.revision DESC, h.id ASC
         LIMIT 1",
    )?;
    let row = stmt
        .query_row(params![work, &norm_path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .optional()?;
    Ok(row.map(|(id, rev, body_path, owner)| (format!("asset:{id}@{rev}"), body_path, owner)))
}

fn find_active_studio_assets_by_basename(
    db: &Connection,
    work: &str,
    basename: &str,
    limit: usize,
) -> Result<Vec<(String, String, String)>> {
    if basename.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare_cached(
        "SELECT h.id, h.revision,
                COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.path'), ''),
                COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.owner'), '')
         FROM heads h
         JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'asset'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
           AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.retired'), 0) = 0
           AND COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.deleted'), 0) = 0
         ORDER BY json_extract(CAST(o.bytes AS TEXT), '$.path') ASC, h.id ASC
         LIMIT 200",
    )?;
    let rows = stmt.query_map(params![work], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut exact_ci = Vec::new();
    let mut fallback_ci = Vec::new();
    for row in rows.flatten() {
        let (id, rev, body_path, owner) = row;
        if body_path.is_empty() {
            continue;
        }
        let norm_body = normalize_lookup_path(&body_path);
        let Some(candidate_bn) = Path::new(&norm_body).file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if candidate_bn == basename {
            exact_ci.push((format!("asset:{id}@{rev}"), body_path, owner));
        } else if candidate_bn.eq_ignore_ascii_case(basename) {
            fallback_ci.push((format!("asset:{id}@{rev}"), body_path, owner));
        }
    }
    exact_ci.extend(fallback_ci);
    exact_ci.truncate(limit);
    Ok(exact_ci)
}

fn nearest_existing_parent_dir(directory: &Path, rel_path: &str) -> (String, PathBuf) {
    let mut current_abs = directory.to_path_buf();
    let mut current_rel = Vec::<String>::new();
    let parent = Path::new(rel_path).parent().unwrap_or(Path::new(""));
    for comp in parent.components() {
        match comp {
            Component::Normal(part) => {
                let Some(s) = part.to_str() else {
                    break;
                };
                if is_skipped_diagnostic_entry(s, true) {
                    break;
                }
                let candidate = current_abs.join(part);
                let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
                    break;
                };
                if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    break;
                }
                current_abs = candidate;
                current_rel.push(s.to_owned());
            }
            Component::CurDir => continue,
            _ => break,
        }
    }
    let rel_label = if current_rel.is_empty() {
        ".".to_owned()
    } else {
        current_rel.join("/")
    };
    (rel_label, current_abs)
}

fn list_immediate_dir_entries(abs_dir: &Path, rel_label: &str, max_entries: usize) -> Vec<String> {
    const MAX_SCAN_PER_DIR: usize = 256;
    let Ok(rd) = std::fs::read_dir(abs_dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in rd.take(MAX_SCAN_PER_DIR) {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::platform::is_reparse_or_symlink(&meta) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let is_dir = meta.is_dir();
        if is_skipped_diagnostic_entry(name_str, is_dir) {
            continue;
        }
        let display = if rel_label == "." {
            if is_dir {
                format!("{name_str}/")
            } else {
                name_str.to_owned()
            }
        } else if is_dir {
            format!("{rel_label}/{name_str}/")
        } else {
            format!("{rel_label}/{name_str}")
        };
        items.push(display);
    }
    items.sort();
    items.dedup();
    items.truncate(max_entries);
    items
}

fn shallow_disk_basename_matches(
    directory: &Path,
    exact_basenames: &BTreeSet<String>,
    lower_basenames: &BTreeSet<String>,
    max_matches: usize,
) -> Vec<String> {
    const MAX_DEPTH: usize = 3;
    const MAX_VISITED: usize = 250;
    if exact_basenames.is_empty() && lower_basenames.is_empty() {
        return Vec::new();
    }
    let Ok(root_meta) = std::fs::symlink_metadata(directory) else {
        return Vec::new();
    };
    if !root_meta.is_dir() {
        return Vec::new();
    }

    let mut queue = VecDeque::new();
    queue.push_back((directory.to_path_buf(), String::new(), 0usize));
    let mut visited = 0usize;
    let mut exact_matches = Vec::new();
    let mut ci_matches = Vec::new();

    while let Some((abs_dir, rel_prefix, depth)) = queue.pop_front() {
        if visited >= MAX_VISITED {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&abs_dir) else {
            continue;
        };
        let mut raw = Vec::new();
        for entry in rd {
            if visited >= MAX_VISITED {
                break;
            }
            let Ok(entry) = entry else { continue };
            visited += 1;
            raw.push((entry.file_name(), entry.path()));
        }
        raw.sort_by(|a, b| a.0.cmp(&b.0));

        for (file_name, entry_path) in raw {
            let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if crate::platform::is_reparse_or_symlink(&meta) {
                continue;
            }
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let is_dir = meta.is_dir();
            if is_skipped_diagnostic_entry(name_str, is_dir) {
                continue;
            }
            let rel_path = if rel_prefix.is_empty() {
                name_str.to_owned()
            } else {
                format!("{rel_prefix}/{name_str}")
            };
            if meta.is_file() {
                if exact_basenames.contains(name_str) {
                    exact_matches.push(rel_path);
                } else if lower_basenames.contains(&name_str.to_ascii_lowercase()) {
                    ci_matches.push(rel_path);
                }
            } else if is_dir && depth + 1 < MAX_DEPTH {
                queue.push_back((entry_path, rel_path, depth + 1));
            }
        }
    }

    let mut combined = Vec::new();
    for path in exact_matches.into_iter().chain(ci_matches) {
        if !combined.contains(&path) {
            combined.push(path);
            if combined.len() >= max_matches {
                break;
            }
        }
    }
    combined
}

pub(crate) fn suggest_missing_path_diagnostics(
    db: &Connection,
    work: &str,
    directory: &Path,
    missing_paths: &[String],
) -> Value {
    const MAX_SUGGESTED_DISK_PATHS: usize = 6;
    const MAX_PARENT_DIR_ENTRIES: usize = 12;
    const MAX_STUDIO_ASSETS: usize = 8;

    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let redact = |s: &str| crate::secret_hygiene::redact_text(s, &live).text;

    let mut norm_missing: Vec<(String, String)> = Vec::with_capacity(missing_paths.len());
    let mut missing_norm_set = BTreeSet::new();
    let mut exact_basenames = BTreeSet::new();
    let mut lower_basenames = BTreeSet::new();

    for raw in missing_paths {
        let stripped = Path::new(raw)
            .strip_prefix(directory)
            .unwrap_or(Path::new(raw));
        let norm = normalize_lookup_path(&stripped.to_string_lossy());
        if let Some(bn) = Path::new(&norm).file_name().and_then(|s| s.to_str()) {
            if !bn.is_empty() && !is_skipped_diagnostic_entry(bn, false) {
                exact_basenames.insert(bn.to_owned());
                lower_basenames.insert(bn.to_ascii_lowercase());
            }
        }
        missing_norm_set.insert(norm.clone());
        norm_missing.push((raw.clone(), norm));
    }

    // 1. Check virtual Studio library assets (exact match, plus basename fallback).
    let mut matching_studio_assets: Vec<Value> = Vec::new();
    let mut seen_asset_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut exact_asset_hits: Vec<(String, String, String)> = Vec::new();
    let mut fuzzy_asset_hits: Vec<(String, String, String)> = Vec::new();
    let mut unmatched_missing_count = 0usize;

    for (raw, norm) in &norm_missing {
        if let Ok(Some((reference, asset_path, owner))) =
            find_active_studio_asset_by_path(db, work, norm)
        {
            let req_clean = redact(raw);
            let asset_path_clean = redact(&asset_path);
            let owner_clean = redact(&owner);
            let read_via = format!("asset.read({{\"reference\":\"{reference}\"}})");
            if seen_asset_pairs.insert((req_clean.clone(), reference.clone()))
                && matching_studio_assets.len() < MAX_STUDIO_ASSETS
            {
                matching_studio_assets.push(json!({
                    "requested_path": req_clean,
                    "asset_path": asset_path_clean,
                    "reference": reference,
                    "owner": owner_clean,
                    "read_via": read_via,
                }));
            }
            exact_asset_hits.push((req_clean, reference, owner_clean));
        } else {
            unmatched_missing_count += 1;
            if let Some(bn) = Path::new(norm).file_name().and_then(|s| s.to_str()) {
                if let Ok(matches) = find_active_studio_assets_by_basename(db, work, bn, 3) {
                    for (reference, asset_path, owner) in matches {
                        let req_clean = redact(raw);
                        let asset_path_clean = redact(&asset_path);
                        let owner_clean = redact(&owner);
                        let read_via = format!("asset.read({{\"reference\":\"{reference}\"}})");
                        if seen_asset_pairs.insert((req_clean.clone(), reference.clone()))
                            && matching_studio_assets.len() < MAX_STUDIO_ASSETS
                        {
                            matching_studio_assets.push(json!({
                                "requested_path": req_clean,
                                "asset_path": asset_path_clean,
                                "reference": reference,
                                "owner": owner_clean,
                                "read_via": read_via,
                            }));
                            fuzzy_asset_hits.push((asset_path_clean, reference, owner_clean));
                        }
                    }
                }
            }
        }
    }

    // 2. Bounded shallow disk walk for same-basename suggestions.
    let mut suggested_disk_paths: Vec<String> = Vec::new();
    for path in shallow_disk_basename_matches(
        directory,
        &exact_basenames,
        &lower_basenames,
        MAX_SUGGESTED_DISK_PATHS,
    ) {
        if !missing_norm_set.contains(&path) && !suggested_disk_paths.contains(&path) {
            suggested_disk_paths.push(path);
        }
    }

    // 3. Check tracked workspace_files for same-basename or prefix matches.
    if suggested_disk_paths.len() < MAX_SUGGESTED_DISK_PATHS {
        if let Ok(tracked) = store::list_workspace_files_for_work(db, work) {
            let mut tracked_basename = Vec::new();
            let mut tracked_prefix = Vec::new();
            for head in tracked {
                let norm_head = normalize_lookup_path(&head.path);
                if norm_head.is_empty()
                    || missing_norm_set.contains(&norm_head)
                    || path_has_skipped_segment(&norm_head)
                {
                    continue;
                }
                let head_bn = Path::new(&norm_head)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if exact_basenames.contains(head_bn)
                    || lower_basenames.contains(&head_bn.to_ascii_lowercase())
                {
                    tracked_basename.push(norm_head);
                    continue;
                }
                let prefix_hit = norm_missing.iter().any(|(_, miss)| {
                    if miss.is_empty() {
                        return false;
                    }
                    let parent_prefix = Path::new(miss)
                        .parent()
                        .and_then(|p| p.to_str())
                        .filter(|s| !s.is_empty());
                    norm_head.starts_with(&format!("{miss}/"))
                        || parent_prefix
                            .is_some_and(|pref| norm_head.starts_with(&format!("{pref}/")))
                });
                if prefix_hit {
                    tracked_prefix.push(norm_head);
                }
            }
            for candidate in tracked_basename.into_iter().chain(tracked_prefix) {
                if suggested_disk_paths.len() >= MAX_SUGGESTED_DISK_PATHS {
                    break;
                }
                if !suggested_disk_paths.contains(&candidate) {
                    suggested_disk_paths.push(candidate);
                }
            }
        }
    }

    // 4. List up to 12 immediate entries of the nearest existing parent directory.
    let mut parent_dir_entries: Vec<String> = Vec::new();
    let mut visited_parents: BTreeSet<String> = BTreeSet::new();
    for (_, norm) in &norm_missing {
        if parent_dir_entries.len() >= MAX_PARENT_DIR_ENTRIES {
            break;
        }
        let (rel_label, abs_parent) = nearest_existing_parent_dir(directory, norm);
        if visited_parents.insert(rel_label.clone()) {
            let mut entries = list_immediate_dir_entries(
                &abs_parent,
                &rel_label,
                MAX_PARENT_DIR_ENTRIES.saturating_sub(parent_dir_entries.len()),
            );
            if entries.is_empty() && rel_label != "." && visited_parents.insert(".".to_owned()) {
                entries = list_immediate_dir_entries(
                    directory,
                    ".",
                    MAX_PARENT_DIR_ENTRIES.saturating_sub(parent_dir_entries.len()),
                );
            }
            for entry in entries {
                if parent_dir_entries.len() >= MAX_PARENT_DIR_ENTRIES {
                    break;
                }
                if !parent_dir_entries.contains(&entry) {
                    parent_dir_entries.push(entry);
                }
            }
        }
    }

    let safe_missing: Vec<String> = missing_paths.iter().map(|p| redact(p)).collect();
    let safe_disk_paths: Vec<String> = suggested_disk_paths.iter().map(|p| redact(p)).collect();
    let safe_parent_entries: Vec<String> = parent_dir_entries.iter().map(|p| redact(p)).collect();

    // 5. Build concise, actionable diagnostic message.
    let mut parts: Vec<String> = Vec::new();
    for (req_path, reference, owner) in &exact_asset_hits {
        parts.push(format!(
            "\"{req_path}\" is not a host disk file — it is a virtual Studio library asset ({reference}, owner: {owner}) saved via asset.save. Read it with asset.read({{\"reference\":\"{reference}\"}}) or pin \"{reference}\" in next_context.references instead of workspace.open."
        ));
    }
    if unmatched_missing_count > 0 || exact_asset_hits.is_empty() {
        if !fuzzy_asset_hits.is_empty() {
            let rendered: Vec<String> = fuzzy_asset_hits
                .iter()
                .take(4)
                .map(|(ap, r, o)| format!("\"{ap}\" ({r}, owner: {o})"))
                .collect();
            parts.push(format!(
                "Similar virtual Studio library asset(s) exist: {} — read via asset.read.",
                rendered.join(", ")
            ));
        }
        if !safe_disk_paths.is_empty() {
            parts.push(format!(
                "Suggested disk path(s): {}.",
                safe_disk_paths.join(", ")
            ));
        }
        if !safe_parent_entries.is_empty() {
            parts.push(format!(
                "Nearby workspace entries: {}.",
                safe_parent_entries.join(", ")
            ));
        }
        parts.push(
            "Call workspace.list({\"directory\":\".\"}) to inspect host disk files before calling workspace.open."
                .to_owned(),
        );
    }

    let message = redact(&parts.join(" "));
    json!({
        "message": message,
        "missing_paths": safe_missing,
        "matching_studio_assets": matching_studio_assets,
        "suggested_disk_paths": safe_disk_paths,
        "parent_dir_entries": safe_parent_entries,
    })
}

pub(crate) fn capture(
    store: &mut store::Store,
    directory: &Path,
    work: &str,
    actor: &str,
    call: &str,
    operation: &str,
    input: Open,
) -> Result<Value> {
    let mut captured = std::collections::BTreeMap::new();
    let mut sources = Vec::new();
    let mut seen = BTreeSet::new();
    let mut running_open_bytes = 0usize;
    let mut missing_paths = Vec::new();
    let mut missing_seen = BTreeSet::new();
    for source in &input.paths {
        let (name, range) = source.parts();
        let ranged = range.is_some();
        let stripped = Path::new(name)
            .strip_prefix(directory)
            .unwrap_or(Path::new(name));
        let display_path = stripped
            .to_str()
            .and_then(|s| super::normalize_relative_path(s).ok())
            .unwrap_or_else(|| stripped.to_string_lossy().into_owned());
        if !missing_paths.is_empty() {
            if !captured.contains_key(&display_path)
                && !missing_seen.contains(&display_path)
                && matches!(probe_disk_file(directory, name), DiskProbeResult::NotFound)
            {
                missing_seen.insert(display_path.clone());
                missing_paths.push(display_path);
            }
            continue;
        }
        if let Some((start, end)) = range {
            if start > end {
                return Err(failure(format!(
                    "No UTF-8 byte range {start}..{end} in {name:?}; previous selection retained"
                )));
            }
        }
        if !captured.contains_key(&display_path) {
            // Check file metadata and byte/count caps BEFORE reading full file contents into RAM.
            let file_len = match stat_regular_file(directory, name) {
                Ok(len) => len,
                Err(e) if is_not_found_error(&e) => {
                    if missing_seen.insert(display_path.clone()) {
                        missing_paths.push(display_path);
                    }
                    continue;
                }
                Err(e) => {
                    return Err(failure(format!(
                        "Cannot open {name:?}: {e}; previous selection retained"
                    )));
                }
            };
            let selected_len = match range {
                Some((start, end)) => {
                    if (end as u64) > file_len {
                        return Err(failure(format!(
                            "No UTF-8 byte range {start}..{end} in {name:?}; previous selection retained"
                        )));
                    }
                    end.saturating_sub(start)
                }
                None => {
                    if file_len > MAX_TOTAL_OPEN_BYTES as u64 {
                        return Err(failure(format!(
                            "Selected workspace.open bytes ({file_len} B) exceed the {MAX_TOTAL_OPEN_BYTES} B cap; open fewer files or use explicit {{path, start, end}} UTF-8 byte ranges; previous selection retained"
                        )));
                    }
                    file_len as usize
                }
            };
            if sources.len() >= MAX_OPEN_FILES {
                return Err(failure(format!(
                    "Cannot open more than {MAX_OPEN_FILES} workspace sources; close unused files or pass fewer paths; previous selection retained"
                )));
            }
            let projected_total = running_open_bytes.saturating_add(selected_len);
            if projected_total > MAX_TOTAL_OPEN_BYTES {
                return Err(failure(format!(
                    "Selected workspace.open bytes ({projected_total} B) exceed the {MAX_TOTAL_OPEN_BYTES} B cap; open fewer files or use explicit {{path, start, end}} UTF-8 byte ranges; previous selection retained"
                )));
            }
            let read_res = if ranged {
                read_file(directory, name)
            } else {
                let remaining_cap = MAX_TOTAL_OPEN_BYTES.saturating_sub(running_open_bytes) as u64;
                read_file_capped(directory, name, remaining_cap)
            };
            match read_res {
                Ok((_, data)) => {
                    captured.insert(display_path.clone(), data);
                }
                Err(e) if is_not_found_error(&e) => {
                    if missing_seen.insert(display_path.clone()) {
                        missing_paths.push(display_path);
                    }
                    continue;
                }
                Err(e) => {
                    return Err(failure(format!(
                        "Cannot open {name:?}: {e}; previous selection retained"
                    )));
                }
            }
        }
        let data = &captured[&display_path];
        let (start, end) = range.unwrap_or((0, data.len()));
        let text = data
            .get(start..end)
            .and_then(|s| std::str::from_utf8(s).ok());
        if text.is_none() {
            return Err(failure(format!(
                "No UTF-8 byte range {start}..{end} in {name:?}; previous selection retained"
            )));
        }
        if seen.insert((display_path.clone(), start, end, ranged)) {
            if sources.len() >= MAX_OPEN_FILES {
                return Err(failure(format!(
                    "Cannot open {} workspace sources (max {MAX_OPEN_FILES}); close unused files or pass fewer paths; previous selection retained",
                    sources.len() + 1
                )));
            }
            let next_total = running_open_bytes.saturating_add(end.saturating_sub(start));
            if next_total > MAX_TOTAL_OPEN_BYTES {
                return Err(failure(format!(
                    "Selected workspace.open bytes ({next_total} B) exceed the {MAX_TOTAL_OPEN_BYTES} B cap; open fewer files or use explicit {{path, start, end}} UTF-8 byte ranges; previous selection retained"
                )));
            }
            running_open_bytes = next_total;
            sources.push((display_path, start, end, ranged));
        }
    }
    if !missing_paths.is_empty() {
        let diag = suggest_missing_path_diagnostics(&store.db, work, directory, &missing_paths);
        let live = crate::secret_hygiene::collect_live_secrets_for_db(&store.db, &[]);
        let paths_label = if missing_paths.len() == 1 {
            format!("{:?}", missing_paths[0])
        } else {
            format!("{missing_paths:?}")
        };
        let raw_msg = diag["message"]
            .as_str()
            .unwrap_or("No such file or directory");
        let raw_error = format!("Cannot open {paths_label}: {raw_msg}; previous selection retained");
        let safe_error = crate::secret_hygiene::redact_text(&raw_error, &live).text;
        return Ok(json!({
            "error": safe_error,
            "success": false,
            "automatic_retry": false,
            "missing_paths": diag["missing_paths"],
            "matching_studio_assets": diag["matching_studio_assets"],
            "suggested_disk_paths": diag["suggested_disk_paths"],
            "parent_dir_entries": diag["parent_dir_entries"],
        }));
    }
    if sources.len() > MAX_OPEN_FILES {
        return Err(failure(format!(
            "Cannot open {} workspace sources (max {MAX_OPEN_FILES}); close unused files or pass fewer paths; previous selection retained",
            sources.len()
        )));
    }
    let total_open_bytes: usize = sources
        .iter()
        .fold(0usize, |acc, (_, start, end, _)| {
            acc.saturating_add(end.saturating_sub(*start))
        });
    if total_open_bytes > MAX_TOTAL_OPEN_BYTES {
        return Err(failure(format!(
            "Selected workspace.open bytes ({total_open_bytes} B) exceed the {MAX_TOTAL_OPEN_BYTES} B cap; open fewer files or use explicit {{path, start, end}} UTF-8 byte ranges; previous selection retained"
        )));
    }
    store.transaction(|db| {
        let mut pre_existing_objects = BTreeSet::new();
        let mut objects = std::collections::BTreeMap::new();
        for (path, data) in &captured {
            let digest = crate::store::sha256_bytes(data);
            if object_exists_in_store(db, &format!("object:{digest}"))? {
                pre_existing_objects.insert(digest.clone());
            }
            store::put_prehashed_bytes(db, &digest, "application/octet-stream", data)?;
            objects.insert(path.clone(), digest);
        }
        let files = sources
            .iter()
            .map(|(path, start, end, ranged)| {
                let sha256 = objects[path].clone();
                OpenedFile {
                    path: path.clone(),
                    reference: format!("object:{sha256}"),
                    sha256,
                    bytes: captured[path].len(),
                    start: *start,
                    end: *end,
                    ranged: *ranged,
                }
            })
            .collect::<Vec<_>>();
        // Check the same view preparation will use (including protected
        // historical provider metadata) before replacing the last good set,
        // without re-reading up to 16 MiB into a throwaway serde_json::Value.
        let mut checked_digests = BTreeSet::new();
        for f in &files {
            let data = &captured[&f.path];
            if f.start == 0 && f.end == data.len() && context::image_media(data).is_some() {
                return Err(failure(
                    "Select a readable text resource; previous selection retained",
                ));
            }
            if !checked_digests.insert(f.sha256.as_str()) {
                continue;
            }
            let needs_scope_check = pre_existing_objects.contains(&f.sha256)
                || data.len() <= 4 * 1024 * 1024
                || is_digest_referenced_in_store(db, &f.sha256)?;
            if needs_scope_check
                && !context::read_for(db, Some(actor), &f.reference, Some(0), Some(0))?["text"]
                    .is_string()
            {
                return Err(failure(
                    "Select a readable text resource; previous selection retained",
                ));
            }
        }
        let key = format!("{work}/{actor}");
        let last = store::head(db, "project_view", &key)?.map_or(0, |r| r.reference.revision);
        let body = json!({"work":work,"actor":actor,"invocation":call,"operation":operation,
            "directory":directory,"files":files});
        let edition = store::write(db, "project_view", &key, last, &body, Some(call))?;
        Ok(json!({"view":edition.handle(),"files":files,"host_files_written":false}))
    })
}

enum DiskFreshness {
    Unchecked,
    Fresh,
    Modified { sha256: String, bytes: u64 },
    Deleted,
    Unreadable(String),
}

fn object_exists_in_store(db: &Connection, reference: &str) -> Result<bool> {
    let Some(digest) = reference.strip_prefix("object:") else {
        return Ok(true);
    };
    let mut stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
    Ok(stmt.exists([digest])?)
}

fn is_digest_referenced_in_store(db: &Connection, digest: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM object_provenance WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM events WHERE digest=?1)
             OR EXISTS(SELECT 1 FROM invocations WHERE snapshot=?1 OR response=?1 OR receipt=?1)
             OR EXISTS(SELECT 1 FROM deletion_tombstone WHERE digest=?1)",
    )?;
    Ok(stmt.query_row([digest], |r| r.get::<_, bool>(0))?)
}

fn selected_range_bytes(f: &OpenedFile) -> usize {
    if f.ranged {
        f.end.saturating_sub(f.start)
    } else if f.end > f.start {
        f.end - f.start
    } else {
        f.bytes
    }
}

fn base_stub(f: &OpenedFile, opened_sha256: &str, note: &str) -> Value {
    let mut stub = json!({
        "reference": f.reference,
        "content_object": f.reference,
        "bytes": f.bytes,
        "body_not_supplied": true,
        "opened_sha256": opened_sha256,
        "note": note,
    });
    if f.ranged {
        stub["selected_range"] = json!({"start": f.start, "end": f.end});
    }
    stub
}

fn missing_object_stub(db: &Connection, f: &OpenedFile, opened_sha256: &str) -> Result<Value> {
    let loss_kind = if store::is_explicitly_deleted(db, opened_sha256)? {
        "explicitly_deleted"
    } else {
        "accidental_source_loss"
    };
    let note = match loss_kind {
        "explicitly_deleted" => {
            "Retained source object was explicitly deleted from the store and cannot be reconstructed from its SHA-256 hash; call workspace.open to re-capture from disk or close this entry."
        }
        _ => {
            "Retained source object is missing from the store (accidental source loss; raw bytes cannot be reconstructed from its SHA-256 hash); call workspace.open to re-capture from disk or close this entry."
        }
    };
    let mut stub = base_stub(f, opened_sha256, note);
    stub["object_missing"] = json!(true);
    stub["source_loss_kind"] = json!(loss_kind);
    stub["bytes_reconstructible_from_hash"] = json!(false);
    Ok(stub)
}

fn read_error_stub(
    db: &Connection,
    f: &OpenedFile,
    opened_sha256: &str,
    err: &crate::neural::Error,
) -> Value {
    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let detail = crate::secret_hygiene::redact_text(&err.to_string(), &live).text;
    let mut stub = base_stub(
        f,
        opened_sha256,
        "Retained source object is present in the store, but reading it failed (not source loss); inspect the error or call workspace.open to reopen or close this entry.",
    );
    stub["object_missing"] = json!(false);
    stub["read_error"] = json!(true);
    stub["error"] = json!(detail);
    stub
}

fn open_bytes_cap_stub(
    f: &OpenedFile,
    opened_sha256: &str,
    selected_bytes: usize,
    inline_budget_bytes: usize,
    exceeded_single_file_cap: bool,
) -> Value {
    let read_via = if f.ranged {
        if selected_bytes > 16_384 {
            let chunk_end = f.start.saturating_add(16_384).min(f.end);
            format!(
                "asset.read({{\"reference\":\"{}\",\"start\":{},\"end\":{}}}) or asset.find({{\"reference\":\"{}\",\"query\":\"...\"}})",
                f.reference, f.start, chunk_end, f.reference
            )
        } else {
            format!(
                "asset.read({{\"reference\":\"{}\",\"start\":{},\"end\":{}}})",
                f.reference, f.start, f.end
            )
        }
    } else if selected_bytes > 16_384 {
        format!(
            "asset.read({{\"reference\":\"{}\",\"start\":0,\"end\":16384}}) or asset.find({{\"reference\":\"{}\",\"query\":\"...\"}})",
            f.reference, f.reference
        )
    } else {
        format!("asset.read(\"{}\")", f.reference)
    };
    let reason = if exceeded_single_file_cap {
        format!(
            "unranged open file ({selected_bytes} B) exceeds the {MAX_SINGLE_UNRANGED_INLINE_OPEN_FILE_BYTES} B single-file inline supply cap"
        )
    } else {
        format!(
            "this project_view exceeds the {inline_budget_bytes} B inline open-files supply budget"
        )
    };
    let note = format!(
        "Open workspace file body ({selected_bytes} B) omitted because {reason}; read on demand via {read_via} or reopen a focused byte range with workspace.open."
    );
    let mut stub = base_stub(f, opened_sha256, &note);
    stub["omitted_due_to_open_bytes_cap"] = json!(true);
    stub["selected_bytes"] = json!(selected_bytes);
    stub["open_bytes_cap"] = json!(inline_budget_bytes);
    if exceeded_single_file_cap {
        stub["single_unranged_inline_cap"] = json!(MAX_SINGLE_UNRANGED_INLINE_OPEN_FILE_BYTES);
    }
    stub["read_via"] = json!(read_via);
    stub
}

fn stale_entry_json(
    f: &OpenedFile,
    edition: &str,
    opened_sha256: &str,
    freshness: &DiskFreshness,
) -> Option<Value> {
    let mut entry = match freshness {
        DiskFreshness::Fresh | DiskFreshness::Unchecked => return None,
        DiskFreshness::Deleted => json!({
            "workspace_path": f.path,
            "reference": f.reference,
            "opened_from": edition,
            "opened_sha256": opened_sha256,
            "bytes": f.bytes,
            "status": "deleted",
            "stale_on_disk": true,
            "deleted_on_disk": true,
            "current_disk_sha256": Value::Null,
            "current_disk_bytes": Value::Null,
            "note": "File was deleted on disk since you opened it; call workspace.open with an updated paths list (or paths: []) to close this entry.",
        }),
        DiskFreshness::Modified { sha256, bytes } => json!({
            "workspace_path": f.path,
            "reference": f.reference,
            "opened_from": edition,
            "opened_sha256": opened_sha256,
            "bytes": f.bytes,
            "status": "modified",
            "stale_on_disk": true,
            "deleted_on_disk": false,
            "current_disk_sha256": sha256,
            "current_disk_bytes": bytes,
            "note": "File changed on disk since you opened it; call workspace.open to inspect the current revision.",
        }),
        DiskFreshness::Unreadable(err_msg) => json!({
            "workspace_path": f.path,
            "reference": f.reference,
            "opened_from": edition,
            "opened_sha256": opened_sha256,
            "bytes": f.bytes,
            "status": "unreadable",
            "stale_on_disk": true,
            "deleted_on_disk": false,
            "current_disk_sha256": Value::Null,
            "current_disk_bytes": Value::Null,
            "disk_check_error": err_msg,
            "note": "File could not be verified on disk since you opened it; call workspace.open to reopen or close this entry.",
        }),
    };
    if f.ranged {
        entry["selected_range"] = json!({"start": f.start, "end": f.end});
    }
    Some(entry)
}

fn handle_resource_error(
    db: &Connection,
    f: &OpenedFile,
    opened_sha256: &str,
    err: crate::neural::Error,
    missing_object_count: &mut usize,
    read_error_count: &mut usize,
) -> Result<Value> {
    if !object_exists_in_store(db, &f.reference)? {
        *missing_object_count += 1;
        missing_object_stub(db, f, opened_sha256)
    } else {
        *read_error_count += 1;
        Ok(read_error_stub(db, f, opened_sha256, &err))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DiskProbeResult {
    Present { sha256: String, bytes: u64 },
    NotFound,
    Unreadable(String),
}

pub(crate) type DiskProbeCache =
    std::collections::BTreeMap<(std::path::PathBuf, String), DiskProbeResult>;

pub(crate) fn probe_disk_file(dir: &Path, path: &str) -> DiskProbeResult {
    match hash_file_streaming(dir, path) {
        Ok((sha256, bytes)) => DiskProbeResult::Present { sha256, bytes },
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            DiskProbeResult::NotFound
        }
        Err(err) => DiskProbeResult::Unreadable(err.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn supply_with_freshness_split_and_budget(
    db: &Connection,
    work: &str,
    actor: &str,
    working_dir: Option<&Path>,
    recovery: bool,
    selected: &mut Vec<Value>,
    disk_cache: &mut DiskProbeCache,
    allow_disk_io: bool,
    inline_budget_bytes: usize,
) -> Result<Option<OpenFilesSupply>> {
    let Some(view) = store::head(db, "project_view", &format!("{work}/{actor}"))? else {
        return Ok(None);
    };
    let edition = view.reference.handle();
    let files: Vec<OpenedFile> = serde_json::from_value(view.body["files"].clone())?;
    let live_dir = working_dir.or_else(|| {
        view.body["directory"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(Path::new)
    });
    let mut stale_count = 0usize;
    let mut deleted_count = 0usize;
    let mut missing_object_count = 0usize;
    let mut read_error_count = 0usize;
    let mut omitted_due_to_open_bytes_cap_count = 0usize;
    let mut total_open_bytes = 0usize;
    let mut supplied_open_bytes = 0usize;
    let mut stale_entries: Vec<Value> = Vec::new();
    let mut stale_paths: BTreeSet<String> = BTreeSet::new();
    for f in &files {
        let opened_sha256 = if !f.sha256.is_empty() {
            f.sha256.as_str()
        } else {
            f.reference.strip_prefix("object:").unwrap_or("")
        };
        let entry_bytes = selected_range_bytes(f);
        total_open_bytes = total_open_bytes.saturating_add(entry_bytes);
        let freshness = if let Some(dir) = live_dir {
            let key = (dir.to_path_buf(), f.path.clone());
            let probe = if let Some(cached) = disk_cache.get(&key) {
                Some(cached.clone())
            } else if allow_disk_io {
                let res = probe_disk_file(dir, &f.path);
                disk_cache.insert(key, res.clone());
                Some(res)
            } else {
                None
            };
            match probe {
                Some(DiskProbeResult::Present { sha256, bytes }) => {
                    if opened_sha256.is_empty() {
                        DiskFreshness::Unreadable(
                            "Opened file record is missing its SHA-256 digest; cannot verify disk freshness"
                                .to_owned(),
                        )
                    } else if sha256 != opened_sha256 {
                        DiskFreshness::Modified { sha256, bytes }
                    } else {
                        DiskFreshness::Fresh
                    }
                }
                Some(DiskProbeResult::NotFound) => DiskFreshness::Deleted,
                Some(DiskProbeResult::Unreadable(msg)) => DiskFreshness::Unreadable(msg),
                None => DiskFreshness::Unchecked,
            }
        } else {
            DiskFreshness::Unchecked
        };
        if let Some(stale_entry) = stale_entry_json(f, &edition, opened_sha256, &freshness) {
            stale_count += 1;
            if matches!(freshness, DiskFreshness::Deleted) {
                deleted_count += 1;
            }
            stale_paths.insert(f.path.clone());
            stale_entries.push(stale_entry);
        }
        // Keep `tray_3_chosen_pages.selected_resources` 100% edition-invariant:
        // never replace stale entries with live-disk stubs or embed volatile disk
        // freshness fields inside `selected_resources`.
        let object_present = object_exists_in_store(db, &f.reference)?;
        let exceeded_single_file_cap =
            !f.ranged && entry_bytes > MAX_SINGLE_UNRANGED_INLINE_OPEN_FILE_BYTES;
        let exceeded_inline_budget =
            supplied_open_bytes.saturating_add(entry_bytes) > inline_budget_bytes;
        let mut resource = if !object_present {
            missing_object_count += 1;
            missing_object_stub(db, f, opened_sha256)?
        } else if recovery {
            match context::reference_metadata(db, &f.reference) {
                Ok(mut metadata) => {
                    if f.ranged {
                        metadata["selected_range"] = json!({"start": f.start, "end": f.end});
                    }
                    metadata["opened_sha256"] = json!(opened_sha256);
                    metadata
                }
                Err(err) => handle_resource_error(
                    db,
                    f,
                    opened_sha256,
                    err,
                    &mut missing_object_count,
                    &mut read_error_count,
                )?,
            }
        } else if exceeded_single_file_cap || exceeded_inline_budget {
            omitted_due_to_open_bytes_cap_count += 1;
            open_bytes_cap_stub(
                f,
                opened_sha256,
                entry_bytes,
                inline_budget_bytes,
                exceeded_single_file_cap,
            )
        } else {
            let (read_start, read_end) = if f.ranged {
                (Some(f.start), Some(f.end))
            } else {
                (None, None)
            };
            match context::read_for(db, Some(actor), &f.reference, read_start, read_end) {
                Ok(mut read) => {
                    supplied_open_bytes = supplied_open_bytes.saturating_add(entry_bytes);
                    read["opened_sha256"] = json!(opened_sha256);
                    read
                }
                Err(err) => handle_resource_error(
                    db,
                    f,
                    opened_sha256,
                    err,
                    &mut missing_object_count,
                    &mut read_error_count,
                )?,
            }
        };
        resource["workspace_path"] = json!(f.path);
        resource["opened_from"] = json!(edition);
        selected.push(resource);
    }
    let mut summary = json!({
        "edition": edition,
        "count": files.len(),
        "total_open_bytes": total_open_bytes,
        "open_bytes_cap": MAX_TOTAL_OPEN_BYTES,
        "inline_open_supply_budget": inline_budget_bytes,
        "single_unranged_inline_cap": MAX_SINGLE_UNRANGED_INLINE_OPEN_FILE_BYTES,
        "stale_files": &stale_entries,
        "change_with": "workspace.open",
        "meaning": "Your last successful selection here. Frozen bytes remain invariant in tray_3_chosen_pages until reopened; disk freshness is reported here on each turn."
    });
    if stale_count > 0 {
        summary["stale_count"] = json!(stale_count);
    }
    if deleted_count > 0 {
        summary["deleted_count"] = json!(deleted_count);
    }
    if missing_object_count > 0 {
        summary["missing_object_count"] = json!(missing_object_count);
    }
    if read_error_count > 0 {
        summary["read_error_count"] = json!(read_error_count);
    }
    if omitted_due_to_open_bytes_cap_count > 0 {
        summary["supplied_open_bytes"] = json!(supplied_open_bytes);
        summary["omitted_due_to_open_bytes_cap_count"] = json!(omitted_due_to_open_bytes_cap_count);
    }
    Ok(Some(OpenFilesSupply {
        summary,
        stale_entries,
        stale_paths,
        supplied_open_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_missing_path_redirects_to_active_studio_asset_and_preserves_view() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let ws_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&ws_dir).expect("create ws");
        std::fs::write(ws_dir.join("existing.txt"), "hello world\n").expect("write existing");

        let mut st = store::Store::create(&store_dir, |_| Ok(())).expect("create store");

        // Seed an active asset plus retired, deleted, and other-work decoys.
        st.transaction(|db| {
            store::write(
                db,
                "asset",
                "asset-lean01",
                0,
                &json!({
                    "work": "work-1",
                    "path": "cache/github_field_lean_index.md",
                    "owner": "ada",
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            store::write(
                db,
                "asset",
                "asset-retired",
                0,
                &json!({
                    "work": "work-1",
                    "path": "cache/retired_note.md",
                    "owner": "ada",
                    "retired": true,
                    "deleted": false
                }),
                None,
            )?;
            store::write(
                db,
                "asset",
                "asset-otherwork",
                0,
                &json!({
                    "work": "work-2",
                    "path": "cache/other_work.md",
                    "owner": "ada",
                    "retired": false,
                    "deleted": false
                }),
                None,
            )?;
            Ok(())
        })
        .expect("seed assets");

        assert_eq!(
            find_active_studio_asset_by_path(
                &st.db,
                "work-1",
                "./cache/github_field_lean_index.md"
            )
            .expect("lookup"),
            Some((
                "asset:asset-lean01@1".to_owned(),
                "cache/github_field_lean_index.md".to_owned(),
                "ada".to_owned(),
            ))
        );
        assert_eq!(
            find_active_studio_asset_by_path(&st.db, "work-1", "cache/retired_note.md")
                .expect("retired lookup"),
            None
        );
        assert_eq!(
            find_active_studio_asset_by_path(&st.db, "work-1", "cache/other_work.md")
                .expect("other work lookup"),
            None
        );

        // Open a real file first so a project_view exists.
        let initial = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "grace",
            "inv-1",
            "op-1",
            Open {
                paths: vec![Source::File("existing.txt".to_owned())],
            },
        )
        .expect("initial open");
        assert!(initial.get("view").is_some());

        // Attempt to open the virtual Studio asset via workspace.open.
        let result = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "grace",
            "inv-2",
            "op-2",
            Open {
                paths: vec![Source::File(
                    "cache/github_field_lean_index.md".to_owned(),
                )],
            },
        )
        .expect("structured diagnostic failure");

        assert_eq!(result["success"], json!(false));
        assert_eq!(result["automatic_retry"], json!(false));
        assert_eq!(
            result["missing_paths"],
            json!(["cache/github_field_lean_index.md"])
        );
        assert_eq!(
            result["matching_studio_assets"],
            json!([{
                "requested_path": "cache/github_field_lean_index.md",
                "asset_path": "cache/github_field_lean_index.md",
                "reference": "asset:asset-lean01@1",
                "owner": "ada",
                "read_via": "asset.read({\"reference\":\"asset:asset-lean01@1\"})",
            }])
        );
        let err_msg = result["error"].as_str().unwrap_or("");
        assert!(err_msg.contains("virtual Studio library asset"));
        assert!(err_msg.contains("asset:asset-lean01@1"));
        assert!(err_msg.contains("asset.read({\"reference\":\"asset:asset-lean01@1\"})"));
        assert!(err_msg.contains("next_context.references"));
        assert!(err_msg.contains("previous selection retained"));

        // Verify previous project_view selection was retained untouched.
        let head = store::head(&st.db, "project_view", "work-1/grace")
            .expect("head")
            .expect("project_view exists");
        assert_eq!(head.reference.revision, 1);
        assert_eq!(head.body["files"][0]["path"], json!("existing.txt"));
    }

    #[test]
    fn open_missing_disk_path_suggests_matching_files_and_parent_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let ws_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(ws_dir.join("docs")).expect("docs");
        std::fs::create_dir_all(ws_dir.join(".git")).expect(".git");
        std::fs::create_dir_all(ws_dir.join("target")).expect("target");
        std::fs::create_dir_all(ws_dir.join("node_modules")).expect("node_modules");

        std::fs::write(ws_dir.join("README.md"), "# Project\n").expect("readme");
        std::fs::write(ws_dir.join("docs/guide.md"), "# Guide\n").expect("guide");
        std::fs::write(ws_dir.join("docs/api.md"), "# API\n").expect("api");
        std::fs::write(ws_dir.join("docs/.env.local"), "SECRET=1\n").expect("env");
        std::fs::write(ws_dir.join("docs/private.key"), "KEY\n").expect("key");
        std::fs::write(ws_dir.join("target/README.md"), "ignored\n").expect("target readme");
        std::fs::write(ws_dir.join("node_modules/README.md"), "ignored\n").expect("nm readme");
        std::fs::write(ws_dir.join(".git/README.md"), "ignored\n").expect("git readme");

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside_secret.txt");
            std::fs::write(&outside, "outside").expect("outside");
            let _ = std::os::unix::fs::symlink(&outside, ws_dir.join("docs/README.md.link"));
            let _ = std::os::unix::fs::symlink(&outside, ws_dir.join("README.md.symlink"));
        }

        let mut st = store::Store::create(&store_dir, |_| Ok(())).expect("create store");
        let result = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-1",
            "op-1",
            Open {
                paths: vec![Source::File("docs/README.md".to_owned())],
            },
        )
        .expect("structured diagnostic failure");

        assert_eq!(result["success"], json!(false));
        assert_eq!(result["automatic_retry"], json!(false));
        assert_eq!(result["missing_paths"], json!(["docs/README.md"]));
        assert_eq!(result["matching_studio_assets"], json!([]));

        let suggested: Vec<&str> = result["suggested_disk_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(suggested, vec!["README.md"]);

        let parent_entries: Vec<&str> = result["parent_dir_entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(parent_entries, vec!["docs/api.md", "docs/guide.md"]);

        let err_msg = result["error"].as_str().unwrap_or("");
        assert!(err_msg.contains("README.md"));
        assert!(err_msg.contains("docs/guide.md"));
        assert!(err_msg.contains("workspace.list({\"directory\":\".\"})"));
        assert!(err_msg.contains("previous selection retained"));
    }

    #[test]
    fn open_supply_stubs_large_unranged_file_keeps_small_inline_and_allows_ranged_slices() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let ws_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&ws_dir).expect("create ws");

        let mut changelog = String::with_capacity(71_285);
        while changelog.len() + 40 <= 71_285 {
            changelog.push_str("## v1.2.3 - documented release entry!\n");
        }
        while changelog.len() < 71_285 {
            changelog.push('x');
        }
        assert_eq!(changelog.len(), 71_285);
        let readme = "# Project README\n".repeat(250); // 4,250 B
        let notes = "detailed note line\n".repeat(750); // 14,250 B

        std::fs::write(ws_dir.join("CHANGELOG.md"), &changelog).expect("write changelog");
        std::fs::write(ws_dir.join("README.md"), &readme).expect("write readme");
        std::fs::write(ws_dir.join("notes.txt"), &notes).expect("write notes");

        let mut st = store::Store::create(&store_dir, |_| Ok(())).expect("create store");

        // Capture accepts all 3 files (~90 KB <= 256 KB MAX_TOTAL_OPEN_BYTES).
        let cap = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-1",
            "op-1",
            Open {
                paths: vec![
                    Source::File("CHANGELOG.md".to_owned()),
                    Source::File("README.md".to_owned()),
                    Source::File("notes.txt".to_owned()),
                ],
            },
        )
        .expect("capture under 256 KiB succeeds");
        assert!(cap.get("view").is_some());

        // Frontier inline budget (48 KiB): 71 KB unranged CHANGELOG.md is stubbed via
        // open_bytes_cap_stub while README.md + notes.txt stay inline.
        let mut selected_frontier = Vec::new();
        let mut cache = DiskProbeCache::new();
        let supply_frontier = supply_with_freshness_split_and_budget(
            &st.db,
            "work-1",
            "ada",
            Some(&ws_dir),
            false,
            &mut selected_frontier,
            &mut cache,
            true,
            INLINE_OPEN_SUPPLY_BUDGET_FRONTIER,
        )
        .expect("supply frontier")
        .expect("has project_view");

        assert_eq!(selected_frontier.len(), 3);
        let cl_stub = &selected_frontier[0];
        assert_eq!(cl_stub["workspace_path"], json!("CHANGELOG.md"));
        assert_eq!(cl_stub["body_not_supplied"], json!(true));
        assert_eq!(cl_stub["omitted_due_to_open_bytes_cap"], json!(true));
        assert_eq!(cl_stub["bytes"], json!(71_285));
        assert!(cl_stub.get("text").is_none());
        let cl_ref = cl_stub["reference"].as_str().expect("changelog object ref");
        assert!(cl_ref.starts_with("object:"));
        assert_eq!(
            cl_stub["opened_sha256"].as_str(),
            cl_ref.strip_prefix("object:")
        );
        let read_via = cl_stub["read_via"].as_str().expect("read_via hint");
        assert!(read_via.contains("asset.read({\"reference\":\"object:"));
        assert!(read_via.contains("\"start\":0,\"end\":16384"));
        assert!(read_via.contains("asset.find("));

        assert_eq!(selected_frontier[1]["workspace_path"], json!("README.md"));
        assert_eq!(selected_frontier[1]["text"], json!(readme));
        assert!(selected_frontier[1].get("body_not_supplied").is_none());
        assert_eq!(selected_frontier[2]["workspace_path"], json!("notes.txt"));
        assert_eq!(selected_frontier[2]["text"], json!(notes));
        assert_eq!(
            supply_frontier.supplied_open_bytes,
            readme.len() + notes.len()
        );
        assert_eq!(
            supply_frontier.summary["omitted_due_to_open_bytes_cap_count"],
            json!(1)
        );

        // Constrained inline budget (16 KiB): README.md (~4.2 KB) stays inline, while
        // CHANGELOG.md (>24 KiB) and notes.txt (~14.2 KB; 4.2+14.2 > 16 KiB) are stubbed.
        let mut selected_constrained = Vec::new();
        let supply_constrained = supply_with_freshness_split_and_budget(
            &st.db,
            "work-1",
            "ada",
            Some(&ws_dir),
            false,
            &mut selected_constrained,
            &mut cache,
            false,
            INLINE_OPEN_SUPPLY_BUDGET_CONSTRAINED,
        )
        .expect("supply constrained")
        .expect("has project_view");
        assert_eq!(selected_constrained[0]["body_not_supplied"], json!(true));
        assert_eq!(selected_constrained[1]["text"], json!(readme));
        assert_eq!(selected_constrained[2]["body_not_supplied"], json!(true));
        assert_eq!(
            selected_constrained[2]["omitted_due_to_open_bytes_cap"],
            json!(true)
        );
        assert_eq!(supply_constrained.supplied_open_bytes, readme.len());
        assert_eq!(
            supply_constrained.summary["omitted_due_to_open_bytes_cap_count"],
            json!(2)
        );

        // Explicit ranged slice of CHANGELOG.md (30,000 B > 24 KiB single-unranged cap)
        // is supplied inline under frontier (48 KiB) and capped under constrained (16 KiB).
        capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-2",
            "op-2",
            Open {
                paths: vec![
                    Source::Range {
                        path: "CHANGELOG.md".to_owned(),
                        start: 0,
                        end: 30_000,
                    },
                    Source::File("README.md".to_owned()),
                ],
            },
        )
        .expect("capture ranged slice");

        let mut selected_ranged = Vec::new();
        let supply_ranged = supply_with_freshness_split_and_budget(
            &st.db,
            "work-1",
            "ada",
            Some(&ws_dir),
            false,
            &mut selected_ranged,
            &mut cache,
            false,
            INLINE_OPEN_SUPPLY_BUDGET_FRONTIER,
        )
        .expect("supply ranged frontier")
        .expect("has project_view");
        assert_eq!(selected_ranged[0]["workspace_path"], json!("CHANGELOG.md"));
        assert_eq!(selected_ranged[0]["range"], json!([0, 30_000]));
        assert_eq!(
            selected_ranged[0]["text"].as_str().map(str::len),
            Some(30_000)
        );
        assert!(selected_ranged[0].get("body_not_supplied").is_none());
        assert_eq!(selected_ranged[1]["text"], json!(readme));
        assert_eq!(supply_ranged.supplied_open_bytes, 30_000 + readme.len());

        let mut selected_ranged_constrained = Vec::new();
        supply_with_freshness_split_and_budget(
            &st.db,
            "work-1",
            "ada",
            Some(&ws_dir),
            false,
            &mut selected_ranged_constrained,
            &mut cache,
            false,
            INLINE_OPEN_SUPPLY_BUDGET_CONSTRAINED,
        )
        .expect("supply ranged constrained");
        assert_eq!(
            selected_ranged_constrained[0]["omitted_due_to_open_bytes_cap"],
            json!(true)
        );
        assert_eq!(selected_ranged_constrained[1]["text"], json!(readme));
    }

    #[test]
    fn open_pre_read_size_and_file_count_caps_reject_oversized_unranged_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let ws_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&ws_dir).expect("create ws");

        std::fs::write(ws_dir.join("small.txt"), "ok\n").expect("write small");
        // Oversized unranged file exceeding MAX_TOTAL_OPEN_BYTES (256 KiB).
        std::fs::write(ws_dir.join("huge.txt"), vec![b'a'; MAX_TOTAL_OPEN_BYTES + 1024])
            .expect("write huge");
        for i in 0..=MAX_OPEN_FILES {
            std::fs::write(ws_dir.join(format!("f{i:02}.txt")), "hi\n").expect("write f");
        }

        let mut st = store::Store::create(&store_dir, |_| Ok(())).expect("create store");
        capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-1",
            "op-1",
            Open {
                paths: vec![Source::File("small.txt".to_owned())],
            },
        )
        .expect("initial open");

        // Unranged oversized file fails before reading and preserves previous selection.
        let huge_err = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-2",
            "op-2",
            Open {
                paths: vec![Source::File("huge.txt".to_owned())],
            },
        )
        .expect_err("oversized unranged file must be rejected")
        .to_string();
        assert!(huge_err.contains("262144 B cap"), "got: {huge_err}");

        // Out-of-bounds range fails before reading.
        let oob_err = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-3",
            "op-3",
            Open {
                paths: vec![Source::Range {
                    path: "small.txt".to_owned(),
                    start: 0,
                    end: 999,
                }],
            },
        )
        .expect_err("out-of-bounds range must be rejected")
        .to_string();
        assert!(oob_err.contains("No UTF-8 byte range"), "got: {oob_err}");

        // Too many files (> MAX_OPEN_FILES) rejected.
        let many_paths: Vec<Source> = (0..=MAX_OPEN_FILES)
            .map(|i| Source::File(format!("f{i:02}.txt")))
            .collect();
        let many_err = capture(
            &mut st,
            &ws_dir,
            "work-1",
            "ada",
            "inv-4",
            "op-4",
            Open { paths: many_paths },
        )
        .expect_err("exceeding MAX_OPEN_FILES must be rejected")
        .to_string();
        assert!(many_err.contains("16"), "got: {many_err}");

        // Previous selection remains intact.
        let head = store::head(&st.db, "project_view", "work-1/ada")
            .expect("head")
            .expect("view exists");
        assert_eq!(head.reference.revision, 1);
    }
}
