use super::super::{counted, size};
use super::{
    decode_fast_json, open, read_exact_record, read_fast_json, read_result, read_verified_json,
    row_bytes, serde_meta::GenericToolResultMeta, Preview, SnapshotCache,
};
use ai_personas::neural::{self, store};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

fn parse_exact_handle(handle: &str) -> neural::Result<(&str, &str, i64)> {
    let (kind, rest) = handle
        .split_once(':')
        .ok_or_else(|| neural::failure("reference requires kind:id@revision"))?;
    let (id, revision) = rest
        .rsplit_once('@')
        .ok_or_else(|| neural::failure("reference requires an exact revision"))?;
    let revision: i64 = revision.parse()?;
    Ok((kind, id, revision))
}

fn cached_asset_path(cache: Option<&SnapshotCache>, handle: &str) -> Option<(String, Value)> {
    let cache = cache?;
    let (kind, id, revision) = parse_exact_handle(handle).ok()?;
    if kind != "asset" {
        return None;
    }
    if let Some(meta) = cache.assets.get(&(id.to_owned(), revision)) {
        return Some((format!("asset:{id}@{revision}"), meta.path.clone()));
    }
    if let Some(rec) = cache.historical_assets.get(handle) {
        return Some((rec.reference.handle(), rec.body["path"].clone()));
    }
    None
}

fn read_fast_asset_path(db: &Connection, handle: &str) -> neural::Result<(String, Value)> {
    let (kind, id, revision) = parse_exact_handle(handle)?;
    let mut stmt = db.prepare_cached(
        "SELECT v.digest,o.bytes
         FROM versions v LEFT JOIN objects o ON o.digest=v.digest
         WHERE v.kind=?1 AND v.id=?2 AND v.revision=?3",
    )?;
    let parsed: Option<(String, Option<neural::Result<Value>>)> = stmt
        .query_row(rusqlite::params![kind, id, revision], |r| {
            let digest: String = r.get(0)?;
            let body = row_bytes(r, 1)?.map(decode_fast_json);
            Ok((digest, body))
        })
        .optional()?;
    let (digest, body) = parsed.ok_or_else(|| {
        neural::failure(format!(
            "No retained version matches exact reference {handle}; copy its observed handle or search its path/cues"
        ))
    })?;
    let mut body = body.ok_or_else(|| {
        neural::failure(format!("Missing retained object: object:{digest}"))
    })??;
    Ok((format!("{kind}:{id}@{revision}"), body["path"].take()))
}

pub(super) fn print_outcome(db: &Connection, sequence: i64, body: &Value) -> Value {
    match neural::html_print::event_result(db, sequence) {
        Ok(result) if result["success"] == true => {
            let pages = result["page_count"].as_u64().unwrap_or(0);
            json!({"label":format!("Printed HTML · {}", counted(pages, "page", "pages")),
                "problem":false, "pdf":result["reference"], "result":body["result"]})
        }
        Ok(result) => {
            let label = if result["dispatched"] == false { "Superseded before dispatch" }
                else if result["cancelled"] == true { "Print cancelled" }
                else { "Print layout failed" };
            json!({"label":label, "problem":true, "error":result.get("error").or(result.get("reason")), "result":body["result"]})
        }
        Err(reason) => json!({"label":"Unverified print receipt", "problem":true, "error":reason.to_string()}),
    }
}

pub(super) fn print_outcome_fast(db: &Connection, body: &Value) -> Value {
    let result = body["result"]
        .as_str()
        .and_then(|r| r.strip_prefix("object:"))
        .map(|digest| read_fast_json(db, digest));
    match result {
        Some(Ok(mut result)) if result["success"] == true => {
            let pages = result["page_count"].as_u64().unwrap_or(0);
            let mut map = serde_json::Map::new();
            map.insert(
                "label".into(),
                Value::from(format!(
                    "Printed HTML · {}",
                    counted(pages, "page", "pages")
                )),
            );
            map.insert("problem".into(), Value::Bool(false));
            map.insert("pdf".into(), result["reference"].take());
            map.insert("result".into(), body["result"].clone());
            Value::Object(map)
        }
        Some(Ok(mut result)) => {
            let label = if result["dispatched"] == false {
                "Superseded before dispatch"
            } else if result["cancelled"] == true {
                "Print cancelled"
            } else {
                "Print layout failed"
            };
            let error = result
                .get_mut("error")
                .map(Value::take)
                .or_else(|| result.get_mut("reason").map(Value::take))
                .unwrap_or(Value::Null);
            let mut map = serde_json::Map::new();
            map.insert("label".into(), Value::from(label));
            map.insert("problem".into(), Value::Bool(true));
            map.insert("error".into(), error);
            map.insert("result".into(), body["result"].clone());
            Value::Object(map)
        }
        Some(Err(reason)) => json!({
            "label": "Unverified print receipt",
            "problem": true,
            "error": reason.to_string(),
        }),
        None => json!({
            "label": "Unverified print receipt",
            "problem": true,
            "error": "Tool result has no exact reference",
        }),
    }
}

