//! Give a persona a sense of how long its own current method has persisted.
//! Match tool names and order, not command arguments, purpose or quality. Keep
//! older result bodies out of the input unless the persona selects them.
use crate::neural::{failure, store, truncate_utf8, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn names(decision: &Value) -> Result<Vec<&str>> {
    decision["operations"]
        .as_array()
        .ok_or_else(|| failure("Missing accepted operations"))?
        .iter()
        .map(|o| {
            o["tool"]
                .as_str()
                .ok_or_else(|| failure("Missing accepted tool name"))
        })
        .collect()
}

pub(super) fn observe(
    db: &Connection,
    work: &str,
    actor: &str,
    prior: &Value,
    decision: &Value,
    response: &str,
) -> Result<Value> {
    let tools = json!(names(decision)?);
    let preceding = &prior["data"]["decision_continuity"]["same_tool_sequence"];
    let mut count = 1u64;
    let first = |r: &str, d: &Value| json!({"response":format!("object:{r}"),"continuation":d["continuation"]});
    let mut start = first(response, decision);
    if !preceding.is_null() {
        // Prepared from the last accepted choice, not from a proposal still in flight.
        if preceding["tools"] == tools {
            count += preceding["accepted_decisions"]
                .as_u64()
                .ok_or_else(|| failure("Missing accepted sequence length"))?;
            start = preceding["first"].clone();
        }
    } else {
        // A listener can attach to already-running work. Reconstruct the actual
        // suffix once; subsequent inputs extend or reset the recorded observation.
        let mut q = db.prepare("SELECT response,snapshot FROM invocations WHERE work=?1 AND actor=?2 AND state='accepted' AND response IS NOT NULL ORDER BY rowid DESC LIMIT -1 OFFSET 1")?;
        let mut rows = q.query(params![work, actor])?;
        while let Some(row) = rows.next()? {
            let r: String = row.get(0)?;
            let d: Value = store::object(db, &r)?;
            if tools != json!(names(&d)?) {
                break;
            }
            let s: Value = store::object(db, &row.get::<_, String>(1)?)?;
            if s["model"].is_null() {
                break;
            }
            count += 1;
            start = first(&r, &d);
        }
    }
    // A receipt that informed the previous choice can be combined with a new
    // observation without rerunning either operation or replaying its contents.
    let pointers = prior["data"]["new_events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            if e["kind"] != "tool_result" || e["body"]["context"] != "complete" {
                return None;
            }
            let result = e["body"]["result"].as_str()?;
            let mut item = json!({"tool":e["body"]["tool"],"result":result});
            for stream in ["stdout", "stderr"] {
                let output = &e["supplied_result"]["result"][stream];
                if output["bytes"].as_u64().is_some_and(|n| n > 0) {
                    if let Some(object) = output["object"].as_str() {
                        item[stream] = json!(object);
                    }
                }
            }
            Some(item)
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"tools":tools,"accepted_decisions":count,"first":start,"results_available_to_previous_decision":pointers,
        "meaning":"Consecutive accepted decisions of yours here with these tool names in this order. Arguments, reads, writes and consequences may differ. A receipt pointer is not its contents. No limit or quality verdict."}),
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::neural) struct StagnationReport {
    /// Consecutive recent accepted active-character decisions with no progress-making
    /// write/asset/delivery/web/message/reply action.
    pub stagnant_turns: u64,
    /// Consecutive recent accepted turns repeating near-identical `command.local` invocations.
    pub repeated_command_turns: u64,
    /// Consecutive recent accepted turns running ONLY web research tools (`web.browse`/`web.search`/`web.fetch`)
    /// without writing a workspace file, registering an asset, issuing a delivery, or replying.
    pub web_only_turns: u64,
    /// Consecutive recent accepted turns browsing/fetching the same normalized URL without synthesis.
    pub repeated_web_url_turns: u64,
    /// Most recent normalized URL observed in a web-only streak.
    pub last_web_url: Option<String>,
    /// Turns within `stagnant_turns` that invoked `command.local` (or `command.run`).
    pub command_local_turns: u64,
    /// Turns within `stagnant_turns` whose `command.local` invocations look read-only.
    pub read_only_command_turns: u64,
    /// Sorted distinct tool names observed across the stagnant streak.
    pub recent_tools: Vec<String>,
    /// Compact preview of the most recent `command.local` invocation in the streak.
    pub last_command_preview: Option<String>,
}

