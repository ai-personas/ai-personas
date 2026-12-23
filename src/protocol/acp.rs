//! Outbound Delegated Workcell drivers (`agy acp`, `agy usage --json`, `codex-acp`,
//! `claude -p --output-format stream-json --verbose --mcp-config`) with strict process-group
//! isolation (`process_group(0)`) and zero-token quota telemetry.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

/// Zero-token Google Antigravity quota snapshot parsed from `agy usage --json` (v1.5.22+).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AntigravityUsageSnapshot {
    pub available: bool,
    pub remaining_fraction: Option<f64>,
    pub reset_at_unix: Option<u64>,
    pub raw: Value,
}

fn resolve_agy_bin() -> String {
    std::env::var("AGY_BIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agy".to_owned())
}

fn resolve_claude_bin() -> String {
    std::env::var("CLAUDE_BIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "claude".to_owned())
}

/// Probe `agy usage --json` without invoking the LLM prompt runner (`agy -p`), bounded by a 3s timeout.
pub fn probe_antigravity_usage_zero_token() -> Result<AntigravityUsageSnapshot, String> {
    let agy_bin = resolve_agy_bin();
    let mut cmd = Command::new(&agy_bin);
    cmd.args(["usage", "--json"])
        .env_clear()
        .envs(crate::host_command::command_environment())
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("antigravity CLI (`{agy_bin}`) not found in PATH")
        } else {
            format!("failed to run `{agy_bin} usage --json`: {e}")
        }
    })?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("`{agy_bin} usage --json` timed out after 3s"));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => return Err(format!("failed waiting on `{agy_bin} usage --json`: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed reading `{agy_bin} usage --json` output: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let suffix = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Err(format!(
            "`{agy_bin} usage --json` exited with status {}{suffix}",
            out.status
        ));
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("invalid JSON from `agy usage --json`: {e}"))?;
    let remaining_fraction = val
        .get("remainingFraction")
        .or_else(|| val.get("remaining_fraction"))
        .and_then(Value::as_f64);
    let reset_at_unix = val
        .get("resetAtUnix")
        .or_else(|| val.get("reset_at_unix"))
        .and_then(Value::as_u64);
    Ok(AntigravityUsageSnapshot {
        available: true,
        remaining_fraction,
        reset_at_unix,
        raw: val,
    })
}

/// Generate a per-task loopback MCP callback config JSON for `agy acp` (`.agents/mcp_config.json`)
/// or `claude -p --mcp-config <file>`, scoped to the task's CSPRNG lease token.
pub fn build_loopback_mcp_config(
    gateway_port: u16,
    lease_token: &str,
) -> Value {
    json!({
        "mcpServers": {
            "ai-personas": {
                "type": "http",
                "url": format!("http://127.0.0.1:{gateway_port}/mcp"),
                "headers": {
                    "Authorization": format!("Bearer {lease_token}")
                }
            }
        }
    })
}

/// Parsed diagnostic summary from `claude -p --output-format stream-json --verbose`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClaudeHeadlessReport {
    pub is_error: bool,
    pub mcp_server_errors: Vec<String>,
    pub final_result: Option<String>,
}

/// Inspect newline-delimited JSON events emitted by `claude -p --output-format stream-json --verbose`,
/// surfacing `system/init.mcp_server_errors` and `is_error` flags cleanly.
pub fn parse_claude_stream_json(ndjson: &str) -> ClaudeHeadlessReport {
    let mut report = ClaudeHeadlessReport::default();
    for line in ndjson.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("is_error").and_then(Value::as_bool) == Some(true) {
            report.is_error = true;
        }
        if val.get("type").and_then(Value::as_str) == Some("system")
            && val.get("subtype").and_then(Value::as_str) == Some("init")
        {
            if let Some(errs) = val.get("mcp_server_errors").and_then(Value::as_array) {
                for e in errs {
                    report.mcp_server_errors.push(e.to_string());
                }
            }
        }
        if val.get("type").and_then(Value::as_str) == Some("result") {
            if let Some(res) = val.get("result").and_then(Value::as_str) {
                report.final_result = Some(res.to_owned());
            }
        }
    }
    report
}

/// Build an isolated `Command` for `agy acp` (stdio JSON-RPC 2.0) in its own process group.
pub fn build_agy_acp_command(worktree_dir: &Path) -> Command {
    let mut cmd = Command::new(resolve_agy_bin());
    cmd.arg("acp")
        .current_dir(worktree_dir)
        .env_clear()
        .envs(crate::host_command::command_environment())
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::configure_process_group(&mut cmd);
    cmd
}

/// Build an isolated `Command` for `claude -p --output-format stream-json --verbose --include-partial-messages --mcp-config <file>`.
pub fn build_claude_workcell_command(
    worktree_dir: &Path,
    mcp_config_path: &Path,
    prompt: &str,
) -> Command {
    let mut cmd = Command::new(resolve_claude_bin());
    cmd.args([
        "-p",
        prompt,
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--allowedTools",
        "mcp__ai-personas__*,Read,Grep,Glob,WebSearch,WebFetch",
        "--mcp-config",
    ])
    .arg(mcp_config_path)
    .current_dir(worktree_dir)
    .env_clear()
    .envs(crate::host_command::command_environment())
    .env_remove("SSH_AUTH_SOCK")
    .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    crate::platform::configure_process_group(&mut cmd);
    cmd
}