pub(super) fn outside_lookup_outcome_fast(db: &Connection, work: &str, body: &Value) -> Value {
    let reference = body["result"].as_str().filter(|r| r.starts_with("object:"));
    let saved = reference
        .and_then(|r| r.strip_prefix("object:"))
        .and_then(|digest| read_fast_json(db, digest).ok());
    if let Some(page) = saved {
        if let Some(rows) = neural::human_requests::entries_at_lookup(work, &page) {
            let count = rows.len();
            let unknown = page["status_unavailable_count"].as_u64().unwrap_or(0);
            let mut label = format!(
                "{} on page",
                counted(count as u64, "entry", "entries")
            );
            if unknown > 0 {
                label.push_str(&format!(" · {unknown} unknown"));
            }
            let mut map = serde_json::Map::new();
            map.insert("label".into(), Value::from(label));
            map.insert("problem".into(), Value::Bool(unknown > 0));
            map.insert("register_page".into(), page);
            map.insert("result".into(), Value::from(reference));
            return Value::Object(map);
        }
    }
    json!({
        "label": "Saved page unavailable",
        "problem": true,
        "result": reference,
    })
}

fn is_special_outcome_tool(tool: &str) -> bool {
    matches!(
        tool,
        "asset.read"
            | "persona.read"
            | "command.install"
            | "web.fetch"
            | "web.search"
            | "web.browse"
            | "workspace.bundle"
            | "workspace.open"
            | "workspace.write"
            | "workspace.edit"
            | "command.run"
            | "command.local"
            | "geometry.install"
            | "document.render_pdf"
            | "geometry.render"
            | "geometry.inspect_stl"
            | "compute.inspect"
            | "compute.run"
            | "host.start"
            | "host.cancel"
            | "host.command"
            | "asset.save"
            | "asset.register"
            | "asset.import"
            | "asset.organize"
            | "asset.feedback"
    )
}

fn generic_tool_outcome_fast(
    db: &Connection,
    reference: &str,
    digest: &str,
) -> neural::Result<Value> {
    let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
    let parsed: Option<neural::Result<GenericToolResultMeta>> = stmt
        .query_row([digest], |r| {
            Ok(row_bytes(r, 0)?.map(|b| Ok(serde_json::from_slice::<GenericToolResultMeta>(b)?)))
        })
        .optional()?
        .flatten();
    let meta = parsed
        .ok_or_else(|| neural::failure(format!("Missing retained object: object:{digest}")))??;
    let (label, problem) = if meta.error.is_string() {
        ("Failed", true)
    } else if meta.dispatched_is_false && meta.success_is_false {
        ("Superseded before dispatch", false)
    } else {
        ("Recorded", false)
    };
    let mut map = serde_json::Map::new();
    map.insert("label".into(), Value::from(label));
    map.insert("problem".into(), Value::Bool(problem));
    map.insert(
        "elapsed_milliseconds".into(),
        meta.outcome.elapsed_milliseconds,
    );
    map.insert("failure".into(), meta.outcome.failure);
    map.insert("error".into(), meta.error);
    map.insert("result".into(), Value::from(reference));
    map.insert("program".into(), meta.program);
    map.insert(
        "program_format".into(),
        meta.execution_format
            .or(meta.format)
            .unwrap_or(Value::Null),
    );
    Ok(Value::Object(map))
}