impl StagnationReport {
    pub(in crate::neural) fn effective_streak(&self) -> u64 {
        let base = self.stagnant_turns.max(self.repeated_command_turns);
        // Trigger stagnation on repeated same-URL browsing (>= 3) or prolonged web-only
        // research (>= 4) without any file write, asset registration, delivery, or reply.
        let web_streak = if self.repeated_web_url_turns >= 3 {
            self.repeated_web_url_turns.max(self.web_only_turns)
        } else if self.web_only_turns >= 4 {
            self.web_only_turns
        } else {
            0
        };
        base.max(web_streak)
    }
}

fn is_progress_making_tool(tool: &str) -> bool {
    matches!(
        tool,
        "workspace.write"
            | "workspace.edit"
            | "workspace.bundle"
            | "asset.register"
            | "asset.import"
            | "asset.save"
            | "asset.organize"
            | "result.deliver"
            | "result.review"
            | "work.outcome"
            | "web.search"
            | "web.browse"
            | "web.fetch"
            | "peer.message"
            | "peer.invite"
            | "peer.respond"
            | "work.propose_agreement"
            | "work.agreement_position"
            | "work.handoff"
            | "work.assume"
            | "work.request"
            | "work.respond"
            | "work.commitment"
            | "work.leave"
            | "human.request"
            | "human.issue_packet"
            | "human.withdraw"
            | "document.print_html"
            | "geometry.render"
            | "geometry.install"
            | "command.install"
            | "persona.patch"
            | "persona.assess"
            | "development.update"
            | "development.close"
            | "relationship.record"
            | "relationship.retire"
    )
}