fn env_bin_or(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// Write `<workspace_dir>/.agents/mcp_config.json` scoped to the task's CSPRNG lease token.
/// Populates both `serverUrl` and `url` fields for Antigravity, Claude, and Codex compatibility.
pub fn write_workspace_agents_mcp_config(
    workspace_dir: &Path,
    local_mcp_url: &str,
    lease_token: &str,
) -> Result<std::path::PathBuf, String> {
    let agents_dir = workspace_dir.join(".agents");
    std::fs::create_dir_all(&agents_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", agents_dir.display()))?;
    let config_path = agents_dir.join("mcp_config.json");
    let payload = json!({
        "mcpServers": {
            "ai-personas": {
                "type": "http",
                "serverUrl": local_mcp_url,
                "url": local_mcp_url,
                "headers": {
                    "Authorization": format!("Bearer {lease_token}")
                }
            }
        }
    });
    let serialized = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("failed to serialize mcp_config.json: {e}"))?;
    let contents = format!("{serialized}\n");
    let mut persisted = false;
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&agents_dir) {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(contents.as_bytes()).is_ok() && tmp.flush().is_ok() {
            if tmp.persist(&config_path).is_ok() {
                persisted = true;
            }
        }
    }
    if !persisted {
        std::fs::write(&config_path, contents.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", config_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(config_path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpTransport {
    StdioAcp,
    CodexAppServer,
    ClaudeHeadless,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpAgentDescriptor {
    pub id: String,
    pub display_name: String,
    pub transport: AcpTransport,
    pub bin: String,
    pub args: Vec<String>,
    pub resolved_path: Option<std::path::PathBuf>,
    pub installed: bool,
    pub custom: bool,
}

impl AcpAgentDescriptor {
    pub fn custom(
        id: impl Into<String>,
        display_name: impl Into<String>,
        bin: impl Into<String>,
        args: Vec<String>,
        transport: AcpTransport,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            transport,
            bin: bin.into(),
            args,
            resolved_path: None,
            installed: false,
            custom: true,
        }
    }

    pub fn build_command(&self, worktree_dir: &Path) -> Command {
        let program = self
            .resolved_path
            .as_deref()
            .unwrap_or_else(|| Path::new(&self.bin));
        let mut cmd = Command::new(program);
        cmd.args(&self.args)
            .current_dir(worktree_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::configure_process_group(&mut cmd);
        cmd
    }
}

fn resolve_binary_in_dirs(bin: &str, dirs: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let bin_path = Path::new(bin);
    if bin_path.is_absolute() || bin.contains(std::path::MAIN_SEPARATOR) || bin.contains('/') {
        return crate::platform::is_executable_file(bin_path).then(|| bin_path.to_path_buf());
    }
    for dir in dirs {
        for cand in crate::platform::executable_candidates(dir, bin) {
            if crate::platform::is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

pub fn scan_installed_acp_agents() -> Vec<AcpAgentDescriptor> {
    let dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    scan_installed_acp_agents_in_dirs(&dirs, &[])
}

pub fn scan_installed_acp_agents_in_dirs(
    dirs: &[std::path::PathBuf],
    custom: &[AcpAgentDescriptor],
) -> Vec<AcpAgentDescriptor> {
    let mut results = Vec::with_capacity(4 + custom.len());

    let agy_bin = resolve_agy_bin();
    let agy_path = resolve_binary_in_dirs(&agy_bin, dirs);
    results.push(AcpAgentDescriptor {
        id: "antigravity".to_owned(),
        display_name: "Google Antigravity (agy acp)".to_owned(),
        transport: AcpTransport::StdioAcp,
        bin: agy_bin,
        args: vec!["acp".to_owned()],
        installed: agy_path.is_some(),
        resolved_path: agy_path,
        custom: false,
    });

    let codex_acp_bin = env_bin_or("CODEX_ACP_BIN", "codex-acp");
    if let Some(p) = resolve_binary_in_dirs(&codex_acp_bin, dirs) {
        results.push(AcpAgentDescriptor {
            id: "codex".to_owned(),
            display_name: "OpenAI Codex (codex-acp)".to_owned(),
            transport: AcpTransport::StdioAcp,
            bin: codex_acp_bin,
            args: Vec::new(),
            resolved_path: Some(p),
            installed: true,
            custom: false,
        });
    } else {
        let codex_bin = env_bin_or("CODEX_BIN", "codex");
        let codex_path = resolve_binary_in_dirs(&codex_bin, dirs);
        results.push(AcpAgentDescriptor {
            id: "codex".to_owned(),
            display_name: "OpenAI Codex (codex app-server)".to_owned(),
            transport: AcpTransport::CodexAppServer,
            bin: codex_bin,
            args: vec!["app-server".to_owned()],
            installed: codex_path.is_some(),
            resolved_path: codex_path,
            custom: false,
        });
    }

    let claude_acp_bin = env_bin_or("CLAUDE_AGENT_ACP_BIN", "claude-agent-acp");
    if let Some(p) = resolve_binary_in_dirs(&claude_acp_bin, dirs) {
        results.push(AcpAgentDescriptor {
            id: "claude".to_owned(),
            display_name: "Anthropic Claude (claude-agent-acp)".to_owned(),
            transport: AcpTransport::StdioAcp,
            bin: claude_acp_bin,
            args: Vec::new(),
            resolved_path: Some(p),
            installed: true,
            custom: false,
        });
    } else {
        let claude_bin = resolve_claude_bin();
        let claude_path = resolve_binary_in_dirs(&claude_bin, dirs);
        results.push(AcpAgentDescriptor {
            id: "claude".to_owned(),
            display_name: "Anthropic Claude (claude -p)".to_owned(),
            transport: AcpTransport::ClaudeHeadless,
            bin: claude_bin,
            args: vec![
                "-p".to_owned(),
                "--output-format".to_owned(),
                "stream-json".to_owned(),
                "--verbose".to_owned(),
            ],
            installed: claude_path.is_some(),
            resolved_path: claude_path,
            custom: false,
        });
    }

    let opencode_bin = env_bin_or("OPENCODE_BIN", "opencode");
    let opencode_path = resolve_binary_in_dirs(&opencode_bin, dirs);
    results.push(AcpAgentDescriptor {
        id: "opencode".to_owned(),
        display_name: "OpenCode (opencode acp)".to_owned(),
        transport: AcpTransport::StdioAcp,
        bin: opencode_bin,
        args: vec!["acp".to_owned()],
        installed: opencode_path.is_some(),
        resolved_path: opencode_path,
        custom: false,
    });

    for desc in custom {
        let mut entry = desc.clone();
        entry.custom = true;
        entry.resolved_path = resolve_binary_in_dirs(&entry.bin, dirs);
        entry.installed = entry.resolved_path.is_some();
        results.push(entry);
    }
    results
}

pub fn build_initialize_request(id: u64, client_name: &str, client_version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            },
            "clientInfo": { "name": client_name, "version": client_version }
        }
    })
}

pub fn build_initialized_notification() -> Value {
    json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })
}