pub(super) fn tool_outcome(
    db: &Connection,
    body: &Value,
    fast: bool,
    cache: Option<&SnapshotCache>,
) -> neural::Result<Value> {
    let reference = body["result"]
        .as_str()
        .ok_or_else(|| neural::failure("Tool result has no exact reference"))?;
    let digest = reference
        .strip_prefix("object:")
        .ok_or_else(|| neural::failure("Tool result reference is not immutable"))?;
    let tool = body["tool"].as_str().unwrap_or("");
    if fast && !is_special_outcome_tool(tool) {
        return generic_tool_outcome_fast(db, reference, digest);
    }
    let stored = if fast {
        read_fast_json(db, digest)?
    } else {
        read_verified_json(db, digest)?
    };
    let result=if body["origin"]=="operator" && body["tool"]=="geometry.render" {&stored["result"]} else {&stored};
    let outcome = &result["outcome"];
    let (label, problem) = if result["error"].is_string() {
        ("Failed".to_owned(), true)
    } else if result["dispatched"] == false && result["success"] == false {
        ("Superseded before dispatch".to_owned(), false)
    } else if matches!(body["tool"].as_str(), Some("asset.read" | "persona.read")) {
        (read_result::label(result).unwrap_or_else(|| "Recorded".into()), false)
    } else if body["tool"] == "command.install" {
        (format!("Available · {}", result["record"]["name"].as_str().unwrap_or("command")),false)
    } else if body["tool"] == "web.fetch" {
        let status = result["http_status"].as_u64().map_or_else(|| "No HTTP status".into(), |n| format!("HTTP {n}"));
        let format = result["observed_signature"].as_str().map_or_else(|| "unrecognized header".into(), str::to_uppercase);
        let label = if result["body_complete"] != true {
            format!("{status} · no complete response")
        } else if let Some(expected) = result["expected_signature"].as_str().filter(|_| result["signature_matches"] == false) {
            format!("{status} · {format} (expected {})", expected.to_uppercase())
        } else {
            format!("{status} · {format}")
        };
        (label, result["success"] != true)
    } else if body["tool"] == "web.search" {
        let count = result["result_count"].as_u64().unwrap_or(0);
        let query = result["query"]
            .as_str()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let label = if result["bot_challenge_detected"] == true {
            "Search blocked by anti-bot challenge".to_owned()
        } else if result["success"] == true {
            let results_text = counted(count, "result", "results");
            if let Some(q) = query {
                let short: String = q.chars().take(48).collect();
                let ellipsis = if q.chars().count() > 48 { "…" } else { "" };
                format!("Search · \"{short}{ellipsis}\" ({results_text})")
            } else {
                format!("{results_text} returned")
            }
        } else {
            "Search failed".to_owned()
        };
        (label, result["success"] != true)
    } else if body["tool"] == "web.browse" {
        let status = result["http_status"]
            .as_u64()
            .map_or_else(|| "Loaded".into(), |n| format!("HTTP {n}"));
        let title = result["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let links = result["link_count"].as_u64().unwrap_or(0);
        let label = if result["bot_challenge_detected"] == true {
            format!("{status} · anti-bot challenge")
        } else if let Some(title) = title {
            let short: String = title.chars().take(48).collect();
            format!("{status} · {short} ({links} links)")
        } else {
            format!("{status} · {links} links")
        };
        (label, result["success"] != true)
    } else if body["tool"] == "workspace.bundle" && result["reference"].is_string() {
        (format!("Captured ZIP · {}", counted(result["members"].as_u64().unwrap_or(0), "file", "files")), false)
    } else if body["tool"] == "workspace.open" && result["view"].is_string() {
        let count = result["files"].as_array().map_or(0, Vec::len);
        (if count == 0 { "Closed working sources".into() } else {
            format!("Kept {} for later decisions", counted(count as u64, "source", "sources"))
        }, false)
    } else if body["tool"] == "workspace.write" {
        let verb = if result["created_or_updated"] == "updated" {
            "Updated"
        } else {
            "Wrote"
        };
        let path = result["path"].as_str().filter(|p| !p.is_empty());
        let label = match (path, result["bytes"].as_u64()) {
            (Some(path), Some(bytes)) => format!("{verb} {path} ({})", size(bytes)),
            (Some(path), None) => format!("{verb} {path}"),
            (None, Some(bytes)) => format!("{verb} file ({})", size(bytes)),
            (None, None) => format!("{verb} file"),
        };
        (label, result["success"] == false)
    } else if body["tool"] == "workspace.edit" {
        let path = result["path"].as_str().filter(|p| !p.is_empty());
        let detail = match (result["replacements"].as_u64(), result["bytes"].as_u64()) {
            (Some(n), Some(bytes)) => Some(format!(
                "{}, {}",
                counted(n, "replacement", "replacements"),
                size(bytes)
            )),
            (Some(n), None) => Some(counted(n, "replacement", "replacements")),
            (None, Some(bytes)) => Some(size(bytes)),
            (None, None) => None,
        };
        let label = match (path, detail) {
            (Some(path), Some(detail)) => format!("Edited {path} ({detail})"),
            (Some(path), None) => format!("Edited {path}"),
            (None, Some(detail)) => format!("Edited file ({detail})"),
            (None, None) => "Edited file".to_owned(),
        };
        (label, result["success"] == false)
    } else if matches!(body["tool"].as_str(), Some("command.run" | "command.local")) {
        let run=&result["result"];
        let label=match (run["error"].as_str(),run["exit_code"].as_i64(),run["outputs_complete"].as_bool()) {
            (Some(error),_,_)=>error.to_owned(),
            (_,Some(code),Some(false))=>format!("Exit {code} · missing output"),
            (_,Some(code),_)=>format!("Exit {code}"),
            _ if run["signal"].is_i64()=>format!("Signal {}", run["signal"]),
            _=>"Command outcome unavailable".into(),
        };
        let label = if run["host"]["directory_mode"] == "workspace" { format!("Shared project · {label}") } else { label };
        (label,run["success"]!=true)
    } else if body["tool"] == "geometry.install" {
        (if result["already_installed"]==true { "Compiler already installed" } else { "Compiler installed" }.to_owned(), false)
    } else if body["tool"] == "document.render_pdf" {
        match (result["success"].as_bool(), result["page"].as_u64(), result["page_count"].as_u64()) {
            (Some(true), Some(page), Some(count)) if page > 0 && page <= count =>
                (format!("Rendered PDF page {page} of {count}"), false),
            _ => ("PDF page unavailable".into(), true),
        }
    } else if body["tool"] == "geometry.render" {
        if result["success"]!=true { ("Render failed".to_owned(),true) }
        else if result["warnings"].as_array().is_some_and(|warnings|!warnings.is_empty()) { ("Rendered with warnings".to_owned(),true) }
        else { ("Mesh rendered".to_owned(),false) }
    } else if body["tool"] == "geometry.inspect_stl" {
        ("Mesh measured".to_owned(),false)
    } else if body["tool"] == "compute.inspect" && result["executed"]==false {
        ("Interface inspected".to_owned(), false)
    } else if body["tool"] == "compute.run" {
        match outcome["succeeded"].as_bool() {
            Some(true) => ("Computation completed".to_owned(), false),
            Some(false) => (outcome["failure"].as_str().unwrap_or("Computation failed").replace('_', " "), true),
            None => ("Computation outcome unavailable".to_owned(), true),
        }
    } else if body["tool"] == "asset.feedback" {
        let kind = result["kind"].as_str().unwrap_or("note");
        let base = match kind {
            "warning" => "Published active warning",
            "resolved" => "Resolved warning",
            _ => "Published field note",
        };
        let label = if let Some(asset) = result["asset"].as_str().filter(|s| !s.is_empty()) {
            format!("{base} · {asset}")
        } else {
            base.to_owned()
        };
        (label, false)
    } else if body["tool"] == "host.start" && result["submitted"] == true {
        ("Job submitted".to_owned(), false)
    } else if body["tool"] == "host.cancel" && result["cancellation_requested"] == true {
        ("Cancellation requested".to_owned(), false)
    } else if body["tool"] != "host.command" && !(body["tool"] == "host.start" && body["phase"] == "terminal") {
        ("Recorded".to_owned(), false)
    } else if outcome["timed_out"] == true {
        ("Timed out".to_owned(), true)
    } else if !outcome["runtime_control_observation"].is_null() {
        ("Canceled by control".to_owned(), false)
    } else if outcome["failure"].is_string() {
        ("Could not complete".to_owned(), true)
    } else if let Some(signal) = outcome["signal"].as_i64() {
        (format!("Signal {signal}"), true)
    } else if let Some(code) = outcome["exit_code"].as_i64() {
        (
            format!("Exit {code}"),
            code != 0 || outcome["succeeded"] == false,
        )
    } else if outcome["process_started"] == false {
        ("Did not start".to_owned(), true)
    } else {
        ("Outcome unavailable".to_owned(), true)
    };
    let mut projection=json!({"label":label,"problem":problem,"elapsed_milliseconds":outcome["elapsed_milliseconds"],"failure":outcome["failure"],"error":result["error"],"result":reference,
        "program":result["program"],"program_format":result["execution"].get("format").or_else(||result.get("format"))});
    if matches!(body["tool"].as_str(), Some("asset.save" | "asset.register" | "asset.import" | "asset.organize")) {
        if let Some(handle) = result["reference"].as_str().filter(|r| r.starts_with("asset:")) {
            if let Some((canonical, path)) = cached_asset_path(cache, handle) {
                projection["file_reference"] = Value::from(canonical);
                projection["file_path"] = path;
            } else if fast {
                let (canonical, path) = read_fast_asset_path(db, handle)?;
                projection["file_reference"] = Value::from(canonical);
                projection["file_path"] = path;
            } else {
                let file = read_exact_record(db, handle)?;
                projection["file_reference"] = json!(file.reference.handle());
                projection["file_path"] = file.body["path"].clone();
            }
        }
    }
    if body["tool"]=="workspace.bundle" && result["reference"].is_string() {
        projection["captured_zip"]=result["reference"].clone();
        projection["member_manifest"]=result["manifest"].clone();
    }
    if body["tool"]=="workspace.open" && !problem {
        projection["project_view"]=result["view"].clone();
        projection["open_sources"]=result["files"].clone();
    }
    if matches!(body["tool"].as_str(), Some("workspace.write" | "workspace.edit")) && !problem {
        if let Some(path) = result["path"].as_str().filter(|p| !p.is_empty()) {
            projection["file_path"] = json!(path);
        }
        if let Some(object) = result["object"].as_str().filter(|r| r.starts_with("object:")) {
            projection["file_reference"] = json!(object);
            projection["object"] = json!(object);
        }
        for key in ["bytes", "sha256", "created_or_updated", "replacements"] {
            if !result[key].is_null() {
                projection[key] = result[key].clone();
            }
        }
    }
    if body["tool"] == "web.fetch" {
        for key in ["requested_url", "final_url", "content_type", "received_bytes", "failure"] {
            projection[key] = result[key].clone();
        }
        if result["body_complete"] == true {
            projection["retrieved_object"] = result["reference"].clone();
        }
    }
    if body["tool"] == "web.search" {
        for key in ["query", "engine", "result_count", "bot_challenge_detected"] {
            if !result[key].is_null() {
                projection[key] = result[key].clone();
            }
        }
        if result["reference"].is_string() {
            projection["retrieved_object"] = result["reference"].clone();
        }
    }
    if body["tool"] == "web.browse" {
        for key in [
            "requested_url",
            "final_url",
            "title",
            "http_status",
            "text_bytes",
            "link_count",
            "screenshot_reference",
            "bot_challenge_detected",
        ] {
            if !result[key].is_null() {
                projection[key] = result[key].clone();
            }
        }
        if result["reference"].is_string() {
            projection["retrieved_object"] = result["reference"].clone();
        }
    }
    if body["tool"] == "asset.feedback" {
        for key in [
            "reference",
            "asset",
            "kind",
            "recipient",
            "recipient_kind",
            "experience",
        ] {
            if !result[key].is_null() {
                projection[key] = result[key].clone();
            }
        }
    }
    if matches!(body["tool"].as_str(), Some("command.run" | "command.local")) {
        let run = &result["result"];
        projection["receipt"] = result["receipt"].clone();
        if let Some(launcher) = run["host"].get("launcher") {
            projection["local_launcher"] = launcher.clone();
        }
        if let Some(mode) = run["host"].get("directory_mode") {
            projection["directory_mode"] = mode.clone();
        }
        if run["host"]["directory_mode"] == "workspace"
            && run["files_supplied"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
        {
            projection["project_inputs"] = run["files_supplied"].clone();
        }
        for key in [
            "installation",
            "argv0",
            "arguments",
            "started",
            "finished",
            "success",
            "receiving",
            "exit_code",
            "signal",
            "timed_out",
            "cancelled",
            "process_started",
            "error",
            "stdout",
            "stderr",
            "outputs",
            "missing_outputs",
        ] {
            projection[key] = run[key].clone();
        }
        projection["program"] = run["argv0"].clone();
        if projection["elapsed_milliseconds"].is_null() {
            if let (Some(started), Some(finished)) =
                (run["started"].as_i64(), run["finished"].as_i64())
            {
                projection["elapsed_milliseconds"] =
                    json!(((finished - started).max(0) * 1000) as u64);
            }
        }
    } else if body["tool"] == "host.command"
        || (body["tool"] == "host.start" && body["phase"] == "terminal")
    {
        for key in ["exit_code", "signal", "timed_out", "process_started"] {
            if !outcome[key].is_null() {
                projection[key] = outcome[key].clone();
            }
        }
        if !outcome["succeeded"].is_null() {
            projection["success"] = outcome["succeeded"].clone();
        }
        if let Some(dir) = outcome
            .get("working_directory")
            .filter(|v| !v.is_null())
            .or_else(|| result.get("working_directory").filter(|v| !v.is_null()))
        {
            projection["working_directory"] = dir.clone();
        }
        let input = &result["input"];
        if let Some(cmd) = result
            .get("command")
            .filter(|v| !v.is_null())
            .or_else(|| input.get("command").filter(|v| !v.is_null()))
        {
            projection["command"] = cmd.clone();
        }
        if let Some(argv0) = result
            .get("argv0")
            .filter(|v| !v.is_null())
            .or_else(|| input.get("argv0").filter(|v| !v.is_null()))
            .or_else(|| result.get("program").filter(|v| !v.is_null()))
            .or_else(|| input.get("program").filter(|v| !v.is_null()))
        {
            projection["argv0"] = argv0.clone();
            if projection["program"].is_null() {
                projection["program"] = argv0.clone();
            }
        }
        if let Some(args) = result
            .get("arguments")
            .filter(|v| !v.is_null())
            .or_else(|| input.get("arguments").filter(|v| !v.is_null()))
            .or_else(|| result.get("args").filter(|v| !v.is_null()))
            .or_else(|| input.get("args").filter(|v| !v.is_null()))
        {
            projection["arguments"] = args.clone();
        }
        for stream in ["stdout", "stderr"] {
            let cap = &outcome[stream];
            let raw = &result["raw_logs"][stream];
            if cap.is_object() || raw.is_object() {
                let mut summary = serde_json::Map::new();
                if let Some(bytes) = cap
                    .get("bytes_observed")
                    .and_then(Value::as_u64)
                    .or_else(|| raw.get("bytes").and_then(Value::as_u64))
                {
                    summary.insert("bytes".into(), json!(bytes));
                    summary.insert("bytes_observed".into(), json!(bytes));
                }
                if let Some(complete) = cap.get("capture_complete").and_then(Value::as_bool) {
                    summary.insert("capture_complete".into(), json!(complete));
                }
                if let Some(obj) = raw
                    .get("reference")
                    .or_else(|| raw.get("object"))
                    .and_then(Value::as_str)
                {
                    summary.insert("object".into(), json!(obj));
                }
                if !summary.is_empty() {
                    projection[stream] = Value::Object(summary);
                }
            }
        }
    }
    if body["tool"]=="geometry.render" {
        for key in ["source","mesh","geometry","installation","compiler_version","diagnostics","warnings","errors","parameters"] {
            projection[key]=result[key].clone();
        }
    }
    if body["tool"] == "document.render_pdf" && !problem && result["success"] == true {
        if let Some(digest) = result["image_blob"].as_str() {
            if result["reference"] == format!("object:{digest}") && result["mime"] == "image/png" {
                projection["page_image"] = result["reference"].clone();
            }
        }
    }
    Ok(projection)
}
pub(in crate::desktop::neural) fn preview_bytes(db:&Connection,digest:&str)->neural::Result<(Vec<u8>,bool)> {
    let bytes=store::bytes(db,digest)?;
    match neural::provider_evidence::historical_view(db,digest,&bytes)? {
        Some(metadata)=>Ok((serde_json::to_vec_pretty(&metadata)?,true)),
        None=>Ok((bytes,false)),
    }
}

fn verify_source_file(db: &Connection, source: &str, name: &str, object: &str, length: usize) -> neural::Result<()> {
    let digest = object.strip_prefix("object:").ok_or_else(|| neural::failure("Expected an exact file object"))?;
    let contains = |files: &Value| {
        files.as_array().into_iter().flatten()
            .any(|file| file["name"] == name && file["reference"] == object
                && file["sha256"] == digest && file["bytes"].as_u64() == Some(length as u64))
    };
    let found = if source.starts_with("experience:") {
        let record = neural::context::read(db, source, None, None)?;
        let event = &record["record"];
        event["reference"] == source && event["invocation"].is_null()
            && matches!(event["kind"].as_str(), Some("user_message" | "requirements_amended"))
            && contains(&event["body"]["attachments"])
    } else {
        let record = store::exact(db, source)?;
        record.reference.handle() == source && match record.reference.kind.as_str() {
            "work" => contains(&record.body["materials"]) ||
                record.body["amendments"].as_array().into_iter().flatten()
                    .any(|change| contains(&change["attachments"])),
            "human_request" => contains(&record.body["last_report"]["attachments"]),
            "project_view" => record.body["files"].as_array().into_iter().flatten().any(|f|
                f["path"] == name && f["reference"] == object && f["bytes"].as_u64() == Some(length as u64)),
            _ => false,
        }
    };
    if !found {
        return Err(neural::failure("This revision does not contain the selected file under that name"));
    }
    Ok(())
}

pub(in crate::desktop::neural) fn preview_output(root: &Path, reference: &str, output: Option<&(String,String)>) -> neural::Result<Preview> {
    let db = open(root)?;
    let (bytes, name, mut metadata) = if let Some(digest) = reference.strip_prefix("object:") {
        let (bytes, projected) = preview_bytes(&db, digest)?;
        let media:String=db.query_row("SELECT media FROM objects WHERE digest=?1",[digest],|row|row.get(0))?;
        let declared = media.split(';').next().unwrap_or_default();
        let format = if declared == "application/octet-stream" {
            neural::context::image_media(&bytes).unwrap_or(declared)
        } else { declared };
        let suffix = match format {
            "application/json"=>"json",
            "application/pdf"=>"pdf",
            "text/html" | "application/xhtml+xml"=>"html",
            "model/stl"=>"stl",
            "image/png"=>"png",
            "image/jpeg"=>"jpg",
            "image/gif"=>"gif",
            "image/webp"=>"webp",
            "text/plain"=>"txt",
            _ if bytes.len()>=84 && 84+50*u64::from(u32::from_le_bytes(bytes[80..84].try_into()?))==bytes.len() as u64=>"stl",
            _ if serde_json::from_slice::<Value>(&bytes).is_ok()=>"json",
            _=>"bin",
        };
        let mut metadata=json!({"reference":reference,"media":media,"format":suffix});
        if projected {metadata["view"]=json!("provider_receipt_metadata");}
        let name=if let Some((source,path))=output.filter(|(r,_)|
            r.starts_with("work:") || r.starts_with("experience:") || r.starts_with("human_request:") || r.starts_with("project_view:")) {
            if projected {
                return Err(neural::failure("This file is available only as a provider receipt metadata view"));
            }
            verify_source_file(&db, source, path, reference, bytes.len())?;
            metadata["path"]=json!(path);
            metadata["source_record"]=json!(source);
            metadata["bytes"]=json!(bytes.len());
            if source.starts_with("human_request:") {
                metadata["human_request"]=json!(source);
            }
            if let Some(media) = neural::context::image_media(&bytes) {
                metadata["media"]=json!(media);
                metadata["format"]=json!(media.trim_start_matches("image/"));
            } else if let Some(extension) = Path::new(path).extension().and_then(|ext| ext.to_str()) {
                metadata["format"]=json!(extension.to_ascii_lowercase());
            }
            Path::new(path).file_name().and_then(|part|part.to_str()).ok_or_else(||neural::failure("Missing attachment filename"))?.to_owned()
        } else if let Some((receipt,path))=output {
            let run=store::exact(&db,receipt)?;
            let role=["outputs","files_supplied"].into_iter().find(|&key|
                run.body[key].get(path).and_then(|file|file["object"].as_str())==Some(reference));
            if run.reference.kind!="command_run" || role.is_none() {
                return Err(neural::failure("This command receipt does not contain the selected bytes and filename"));
            }
            metadata["command_file_role"]=json!(role);
            metadata["command_name"]=run.body["argv0"].clone();
            metadata["command_origin"]=run.body["origin"].clone();
            metadata["command_actor"]=run.body["actor"].clone();
            metadata["command_exit"]=run.body["exit_code"].clone();
            metadata["path"]=json!(path);
            metadata["command_run"]=json!(receipt);
            Path::new(path).file_name().and_then(|part|part.to_str())
                .ok_or_else(||neural::failure("Command output has no filename"))?.to_owned()
        } else if projected {
            format!("receipt-{}-metadata.json", &digest[..12])
        } else {
            let name = format!("object-{}.{}",digest.chars().take(12).collect::<String>(),suffix);
            if matches!(suffix, "pdf" | "html") {
                metadata["path"] = json!(name);
            }
            name
        };
        (bytes,name,metadata)
    } else if reference.starts_with("experience:") {
        let observed = neural::context::read(&db,reference,None,None)?;
        (serde_json::to_vec_pretty(&observed["record"])?,"experience.json".into(),json!({"reference":reference,"kind":"experience"}))
    } else {
        let record = if reference.starts_with("package_review:") {
            neural::package_review::published_record(&db, reference)?
        } else { store::exact(&db, reference)? };
        if record.reference.kind == "asset" {
            let digest = record.body["blob"]
                .as_str()
                .ok_or_else(|| neural::failure("Artifact has no content"))?;
            let name = Path::new(record.body["path"].as_str().unwrap_or("artifact.bin"))
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let issued = output.filter(|(source, _)| source.starts_with("delivery:") || source.starts_with("human_request:"));
            let (bytes, projected) = if let Some((edition, path)) = issued {
                let file = neural::human_requests::Materials::open(&db, edition)?.read(reference)?;
                if file.path != *path || file.digest != digest {
                    return Err(neural::failure("The file differs from the selected package attachment."));
                }
                (file.bytes, false)
            } else { preview_bytes(&db, digest)? };
            let media: String = db.query_row("SELECT media FROM objects WHERE digest=?1", [digest], |r| r.get(0))?;
            let mut metadata=record.body;
            if let Some((edition, _)) = issued { metadata["package_edition"] = json!(edition); }
            metadata["media"] = json!(media);
            if projected { metadata["view"]=json!("provider_receipt_metadata"); }
            (bytes, name, metadata)
        } else {
            let mut metadata = json!({"reference":reference,"kind":record.reference.kind,
                "version":record.reference.revision,"record_digest":record.reference.digest,
                "owner":record.body["owner"]});
            if record.reference.kind == "job" {
                metadata["job"] = record.body.clone();
            } else if record.reference.kind == "control" {
                metadata["control"] = record.body.clone();
            }
            (
                store::bytes(&db, &record.reference.digest)?,
                format!("record-{}.json", &record.reference.digest[..12]),
                metadata,
            )
        }
    };
    db.execute_batch("COMMIT")?;
    let digest = ai_personas::store::sha256_bytes(&bytes);
    let directory = Arc::new(
        tempfile::Builder::new()
            .prefix("personas-preview-")
            .tempdir()?,
    );
    let name = if name.is_empty() { "artifact.bin" } else { &name };
    // A display/export name is not an original path or a source record. A
    // bare object, in particular, need not have had any filename in the input.
    metadata["preview_file"] = json!({"name":name,"sha256":digest});
    let path = directory.path().join(name);
    std::fs::write(&path, &bytes)?;
    Ok(Preview {
        directory,
        path,
        digest,
        metadata,
    })
}