fn is_progress_making_decision(decision: &Value) -> bool {
    if decision["reply"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if decision["next_model"]["kind"]
        .as_str()
        .is_some_and(|k| k != "preserve")
    {
        return true;
    }
    if decision["persona_maintenance"]["kind"].as_str() == Some("trial") {
        return true;
    }
    decision["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|op| op["tool"].as_str())
        .any(is_progress_making_tool)
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_read_only_command_word(word: &str) -> bool {
    matches!(
        word,
        "cd" | "ls"
            | "cat"
            | "head"
            | "tail"
            | "wc"
            | "stat"
            | "file"
            | "pwd"
            | "find"
            | "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "tree"
            | "du"
            | "df"
            | "which"
            | "type"
            | "command"
            | "env"
            | "printenv"
            | "ps"
            | "uname"
            | "realpath"
            | "readlink"
            | "dirname"
            | "basename"
            | "echo"
            | "printf"
            | "test"
            | "["
            | "sort"
            | "uniq"
            | "cut"
            | "tr"
            | "awk"
            | "nl"
            | "diff"
            | "cmp"
            | "md5sum"
            | "sha256sum"
            | "true"
            | "false"
            | "less"
            | "more"
    )
}

fn command_looks_read_only(program: &str, args: &[&str], stdin_text: &str) -> bool {
    let prog_base = program
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if prog_base.is_empty() {
        return false;
    }
    if matches!(prog_base.as_str(), "sh" | "bash" | "zsh" | "dash") {
        let mut script: Option<&str> = None;
        let mut idx = 0;
        while idx + 1 < args.len() {
            let flag = args[idx];
            if flag.starts_with('-') && !flag.starts_with("--") && flag.contains('c') {
                script = Some(args[idx + 1]);
                break;
            }
            idx += 1;
        }
        let script = match script {
            Some(s) if !s.trim().is_empty() => s,
            _ if !stdin_text.trim().is_empty() => stdin_text,
            _ => return false,
        };
        let sanitized = script
            .replace("2>/dev/null", " ")
            .replace("2>&1", " ")
            .replace("1>&2", " ")
            .replace(">/dev/null", " ");
        if sanitized.contains('>') {
            return false;
        }
        let normalized_sep = sanitized.replace("&&", "\n").replace("||", "\n");
        let mut saw_segment = false;
        for raw_seg in normalized_sep.split([';', '|', '\n']) {
            let seg = raw_seg.trim();
            if seg.is_empty() {
                continue;
            }
            let mut tokens = seg.split_whitespace().peekable();
            while let Some(&tok) = tokens.peek() {
                let is_env_assign =
                    tok.contains('=') && !tok.starts_with('=') && !tok.starts_with('-');
                if is_env_assign || tok == "env" {
                    tokens.next();
                } else {
                    break;
                }
            }
            let Some(raw_cmd) = tokens.next() else {
                continue;
            };
            let cmd = raw_cmd
                .trim_start_matches(['(', '!', '{'])
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if cmd.is_empty() {
                continue;
            }
            saw_segment = true;
            let rest: Vec<&str> = tokens.collect();
            if cmd == "sed" {
                if rest
                    .iter()
                    .any(|t| t.starts_with("-i") || *t == "--in-place")
                {
                    return false;
                }
                continue;
            }
            if cmd == "find" {
                if rest
                    .iter()
                    .any(|t| matches!(*t, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir"))
                {
                    return false;
                }
                continue;
            }
            if cmd == "git" {
                let sub = rest.iter().copied().find(|t| !t.starts_with('-'));
                if !matches!(
                    sub,
                    Some("status" | "log" | "diff" | "show" | "branch" | "rev-parse" | "ls-files")
                ) {
                    return false;
                }
                continue;
            }
            if !is_read_only_command_word(&cmd) {
                return false;
            }
        }
        return saw_segment;
    }

    if prog_base == "find" {
        return !args
            .iter()
            .any(|t| matches!(*t, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir"));
    }
    if prog_base == "sed" {
        return !args
            .iter()
            .any(|t| t.starts_with("-i") || *t == "--in-place");
    }
    if prog_base == "git" {
        let sub = args.iter().copied().find(|t| !t.starts_with('-'));
        return matches!(
            sub,
            Some("status" | "log" | "diff" | "show" | "branch" | "rev-parse" | "ls-files")
        );
    }
    is_read_only_command_word(&prog_base)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommandSig {
    normalized: String,
    preview: String,
    read_only: bool,
}

fn command_local_signatures(decision: &Value) -> Vec<CommandSig> {
    let mut sigs = Vec::new();
    for op in decision["operations"].as_array().into_iter().flatten() {
        if op["tool"].as_str() != Some("command.local") {
            continue;
        }
        let input = &op["input"];
        let program = input["program"].as_str().unwrap_or("").trim();
        let args: Vec<&str> = input["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let stdin_text = input["stdin_text"].as_str().unwrap_or("");
        let mut combined = String::from(program);
        for arg in &args {
            if !combined.is_empty() {
                combined.push(' ');
            }
            combined.push_str(arg);
        }
        if !stdin_text.trim().is_empty() {
            if !combined.is_empty() {
                combined.push(' ');
            }
            combined.push_str(stdin_text);
        }
        let collapsed = collapse_ws(&combined);
        let preview = if collapsed.len() > 120 {
            format!("{}...", truncate_utf8(&collapsed, 117))
        } else {
            collapsed.clone()
        };
        let normalized = collapsed.to_ascii_lowercase();
        let read_only = command_looks_read_only(program, &args, stdin_text);
        sigs.push(CommandSig {
            normalized,
            preview,
            read_only,
        });
    }
    sigs
}

fn command_tokens(normalized: &str) -> BTreeSet<&str> {
    normalized
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '&' | '|' | '(' | ')' | '{' | '}')
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn commands_near_identical(a: &CommandSig, b: &CommandSig) -> bool {
    if a.normalized.is_empty() || b.normalized.is_empty() {
        return false;
    }
    if a.normalized == b.normalized {
        return true;
    }
    let a_tokens = command_tokens(&a.normalized);
    let b_tokens = command_tokens(&b.normalized);
    if a_tokens.len() >= 2 && b_tokens.len() >= 2 {
        let inter = a_tokens.intersection(&b_tokens).count();
        let union = a_tokens.len() + b_tokens.len() - inter;
        if union > 0 && inter * 10 >= union * 7 {
            return true;
        }
    }
    if a.read_only && b.read_only {
        let shares_file_path = a_tokens.iter().any(|t| {
            t.len() >= 4
                && !t.starts_with('-')
                && (t.contains('/') || t.contains('.'))
                && b_tokens.contains(t)
        });
        if shares_file_path {
            return true;
        }
    }
    false
}

fn is_web_research_tool(tool: &str) -> bool {
    matches!(tool, "web.search" | "web.browse" | "web.fetch")
}

fn is_synthesis_or_social_decision(decision: &Value) -> bool {
    if decision["reply"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if decision["next_model"]["kind"]
        .as_str()
        .is_some_and(|k| k != "preserve")
    {
        return true;
    }
    if decision["persona_maintenance"]["kind"].as_str() == Some("trial") {
        return true;
    }
    decision["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|op| op["tool"].as_str())
        .any(|tool| is_progress_making_tool(tool) && !is_web_research_tool(tool))
}

fn web_urls_in_decision(decision: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    for op in decision["operations"].as_array().into_iter().flatten() {
        let Some(tool) = op["tool"].as_str() else {
            continue;
        };
        if matches!(tool, "web.browse" | "web.fetch") {
            if let Some(raw) = op["input"]["url"].as_str() {
                let trimmed = raw.trim().trim_end_matches('/').to_ascii_lowercase();
                let norm = trimmed
                    .replace("://www.", "://");
                if !norm.is_empty() && !urls.contains(&norm) {
                    urls.push(norm);
                }
            }
        }
    }
    urls
}

/// Pure analyzer over recent accepted active-character decisions ordered newest first.
pub(in crate::neural) fn analyze_decisions(decisions_newest_first: &[Value]) -> StagnationReport {
    let mut report = StagnationReport::default();
    if decisions_newest_first.is_empty() {
        return report;
    }

    let mut seen_tools = BTreeSet::new();
    for dec in decisions_newest_first {
        if is_progress_making_decision(dec) {
            break;
        }
        report.stagnant_turns += 1;
        let sigs = command_local_signatures(dec);
        let has_command_run = dec["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|op| op["tool"].as_str() == Some("command.run"));
        if !sigs.is_empty() || has_command_run {
            report.command_local_turns += 1;
            if !sigs.is_empty() && sigs.iter().all(|s| s.read_only) {
                report.read_only_command_turns += 1;
            }
            if report.last_command_preview.is_none() {
                report.last_command_preview = sigs.first().map(|s| s.preview.clone());
            }
        }
        for op in dec["operations"].as_array().into_iter().flatten() {
            if let Some(tool) = op["tool"].as_str() {
                seen_tools.insert(tool.to_owned());
            }
        }
    }

    // Track prolonged web-research-only streaks (especially re-browsing the same URL)
    // with zero file writes, asset registrations, deliveries, or communication.
    let mut web_tools_seen = BTreeSet::new();
    for dec in decisions_newest_first {
        if is_synthesis_or_social_decision(dec) {
            break;
        }
        let ops = dec["operations"].as_array();
        let has_web = ops
            .into_iter()
            .flatten()
            .filter_map(|op| op["tool"].as_str())
            .any(is_web_research_tool);
        if !has_web {
            break;
        }
        report.web_only_turns += 1;
        for op in ops.into_iter().flatten() {
            if let Some(tool) = op["tool"].as_str() {
                web_tools_seen.insert(tool.to_owned());
            }
        }
    }
    let latest_urls = web_urls_in_decision(&decisions_newest_first[0]);
    if !latest_urls.is_empty() && !is_synthesis_or_social_decision(&decisions_newest_first[0]) {
        report.repeated_web_url_turns = 1;
        report.last_web_url = Some(latest_urls[0].clone());
        for dec in &decisions_newest_first[1..] {
            if is_synthesis_or_social_decision(dec) {
                break;
            }
            let urls = web_urls_in_decision(dec);
            if urls.iter().any(|u| latest_urls.contains(u)) {
                report.repeated_web_url_turns += 1;
            } else {
                break;
            }
        }
    }
    if seen_tools.is_empty() && report.web_only_turns >= 3 {
        seen_tools = web_tools_seen;
    }
    report.recent_tools = seen_tools.into_iter().collect();

    let latest_sigs = command_local_signatures(&decisions_newest_first[0]);
    if !latest_sigs.is_empty() && !is_progress_making_decision(&decisions_newest_first[0]) {
        report.repeated_command_turns = 1;
        if report.last_command_preview.is_none() {
            report.last_command_preview = Some(latest_sigs[0].preview.clone());
        }
        for dec in &decisions_newest_first[1..] {
            if is_progress_making_decision(dec) {
                break;
            }
            let sigs = command_local_signatures(dec);
            if sigs.is_empty() {
                break;
            }
            let matches = latest_sigs
                .iter()
                .any(|ls| sigs.iter().any(|s| commands_near_identical(ls, s)));
            if matches {
                report.repeated_command_turns += 1;
            } else {
                break;
            }
        }
    }

    report
}

pub(in crate::neural) fn observe_stagnation(
    db: &Connection,
    work: &str,
    actor: &str,
) -> Result<StagnationReport> {
    let rows = {
        let mut stmt = db.prepare_cached(
            "SELECT response, snapshot FROM invocations
             WHERE work=?1 AND actor=?2 AND state='accepted' AND response IS NOT NULL
             ORDER BY rowid DESC LIMIT 20",
        )?;
        let out = stmt
            .query_map(params![work, actor], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    let mut decisions = Vec::with_capacity(rows.len());
    for (resp_digest, snap_digest) in rows {
        let snap: Value = store::object(db, &snap_digest)?;
        if snap["model"].is_null() {
            break;
        }
        let dec: Value = store::object(db, &resp_digest)?;
        decisions.push(dec);
    }
    Ok(analyze_decisions(&decisions))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::neural) fn build_stagnation_notice(
    report: &StagnationReport,
    is_task: bool,
    deliveries_count: usize,
    your_user_replies_count: u64,
    room_user_replies_count: u64,
    registered_assets_count: i64,
    workspace_files: &[String],
    registered_asset_paths: &BTreeSet<String>,
    recent_workspace_objects: &BTreeMap<String, String>,
) -> Option<Value> {
    let streak = report.effective_streak();
    if streak < 3 {
        return None;
    }
    let severity = if streak >= 5 { "urgent" } else { "caution" };
    let unregistered_sample: Vec<String> = if is_task {
        workspace_files
            .iter()
            .filter(|path| {
                let norm = path.trim_start_matches("./");
                registered_assets_count == 0
                    || !registered_asset_paths
                        .iter()
                        .any(|reg| reg.trim_start_matches("./") == norm)
            })
            .take(5)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let unregistered_workspace_files_present = !unregistered_sample.is_empty();
    let lookup_recent_object = |path: &str| -> Option<&str> {
        let norm = path.trim_start_matches("./");
        recent_workspace_objects
            .get(path)
            .or_else(|| recent_workspace_objects.get(norm))
            .map(String::as_str)
    };
    let tools_list = if report.recent_tools.is_empty() {
        "no tools".to_owned()
    } else {
        report.recent_tools.join(", ")
    };

    let is_web_loop = report.stagnant_turns == 0
        && report.repeated_command_turns == 0
        && (report.repeated_web_url_turns >= 3 || report.web_only_turns >= 4);
    let mut summary = if is_web_loop {
        if let Some(url) = &report.last_web_url {
            format!(
                "You have spent {} consecutive turns running web research ({tools_list}, including {} consecutive visits to {url}) without writing a workspace file, registering an asset, issuing a delivery (deliveries == {deliveries_count}), or sending a reply to the human (your user replies: {your_user_replies_count}). Stop re-browsing the same page and synthesize the verified data you already collected into a concrete artifact and delivery.",
                report.web_only_turns, report.repeated_web_url_turns
            )
        } else {
            format!(
                "You have spent {} consecutive turns running web research ({tools_list}) without writing a workspace file, registering an asset, issuing a delivery (deliveries == {deliveries_count}), or sending a reply to the human (your user replies: {your_user_replies_count}). Synthesize the verified data you already collected into a concrete workspace artifact, delivery, and concise user reply.",
                report.web_only_turns
            )
        }
    } else if report.command_local_turns > 0 {
        format!(
            "You have run {streak} consecutive accepted turns using {tools_list} ({} command.local, {} read-only inspection) without creating/editing a file, registering/importing an asset, issuing a delivery, running web.search/web.browse/web.fetch, or messaging the user or peers.",
            report.command_local_turns, report.read_only_command_turns
        )
    } else {
        format!(
            "You have spent {streak} consecutive accepted turns on read-only inspection ({tools_list}) without creating/editing a file, registering/importing an asset, issuing a delivery, running web.search/web.browse/web.fetch, or messaging the user or peers."
        )
    };
    if is_task && unregistered_workspace_files_present && deliveries_count == 0 {
        let sample_str = unregistered_sample
            .iter()
            .map(|path| match lookup_recent_object(path) {
                Some(obj) => format!("{path} ({obj})"),
                None => path.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        if your_user_replies_count == 0 && room_user_replies_count == 0 {
            summary.push_str(&format!(
                " Unregistered workspace files already exist on disk ({sample_str}) while deliveries == 0 and user_replies == 0. Files on disk are NOT delivered to the human until registered/imported as asset:* handles and issued via result.deliver (with a concise top-level reply)."
            ));
        } else {
            summary.push_str(&format!(
                " Unregistered workspace files already exist on disk ({sample_str}) while deliveries == 0 (your user replies: {your_user_replies_count}, room user replies: {room_user_replies_count}). Register/import them as asset:* handles and issue result.deliver to deliver them."
            ));
        }
    }
    if streak >= 5 {
        summary.push_str(
            " URGENT: break this repetition on THIS turn rather than repeating another read-only inspection with continuation \"ready\".",
        );
    }

    let mut options = if is_web_loop {
        Vec::new()
    } else {
        vec![
            "Gather fresh external evidence using web.search, web.browse, or web.fetch instead of re-reading existing local files.".to_owned(),
        ]
    };
    if is_task {
        if let Some((path, obj)) = unregistered_sample
            .iter()
            .find_map(|path| lookup_recent_object(path).map(|obj| (path.as_str(), obj)))
        {
            options.push(format!(
                "Publish and deliver work to the human NOW: register directly via asset.register(id:\"a1\", reference:\"{obj}\", path:\"{path}\", cues:[...]) (with asset_maintenance:{{\"kind\":\"change\",\"operations\":[\"a1\"],\"reason\":\"...\"}}) + result.deliver(id:\"d1\", artifacts:[\"$a1\"], ...), OR chain workspace.write(id:\"w1\", path:..., text:..., overwrite:true) -> asset.register(id:\"a1\", reference:\"$w1\", path:..., cues:[...]) -> result.deliver(id:\"d1\", artifacts:[\"$a1\"], ...), OR call asset.import on an existing workspace file — and include a concise top-level reply summarizing findings and deliverables."
            ));
        } else {
            options.push(
                "Publish and deliver work to the human NOW: chain workspace.write(id:\"w1\", path:..., text:..., overwrite:true) -> asset.register(id:\"a1\", reference:\"$w1\", path:..., cues:[...]) (with asset_maintenance:{\"kind\":\"change\",\"operations\":[\"a1\"],\"reason\":\"...\"}) -> result.deliver(artifacts:[\"$a1\"], ...), OR call asset.import on an existing workspace file and pass its returned asset:<id>@1 to result.deliver on the next turn — and include a concise top-level reply summarizing findings and deliverables.".to_owned(),
            );
        }
    }
    options.push(
        "Coordinate with peers directly via peer.message (share findings, request review, or divide remaining work).".to_owned(),
    );
    options.push(
        "If no further autonomous work is warranted right now, choose continuation \"wait\" (with on_events: [\"user_message\", \"peer_message\"]) or \"stop\" instead of looping with \"ready\".".to_owned(),
    );

    let mut notice = json!({
        "severity": severity,
        "consecutive_stagnant_turns": report.stagnant_turns,
        "consecutive_repeated_command_turns": report.repeated_command_turns,
        "consecutive_web_only_turns": report.web_only_turns,
        "consecutive_repeated_web_url_turns": report.repeated_web_url_turns,
        "command_local_turns": report.command_local_turns,
        "read_only_command_turns": report.read_only_command_turns,
        "recent_tools": report.recent_tools,
        "deliveries_count": deliveries_count,
        "your_user_replies_count": your_user_replies_count,
        "room_user_replies_count": room_user_replies_count,
        "registered_assets_count": registered_assets_count,
        "unregistered_workspace_files_present": unregistered_workspace_files_present,
        "summary": summary,
        "options": options,
    });
    if let Some(url) = &report.last_web_url {
        notice["last_web_url"] = json!(url);
    }
    if let Some(preview) = &report.last_command_preview {
        notice["last_command_preview"] = json!(preview);
    }
    if !unregistered_sample.is_empty() {
        notice["unregistered_workspace_file_sample"] = json!(unregistered_sample);
    }
    Some(notice)
}