pub fn build_auth_status_request(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "auth/status", "params": {} })
}

pub fn build_session_new_request(
    id: u64,
    cwd: &Path,
    local_mcp_url: &str,
    lease_token: Option<&str>,
) -> Value {
    let headers = match lease_token {
        Some(tok) => json!([{ "name": "Authorization", "value": format!("Bearer {tok}") }]),
        None => json!([]),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {
            "cwd": cwd.to_string_lossy(),
            "mcpServers": [{
                "type": "http",
                "name": "ai-personas",
                "serverUrl": local_mcp_url,
                "url": local_mcp_url,
                "headers": headers
            }]
        }
    })
}

pub fn build_set_model_config_request(id: u64, session_id: &str, model: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": { "sessionId": session_id, "configId": "model", "value": model }
    })
}

pub fn build_set_effort_or_speed_config_request(
    id: u64,
    session_id: &str,
    option_name: &str,
    value: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": { "sessionId": session_id, "configId": option_name, "value": value }
    })
}

pub fn build_session_prompt_request(id: u64, session_id: &str, prompt: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": prompt }]
        }
    })
}

const DEFAULT_MAX_ACP_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ACP_STDERR_TAIL_BYTES: usize = 8 * 1024;
const MAX_ACP_READ_TEXT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StdioAcpSessionConfig {
    pub client_name: String,
    pub client_version: String,
    pub request_timeout: std::time::Duration,
    pub prompt_timeout: std::time::Duration,
    pub max_line_bytes: usize,
    /// When `false` (default, matching `clientCapabilities.fs.readTextFile: false`),
    /// `fs/read_text_file` server->client calls return JSON-RPC `-32601`.
    pub allow_fs_read: bool,
    /// Optional cooperative cancellation flag polled during prompt execution.
    pub cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Default for StdioAcpSessionConfig {
    fn default() -> Self {
        Self {
            client_name: "ai-personas".to_owned(),
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
            request_timeout: std::time::Duration::from_secs(15),
            prompt_timeout: std::time::Duration::from_secs(900),
            max_line_bytes: DEFAULT_MAX_ACP_LINE_BYTES,
            allow_fs_read: false,
            cancel_flag: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcpPromptOutcome {
    pub session_id: String,
    pub result: Value,
    pub notifications: Vec<Value>,
}

fn is_path_confined_and_safe(worktree_root: &Path, raw_path: &str) -> Option<std::path::PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let candidate_raw = Path::new(trimmed);
    for comp in candidate_raw.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return None;
        }
    }
    let canonical_root = std::fs::canonicalize(worktree_root).ok()?;
    let joined = if candidate_raw.is_absolute() {
        candidate_raw.to_path_buf()
    } else {
        canonical_root.join(candidate_raw)
    };
    let canonical_target = std::fs::canonicalize(&joined).ok()?;
    let rel = canonical_target.strip_prefix(&canonical_root).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str) {
        return None;
    }
    Some(canonical_target)
}

fn is_location_safe_for_worktree(worktree_root: &Path, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let candidate = Path::new(trimmed);
    for comp in candidate.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return false;
        }
    }
    let Ok(canonical_root) = std::fs::canonicalize(worktree_root) else {
        return false;
    };
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    // For existing files, verify canonical target; for new files, verify nearest existing ancestor.
    let resolved = std::fs::canonicalize(&joined).ok().or_else(|| {
        let mut cur = joined.as_path();
        let mut suffix = Vec::new();
        while let Some(parent) = cur.parent() {
            if let Some(name) = cur.file_name() {
                suffix.push(name.to_os_string());
            }
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                let mut rebuilt = canon_parent;
                for part in suffix.into_iter().rev() {
                    rebuilt.push(part);
                }
                return Some(rebuilt);
            }
            cur = parent;
        }
        None
    });
    let Some(target) = resolved else {
        return false;
    };
    let Ok(rel) = target.strip_prefix(&canonical_root) else {
        return false;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    !crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str)
}

fn evaluate_acp_permission(params: Option<&Value>, worktree_root: &Path) -> bool {
    let Some(tool_call) = params.and_then(|p| p.get("toolCall").or_else(|| p.get("tool_call")))
    else {
        return false;
    };
    let kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // Always allow bounded `ai-personas` MCP callbacks.
    if title.contains("personas_claim_delegated_task")
        || title.contains("personas_consult_persona")
        || title.contains("personas_poll_consultation")
        || title.contains("personas_report_progress")
        || title.contains("personas_complete_task")
        || title.contains("ai-personas")
    {
        return true;
    }

    // Explicitly deny shell/terminal/delete/arbitrary execution by default.
    if matches!(
        kind.as_str(),
        "execute" | "command" | "terminal" | "shell" | "delete" | "remove"
    ) || title.contains("run_command")
        || title.contains("bash")
        || title.contains("terminal")
    {
        return false;
    }

    // Verify every declared file location stays strictly inside `worktree_root` and out of sensitive paths.
    if let Some(locs) = tool_call.get("locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(p) = loc.get("path").and_then(Value::as_str) {
                if !is_location_safe_for_worktree(worktree_root, p) {
                    return false;
                }
            }
        }
    }
    if let Some(raw_input) = tool_call.get("rawInput").or_else(|| tool_call.get("raw_input")) {
        for key in ["path", "file_path", "target_file", "TargetFile", "Path"] {
            if let Some(p) = raw_input.get(key).and_then(Value::as_str) {
                if !is_location_safe_for_worktree(worktree_root, p) {
                    return false;
                }
            }
        }
    }

    matches!(
        kind.as_str(),
        "read" | "search" | "fetch" | "web_search" | "edit" | "write" | "think" | "other"
    )
}

/// Async JSON-RPC 2.0 stdio client session for any `AcpAgentDescriptor` (`agy acp`, `codex-acp`, `claude-agent-acp`, `opencode acp`).
pub struct StdioAcpSession {
    child: tokio::process::Child,
    child_pid: Option<u32>,
    worktree_root: std::path::PathBuf,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
    stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    next_id: u64,
    session_id: Option<String>,
    current_model: Option<String>,
    available_models: Vec<String>,
    config: StdioAcpSessionConfig,
}

impl Drop for StdioAcpSession {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child_pid {
            if pid > 0 {
                // SAFETY: negative pid targets the isolated process group created with process_group(0).
                unsafe {
                    let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
        }
        let _ = self.child.start_kill();
    }
}

impl StdioAcpSession {
    pub fn spawn(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        config: StdioAcpSessionConfig,
    ) -> Result<Self, String> {
        let program = descriptor
            .resolved_path
            .as_deref()
            .unwrap_or_else(|| Path::new(&descriptor.bin));
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&descriptor.args)
            .current_dir(worktree_dir)
            .env_clear()
            .envs(crate::host_command::command_environment())
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        crate::platform::configure_tokio_no_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn ACP agent `{}`: {e}", descriptor.id))?;
        let child_pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for `{}`", descriptor.id))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture stdout for `{}`", descriptor.id))?;
        let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let tail = std::sync::Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut buf) = tail.lock() {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > MAX_ACP_STDERR_TAIL_BYTES {
                            let drop_len = buf.len() - MAX_ACP_STDERR_TAIL_BYTES;
                            buf.drain(..drop_len);
                        }
                    }
                }
            });
        }
        Ok(Self {
            child,
            child_pid,
            worktree_root: worktree_dir.to_path_buf(),
            stdin: Some(stdin),
            stdout: tokio::io::BufReader::new(stdout),
            stderr_tail,
            next_id: 1,
            session_id: None,
            current_model: None,
            available_models: Vec::new(),
            config,
        })
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn write_frame(&mut self, msg: &Value) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "ACP session stdin closed".to_owned())?;
        let mut line = serde_json::to_string(msg).map_err(|e| format!("ACP encode error: {e}"))?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("ACP write failed: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("ACP flush failed: {e}"))
    }

    fn format_stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .unwrap_or_default()
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
    ) -> Result<(Value, Vec<Value>), String> {
        self.read_response_with_updates(expected_id, limit, |_| {}).await
    }

    async fn read_response_with_updates<F>(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
        mut on_update: F,
    ) -> Result<(Value, Vec<Value>), String>
    where
        F: FnMut(&Value),
    {
        use tokio::io::AsyncBufReadExt;
        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut notifications = Vec::new();
        let mut raw = Vec::new();
        let res = tokio::time::timeout(limit, async {
            loop {
                raw.clear();
                let mut total = 0usize;
                loop {
                    let chunk = self
                        .stdout
                        .fill_buf()
                        .await
                        .map_err(|e| format!("ACP read failed: {e}"))?;
                    if chunk.is_empty() {
                        break;
                    }
                    let pos = chunk.iter().position(|&b| b == b'\n');
                    let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                    if total + take > max_bytes {
                        return Err(format!(
                            "ACP JSON-RPC frame exceeded max_line_bytes={max_bytes} waiting for id={expected_id}"
                        ));
                    }
                    raw.extend_from_slice(&chunk[..take]);
                    total += take;
                    self.stdout.consume(take);
                    if pos.is_some() {
                        break;
                    }
                }
                if total == 0 {
                    let status_note = match self.child.try_wait() {
                        Ok(Some(st)) => format!(" (exit {st})"),
                        _ => String::new(),
                    };
                    let stderr_note = self.format_stderr_tail();
                    let suffix = if stderr_note.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr_note}")
                    };
                    return Err(format!(
                        "ACP agent closed stdout before id={expected_id}{status_note}{suffix}"
                    ));
                }
                let line = std::str::from_utf8(&raw)
                    .map_err(|e| format!("non-UTF-8 ACP JSON-RPC frame: {e}"))?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => {
                        // Ignore non-JSON CLI banners/warnings on stdout rather than aborting the session.
                        if let Ok(mut buf) = self.stderr_tail.lock() {
                            buf.extend_from_slice(trimmed.as_bytes());
                            buf.push(b'\n');
                            if buf.len() > MAX_ACP_STDERR_TAIL_BYTES {
                                let drop_len = buf.len() - MAX_ACP_STDERR_TAIL_BYTES;
                                buf.drain(..drop_len);
                            }
                        }
                        continue;
                    }
                };
                if self
                    .config
                    .cancel_flag
                    .as_ref()
                    .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                {
                    return Err("ACP workcell cancelled by persona/operator".to_owned());
                }
                if msg.get("id").and_then(Value::as_u64) == Some(expected_id)
                    && msg.get("method").is_none()
                {
                    if let Some(err) = msg.get("error") {
                        return Err(format!("ACP RPC error (id={expected_id}): {err}"));
                    }
                    return Ok((msg.get("result").cloned().unwrap_or(Value::Null), notifications));
                }
                if let (Some(req_id), Some(method)) = (
                    msg.get("id").filter(|v| !v.is_null()).cloned(),
                    msg.get("method").and_then(Value::as_str),
                ) {
                    // Handle server->client ACP JSON-RPC requests strictly under scoped policy.
                    let reply = match method {
                        "session/request_permission" => {
                            let allow = evaluate_acp_permission(
                                msg.get("params"),
                                &self.worktree_root,
                            );
                            let options = msg
                                .get("params")
                                .and_then(|p| p.get("options"))
                                .and_then(Value::as_array);
                            let chosen = if allow {
                                options.and_then(|arr| {
                                    arr.iter()
                                        .find(|o| {
                                            o.get("kind").and_then(Value::as_str)
                                                == Some("allow_once")
                                        })
                                        .and_then(|o| {
                                            o.get("optionId")
                                                .or_else(|| o.get("option_id"))
                                                .and_then(Value::as_str)
                                        })
                                })
                            } else {
                                options.and_then(|arr| {
                                    arr.iter()
                                        .find(|o| {
                                            matches!(
                                                o.get("kind").and_then(Value::as_str),
                                                Some("reject_once" | "reject_always")
                                            )
                                        })
                                        .and_then(|o| {
                                            o.get("optionId")
                                                .or_else(|| o.get("option_id"))
                                                .and_then(Value::as_str)
                                        })
                                })
                            };
                            if let Some(opt_id) = chosen {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": {
                                        "outcome": {
                                            "outcome": "selected",
                                            "optionId": opt_id
                                        }
                                    }
                                })
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": {
                                        "outcome": {
                                            "outcome": "cancelled"
                                        }
                                    }
                                })
                            }
                        }
                        "fs/read_text_file" => {
                            if !self.config.allow_fs_read {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": {
                                        "code": -32601,
                                        "message": "fs/read_text_file disabled by clientCapabilities"
                                    }
                                })
                            } else {
                                let params = msg.get("params");
                                let path_str = params
                                    .and_then(|p| p.get("path"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let start_line = params
                                    .and_then(|p| p.get("line"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(1)
                                    .max(1) as usize;
                                let max_lines = params
                                    .and_then(|p| p.get("limit"))
                                    .and_then(Value::as_u64)
                                    .map(|v| v as usize);
                                match is_path_confined_and_safe(&self.worktree_root, path_str) {
                                    None => json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "error": {
                                            "code": -32001,
                                            "message": "fs/read_text_file path denied (outside worktree or sensitive)"
                                        }
                                    }),
                                    Some(safe_path) => {
                                        use std::io::Read;
                                        match std::fs::File::open(&safe_path).and_then(|f| {
                                            let meta = f.metadata()?;
                                            if !meta.is_file() {
                                                return Err(std::io::Error::new(
                                                    std::io::ErrorKind::InvalidInput,
                                                    "not a regular file",
                                                ));
                                            }
                                            let mut buf = Vec::new();
                                            f.take(MAX_ACP_READ_TEXT_BYTES + 1)
                                                .read_to_end(&mut buf)?;
                                            if buf.len() as u64 > MAX_ACP_READ_TEXT_BYTES {
                                                return Err(std::io::Error::new(
                                                    std::io::ErrorKind::InvalidData,
                                                    "file exceeds 2 MiB read limit",
                                                ));
                                            }
                                            String::from_utf8(buf).map_err(|e| {
                                                std::io::Error::new(
                                                    std::io::ErrorKind::InvalidData,
                                                    e,
                                                )
                                            })
                                        }) {
                                            Ok(content) => {
                                                let sliced = if start_line > 1 || max_lines.is_some()
                                                {
                                                    let iter =
                                                        content.lines().skip(start_line - 1);
                                                    let lines: Vec<&str> = match max_lines {
                                                        Some(lim) => iter.take(lim).collect(),
                                                        None => iter.collect(),
                                                    };
                                                    lines.join("\n")
                                                } else {
                                                    content
                                                };
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "result": { "content": sliced }
                                                })
                                            }
                                            Err(e) => json!({
                                                "jsonrpc": "2.0",
                                                "id": req_id,
                                                "error": { "code": -32000, "message": e.to_string() }
                                            }),
                                        }
                                    }
                                }
                            }
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("unsupported ACP client method: {method}")
                            }
                        }),
                    };
                    self.write_frame(&reply).await?;
                    continue;
                }
                on_update(&msg);
                notifications.push(msg);
            }
        })
        .await;
        match res {
            Ok(inner) => inner,
            Err(_) => {
                let stderr_note = self.format_stderr_tail();
                let suffix = if stderr_note.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr_note}")
                };
                Err(format!(
                    "ACP RPC timed out waiting for id={expected_id}{suffix}"
                ))
            }
        }
    }

    pub async fn initialize(&mut self) -> Result<Value, String> {
        let id = self.alloc_id();
        let req = build_initialize_request(id, &self.config.client_name, &self.config.client_version);
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        self.write_frame(&build_initialized_notification()).await?;
        Ok(res)
    }

    pub async fn new_session(
        &mut self,
        cwd: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
    ) -> Result<String, String> {
        let id = self.alloc_id();
        let req = build_session_new_request(id, cwd, local_mcp_url, lease_token);
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        let sid = res
            .get("sessionId")
            .or_else(|| res.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("ACP session/new missing sessionId: {res}"))?
            .to_owned();
        let (cur_model, avail_models) = extract_acp_model_options(&res);
        self.session_id = Some(sid.clone());
        self.current_model = cur_model;
        self.available_models = avail_models;
        Ok(sid)
    }

    pub async fn set_model(&mut self, model: &str) -> Result<Value, String> {
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let id = self.alloc_id();
        let req = build_set_model_config_request(id, &sid, model);
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        Ok(res)
    }

    pub async fn set_effort_or_speed(&mut self, option_name: &str, value: &str) -> Result<Value, String> {
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let id = self.alloc_id();
        let req = build_set_effort_or_speed_config_request(id, &sid, option_name, value);
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        Ok(res)
    }

    pub async fn prompt(&mut self, prompt: &str) -> Result<AcpPromptOutcome, String> {
        self.prompt_with_updates(prompt, |_| {}).await
    }

    pub async fn prompt_with_updates<F>(
        &mut self,
        prompt: &str,
        on_update: F,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
    {
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let id = self.alloc_id();
        let req = build_session_prompt_request(id, &sid, prompt);
        self.write_frame(&req).await?;
        let (result, notifications) = self
            .read_response_with_updates(id, self.config.prompt_timeout, on_update)
            .await?;
        Ok(AcpPromptOutcome {
            session_id: sid,
            result,
            notifications,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt: &str,
        config: StdioAcpSessionConfig,
    ) -> Result<AcpPromptOutcome, String> {
        Self::run_single_turn_with_updates(
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt,
            config,
            |_| {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn_with_updates<F>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt: &str,
        config: StdioAcpSessionConfig,
        on_update: F,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
    {
        let mut session = Self::spawn(descriptor, worktree_dir, config)?;
        let mut on_update = on_update;
        let outcome = async {
            session.initialize().await?;
            session.new_session(worktree_dir, local_mcp_url, lease_token).await?;
            // Model and effort overrides are best-effort hints: never abort the entire ACP
            // turn when an agent uses different model IDs or omits `session/set_config_option`.
            let mut active_model = session.current_model.clone();
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                if session.set_model(m).await.is_ok() {
                    active_model = Some(m.to_owned());
                }
            }
            if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
                let _ = session.set_effort_or_speed("effort", e).await;
            }
            match session.prompt_with_updates(prompt, &mut on_update).await {
                Ok(ok) => Ok(ok),
                Err(first_err) if is_acp_provider_auth_error(&first_err) => {
                    let candidates = pick_fallback_models_by_provider(
                        &session.available_models,
                        active_model.as_deref(),
                    );
                    let mut last_err = first_err;
                    for candidate in candidates {
                        if session.set_model(&candidate).await.is_err() {
                            continue;
                        }
                        match session.prompt_with_updates(prompt, &mut on_update).await {
                            Ok(ok) => return Ok(ok),
                            Err(next_err) => {
                                let retryable = is_acp_provider_auth_error(&next_err);
                                last_err = next_err;
                                if !retryable {
                                    break;
                                }
                            }
                        }
                    }
                    Err(last_err)
                }
                Err(err) => Err(err),
            }
        }
        .await;
        session.shutdown().await;
        outcome
    }

    pub async fn shutdown(&mut self) {
        self.stdin.take();
        if tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            #[cfg(unix)]
            if let Some(pid) = self.child_pid {
                if pid > 0 {
                    // SAFETY: negative pid kills the isolated process group created by process_group(0).
                    unsafe {
                        let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                }
            }
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        self.child_pid = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpPreviewChunk {
    pub is_thought: bool,
    pub is_tool_status: bool,
    pub text: String,
}

/// Extract a typed preview chunk from an ACP `session/update` notification so live UI can
/// show real-time reasoning, message tokens, and tool statuses without polluting the final
/// assistant deliverable text with `[tool: running]` markers.
pub fn extract_acp_update_chunk(notification: &Value) -> Option<AcpPreviewChunk> {
    if let Some(method) = notification.get("method").and_then(Value::as_str) {
        if method != "session/update" {
            return None;
        }
    }
    let params = notification.get("params").unwrap_or(notification);
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let extract_content_text = |obj: &Value| -> Option<String> {
        for key in ["text", "thinking"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    return Some(s.to_owned());
                }
            }
        }
        if let Some(c) = obj.get("content") {
            for key in ["text", "thinking"] {
                if let Some(s) = c.get(key).and_then(Value::as_str) {
                    if !s.is_empty() {
                        return Some(s.to_owned());
                    }
                }
            }
            if let Some(arr) = c.as_array() {
                let joined: String = arr
                    .iter()
                    .filter_map(|item| {
                        item.get("text")
                            .or_else(|| item.get("thinking"))
                            .and_then(Value::as_str)
                    })
                    .collect();
                if !joined.is_empty() {
                    return Some(joined);
                }
            }
        }
        None
    };
    match kind {
        "agent_thought_chunk" | "thought_chunk" | "thinking" => {
            extract_content_text(update).map(|text| AcpPreviewChunk {
                is_thought: true,
                is_tool_status: false,
                text,
            })
        }
        "agent_message_chunk" | "message_chunk" | "text" => {
            extract_content_text(update).map(|text| AcpPreviewChunk {
                is_thought: false,
                is_tool_status: false,
                text,
            })
        }
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())?;
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            Some(AcpPreviewChunk {
                is_thought: false,
                is_tool_status: true,
                text: format!("\n[{title}: {status}] "),
            })
        }
        "plan" => {
            let entries: Vec<&str> = update
                .get("entries")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|e| e.get("content").and_then(Value::as_str))
                .take(5)
                .collect();
            if entries.is_empty() {
                return None;
            }
            Some(AcpPreviewChunk {
                is_thought: true,
                is_tool_status: true,
                text: format!("\nPlan: {}\n", entries.join(" · ")),
            })
        }
        _ => extract_content_text(update).map(|text| AcpPreviewChunk {
            is_thought: false,
            is_tool_status: false,
            text,
        }),
    }
}

/// Extract a typed preview chunk from a Claude CLI `stream-json --verbose --include-partial-messages`
/// NDJSON event line.
pub fn extract_claude_stream_chunk(val: &Value) -> Option<AcpPreviewChunk> {
    match val.get("type").and_then(Value::as_str) {
        Some("stream_event") => {
            let ev = val.get("event")?;
            let delta = ev.get("delta")?;
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => delta
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| AcpPreviewChunk {
                        is_thought: false,
                        is_tool_status: false,
                        text: s.to_owned(),
                    }),
                Some("thinking_delta") => delta
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| AcpPreviewChunk {
                        is_thought: true,
                        is_tool_status: false,
                        text: s.to_owned(),
                    }),
                _ => None,
            }
        }
        Some("assistant") => {
            let content = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)?;
            for item in content {
                match item.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                        return Some(AcpPreviewChunk {
                            is_thought: false,
                            is_tool_status: true,
                            text: format!("\n[{name}: running] "),
                        });
                    }
                    Some("thinking") => {
                        if let Some(t) = item.get("thinking").and_then(Value::as_str) {
                            if !t.is_empty() {
                                return Some(AcpPreviewChunk {
                                    is_thought: true,
                                    is_tool_status: false,
                                    text: t.to_owned(),
                                });
                            }
                        }
                    }
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                return Some(AcpPreviewChunk {
                                    is_thought: false,
                                    is_tool_status: false,
                                    text: t.to_owned(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        Some("result") => val
            .get("result")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| AcpPreviewChunk {
                is_thought: false,
                is_tool_status: false,
                text: s.to_owned(),
            }),
        _ => None,
    }
}

/// Extract `(is_thought, text_chunk)` from an ACP `session/update` JSON-RPC notification
/// so Studio's live stream cards can render real-time ACP reasoning, tokens, and tool progress.
pub fn extract_acp_update_preview(notification: &Value) -> Option<(bool, String)> {
    extract_acp_update_chunk(notification).map(|c| (c.is_thought, c.text))
}

fn extract_acp_model_options(session_new_result: &Value) -> (Option<String>, Vec<String>) {
    let mut current: Option<String> = None;
    let mut models: Vec<String> = Vec::new();
    let Some(opts) = session_new_result
        .get("configOptions")
        .or_else(|| session_new_result.get("config_options"))
        .and_then(Value::as_array)
    else {
        return (None, models);
    };
    for opt in opts {
        let is_model = opt.get("id").and_then(Value::as_str) == Some("model")
            || opt.get("category").and_then(Value::as_str) == Some("model");
        if !is_model {
            continue;
        }
        if let Some(cv) = opt
            .get("currentValue")
            .or_else(|| opt.get("current_value"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            current = Some(cv.trim().to_owned());
        }
        if let Some(arr) = opt.get("options").and_then(Value::as_array) {
            for item in arr {
                if let Some(v) = item
                    .get("value")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let trimmed = v.trim().to_owned();
                    if !models.iter().any(|m| m == &trimmed) {
                        models.push(trimmed);
                    }
                }
            }
        }
    }
    (current, models)
}

fn is_acp_provider_auth_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("authentication required")
        || low.contains("provider authentication required")
        || low.contains("\"code\":-32000")
            && (low.contains("auth") || low.contains("api key") || low.contains("unauthorized"))
}

fn pick_fallback_models_by_provider(available: &[String], current: Option<&str>) -> Vec<String> {
    let failed_provider = current
        .and_then(|m| m.split_once('/'))
        .map(|(p, _)| p.to_ascii_lowercase());
    let mut paid_by_provider: Vec<(String, String)> = Vec::new();
    let mut free_by_provider: Vec<(String, String)> = Vec::new();
    let mut seen_paid = std::collections::BTreeSet::new();
    let mut seen_free = std::collections::BTreeSet::new();
    for m in available {
        let Some((prov, model_name)) = m.split_once('/') else {
            continue;
        };
        let prov_low = prov.to_ascii_lowercase();
        if failed_provider.as_deref() == Some(prov_low.as_str()) {
            continue;
        }
        let is_free = model_name.to_ascii_lowercase().ends_with("-free")
            || prov_low == "opencode";
        if is_free {
            if seen_free.insert(prov_low.clone()) {
                free_by_provider.push((prov_low, m.clone()));
            }
        } else if seen_paid.insert(prov_low.clone()) {
            paid_by_provider.push((prov_low, m.clone()));
        }
    }
    // Prefer flagship non-free subscription providers (e.g. openai/anthropic) before free fallbacks.
    paid_by_provider.sort_by_key(|(p, _)| match p.as_str() {
        "openai" => 0,
        "anthropic" => 1,
        "google" | "google-ai-plan" => 2,
        _ => 3,
    });
    paid_by_provider
        .into_iter()
        .chain(free_by_provider)
        .map(|(_, m)| m)
        .take(3)
        .collect()
}

#[cfg(test)]
mod acp_failover_tests {
    use super::*;

    #[test]
    fn extracts_model_options_and_picks_cross_provider_fallbacks() {
        let res = json!({
            "sessionId": "ses_1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "google-ai-plan/gemini-4-hydrogen",
                "options": [
                    {"value": "google-ai-plan/gemini-4-hydrogen"},
                    {"value": "google-ai-plan/gemini-4-carbon"},
                    {"value": "openai/gpt-5.6-luna"},
                    {"value": "openai/gpt-6-astra"},
                    {"value": "opencode/deepseek-v4.1-flash-free"}
                ]
            }]
        });
        let (cur, avail) = extract_acp_model_options(&res);
        assert_eq!(cur.as_deref(), Some("google-ai-plan/gemini-4-hydrogen"));
        assert_eq!(avail.len(), 5);
        let cands = pick_fallback_models_by_provider(&avail, cur.as_deref());
        assert_eq!(
            cands,
            vec![
                "openai/gpt-5.6-luna".to_owned(),
                "opencode/deepseek-v4.1-flash-free".to_owned()
            ]
        );
        assert!(is_acp_provider_auth_error(
            r#"ACP RPC error (id=3): {"code":-32000,"message":"Authentication required: provider authentication required"}"#
        ));
    }
}
