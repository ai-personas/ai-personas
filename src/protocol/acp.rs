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

const MAX_USAGE_PROBE_STDOUT_BYTES: usize = 512 * 1024;
const MAX_USAGE_PROBE_STDERR_BYTES: usize = 64 * 1024;

fn spawn_bounded_pipe_drain<R: std::io::Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut collected = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            if collected.len() < max_bytes {
                let take = (max_bytes - collected.len()).min(n);
                collected.extend_from_slice(&buf[..take]);
            }
        }
        let _ = tx.send(collected);
    });
    rx
}

fn bounded_reap_std_child(child: &mut std::process::Child, max_wait: std::time::Duration) {
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

fn probe_antigravity_usage_from_command(
    mut cmd: Command,
    agy_bin: &str,
    timeout: std::time::Duration,
) -> Result<AntigravityUsageSnapshot, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::configure_process_group(&mut cmd);
    crate::platform::configure_no_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("antigravity CLI (`{agy_bin}`) not found in PATH")
        } else {
            format!("failed to run `{agy_bin} usage --json`: {e}")
        }
    })?;
    let stdout_rx = child
        .stdout
        .take()
        .map(|s| spawn_bounded_pipe_drain(s, MAX_USAGE_PROBE_STDOUT_BYTES));
    let stderr_rx = child
        .stderr
        .take()
        .map(|s| spawn_bounded_pipe_drain(s, MAX_USAGE_PROBE_STDERR_BYTES));

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    crate::platform::kill_process_tree(&mut child);
                    bounded_reap_std_child(&mut child, std::time::Duration::from_millis(500));
                    return Err(format!(
                        "`{agy_bin} usage --json` timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                crate::platform::kill_process_tree(&mut child);
                bounded_reap_std_child(&mut child, std::time::Duration::from_millis(500));
                return Err(format!("failed waiting on `{agy_bin} usage --json`: {e}"));
            }
        }
    };
    let pipe_wait = std::time::Duration::from_millis(500);
    let stdout = stdout_rx
        .and_then(|rx| rx.recv_timeout(pipe_wait).ok())
        .unwrap_or_default();
    let stderr = stderr_rx
        .and_then(|rx| rx.recv_timeout(pipe_wait).ok())
        .unwrap_or_default();
    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&stderr).trim().to_owned();
        let suffix = if stderr_str.is_empty() {
            String::new()
        } else {
            format!(": {stderr_str}")
        };
        return Err(format!(
            "`{agy_bin} usage --json` exited with status {status}{suffix}"
        ));
    }
    let val: Value = serde_json::from_slice(&stdout)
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

/// Probe `agy usage --json` without invoking the LLM prompt runner (`agy -p`), bounded by a 3s timeout.
pub fn probe_antigravity_usage_zero_token() -> Result<AntigravityUsageSnapshot, String> {
    let agy_bin = resolve_agy_bin();
    let mut cmd = Command::new(&agy_bin);
    cmd.args(["usage", "--json"])
        .env_clear()
        .envs(scoped_acp_command_env("antigravity"))
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN");
    probe_antigravity_usage_from_command(cmd, &agy_bin, std::time::Duration::from_secs(3))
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
}

/// Extract resolved model identifier from a Claude CLI `stream-json` NDJSON event line
/// (`system/init.model`, `assistant.message.model`, or `result.modelUsage` key).
pub fn extract_claude_stream_model(val: &Value) -> Option<String> {
    match val.get("type").and_then(Value::as_str) {
        Some("system") if val.get("subtype").and_then(Value::as_str) == Some("init") => val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Some("assistant") => val
            .get("message")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Some("result") => val
            .get("modelUsage")
            .and_then(Value::as_object)
            .and_then(|obj| obj.keys().next())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

/// Inspect newline-delimited JSON events emitted by `claude -p --output-format stream-json --verbose`,
/// surfacing `system/init.mcp_server_errors`, `is_error`, and `resolved_model` cleanly.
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
        if let Some(m) = extract_claude_stream_model(&val) {
            report.resolved_model = Some(m);
        }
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
        .envs(scoped_acp_command_env("antigravity"))
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::configure_process_group(&mut cmd);
    cmd
}

const ALL_SCOPED_ACP_BYOK_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_HOME",
    "OPENROUTER_API_KEY",
    "OPENCODE_API_KEY",
];

fn builtin_acp_byok_env_keys(agent_id: &str) -> &'static [&'static str] {
    match agent_id.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude_code" | "claude_acp" | "claude_subscription" => {
            &["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"]
        }
        "gemini_cli" | "gemini" | "gemini-cli" | "gemini_acp" | "gemini-acp" => {
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        }
        "codex" | "codex_acp" | "codex-acp" => {
            &["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_HOME"]
        }
        "opencode" | "opencode_acp" | "opencode-acp" => &[
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENCODE_API_KEY",
        ],
        _ => &[],
    }
}

fn is_always_stripped_acp_env_key(key: &str) -> bool {
    let trimmed = key.trim();
    if ALL_SCOPED_ACP_BYOK_KEYS
        .iter()
        .any(|k| trimmed.eq_ignore_ascii_case(k))
    {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    upper.starts_with("AI_PERSONAS_")
        || upper.starts_with("PERSONAS_")
        || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("PYTHON")
        || matches!(
            upper.as_str(),
            "OPENCODE_PERMISSION"
                | "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "NODE_OPTIONS"
                | "RUBYOPT"
                | "PERL5OPT"
                | "BASH_ENV"
                | "ENV"
                | "ZDOTDIR"
                | "PROMPT_COMMAND"
                | "IFS"
                | "GIT_SSH_COMMAND"
                | "GIT_EXEC_PATH"
        )
}

fn is_blocked_acp_passthrough_key(key: &str) -> bool {
    let k = key.trim();
    if k.is_empty() || k.contains('\0') || k.contains('=') {
        return true;
    }
    let upper = k.to_ascii_uppercase();
    upper.starts_with("AI_PERSONAS_")
        || upper.starts_with("PERSONAS_")
        || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("PYTHON")
        || upper.starts_with("AWS_")
        || upper.starts_with("GITHUB_")
        || upper.starts_with("GH_")
        || upper.starts_with("GITLAB_")
        || upper.starts_with("GOOGLE_APPLICATION_")
        || upper.starts_with("CLOUDSDK_")
        || upper.starts_with("AZURE_")
        || matches!(
            upper.as_str(),
            "NODE_OPTIONS"
                | "NODE_EXTRA_CA_CERTS"
                | "RUBYOPT"
                | "PERL5OPT"
                | "BASH_ENV"
                | "ENV"
                | "ZDOTDIR"
                | "PROMPT_COMMAND"
                | "IFS"
                | "OPENCODE_PERMISSION"
                | "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "GIT_SSH_COMMAND"
                | "GIT_EXEC_PATH"
        )
}

fn scoped_acp_command_env_from_base(
    agent_id: &str,
    mut base_env: std::collections::BTreeMap<String, String>,
    extra_passthrough: &[String],
    parent_lookup: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    base_env.retain(|k, _| !is_always_stripped_acp_env_key(k));
    for &key in builtin_acp_byok_env_keys(agent_id) {
        if let Some(val) = parent_lookup(key) {
            if !val.trim().is_empty() {
                base_env.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
                base_env.insert(key.to_owned(), val);
            }
        }
    }
    for raw_key in extra_passthrough {
        let key = raw_key.trim();
        if is_blocked_acp_passthrough_key(key) {
            continue;
        }
        if let Some(val) = parent_lookup(key) {
            if !val.trim().is_empty() {
                base_env.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
                base_env.insert(key.to_owned(), val);
            }
        }
    }
    base_env.retain(|k, _| {
        !k.eq_ignore_ascii_case("SSH_AUTH_SOCK")
            && !k.eq_ignore_ascii_case("SSH_AGENT_PID")
            && !k.eq_ignore_ascii_case("OPENCODE_PERMISSION")
            && !k.to_ascii_uppercase().starts_with("AI_PERSONAS_MCP_")
    });
    base_env
}

/// Build a filtered child-process environment for an ACP harness starting from
/// `crate::host_command::command_environment()` and selectively passing through ONLY the
/// targeted harness's own non-empty BYOK environment variables from the parent process.
pub fn scoped_acp_command_env(agent_id: &str) -> std::collections::BTreeMap<String, String> {
    scoped_acp_command_env_with_passthrough(agent_id, &[])
}

/// Build a filtered child-process environment for an ACP harness with optional
/// custom `env_passthrough` keys while keeping all unrelated host secrets stripped.
pub fn scoped_acp_command_env_with_passthrough(
    agent_id: &str,
    extra_passthrough: &[String],
) -> std::collections::BTreeMap<String, String> {
    let base_env: std::collections::BTreeMap<String, String> =
        crate::host_command::command_environment()
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
    scoped_acp_command_env_from_base(agent_id, base_env, extra_passthrough, |key| {
        std::env::var(key).ok()
    })
}

/// Build a filtered child-process environment for a concrete `AcpAgentDescriptor`,
/// honoring declared `env_passthrough` keys when `descriptor.custom` is `true`.
pub fn scoped_acp_command_env_for_descriptor(
    descriptor: &AcpAgentDescriptor,
) -> std::collections::BTreeMap<String, String> {
    if descriptor.custom {
        scoped_acp_command_env_with_passthrough(&descriptor.id, &descriptor.env_passthrough)
    } else {
        scoped_acp_command_env(&descriptor.id)
    }
}

/// Deterministic helper mirroring `scoped_acp_command_env` over a caller-supplied parent
/// environment map (applying the same `secret_hygiene` base filter as
/// `crate::host_command::command_environment()` before selective BYOK pass-through).
pub fn scoped_acp_command_env_from(
    agent_id: &str,
    parent_env: &std::collections::BTreeMap<String, String>,
    extra_passthrough: &[String],
) -> std::collections::BTreeMap<String, String> {
    let base_env: std::collections::BTreeMap<String, String> = parent_env
        .iter()
        .filter(|(key, value)| {
            !crate::secret_hygiene::is_secret_env_key(key.as_str())
                && !crate::secret_hygiene::env_value_contains_secret(key.as_str(), value.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    scoped_acp_command_env_from_base(agent_id, base_env, extra_passthrough, |key| {
        parent_env.get(key).cloned()
    })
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
        "mcp__ai-personas__*,Read,Write,Edit,Grep,Glob,WebSearch,WebFetch",
        "--disallowedTools",
        "Bash,NotebookEdit",
        "--mcp-config",
    ])
    .arg(mcp_config_path)
    .current_dir(worktree_dir)
    .env_clear()
    .envs(scoped_acp_command_env("claude"))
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
    if let Ok(meta) = std::fs::symlink_metadata(&agents_dir) {
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
            return Err(format!(
                "refusing to write MCP config into symlink or non-directory `{}`",
                agents_dir.display()
            ));
        }
    }
    crate::platform::create_private_dir_all(&agents_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", agents_dir.display()))?;
    let agents_meta = std::fs::symlink_metadata(&agents_dir)
        .map_err(|e| format!("failed to stat `{}`: {e}", agents_dir.display()))?;
    if crate::platform::is_reparse_or_symlink(&agents_meta) || !agents_meta.is_dir() {
        return Err(format!(
            "refusing to write MCP config into symlink or non-directory `{}`",
            agents_dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agents_dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |e| format!("failed to set 0700 permissions on `{}`: {e}", agents_dir.display()),
        )?;
    }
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
    let mut tmp = tempfile::Builder::new()
        .prefix(".mcp_config-")
        .suffix(".tmp")
        .tempfile_in(&agents_dir)
        .map_err(|e| {
            format!(
                "failed to create temporary MCP config in `{}`: {e}",
                agents_dir.display()
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to set 0600 permissions on temp MCP config: {e}"))?;
    }
    {
        use std::io::Write;
        tmp.write_all(contents.as_bytes())
            .and_then(|()| tmp.flush())
            .and_then(|()| tmp.as_file().sync_all())
            .map_err(|e| format!("failed to write temp MCP config: {e}"))?;
    }
    tmp.persist(&config_path)
        .map_err(|e| format!("failed to persist `{}`: {e}", config_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| format!("failed to set 0600 permissions on `{}`: {e}", config_path.display()),
        )?;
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_passthrough: Vec<String>,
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
            env_passthrough: Vec::new(),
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
            .env_clear()
            .envs(scoped_acp_command_env_for_descriptor(self))
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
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

/// Single-source metadata specification for every built-in ACP harness surface.
#[derive(Clone, Copy, Debug)]
pub struct AcpSurfaceSpec {
    pub id: &'static str,
    pub fabric_surface: &'static str,
    pub aliases: &'static [&'static str],
    pub short_label: &'static str,
    pub stage_badge: &'static str,
    pub use_for: &'static str,
    pub dispatch_priority: u8,
}

pub const BUILTIN_ACP_SURFACES: &[AcpSurfaceSpec] = &[
    AcpSurfaceSpec {
        id: "antigravity",
        fabric_surface: "antigravity",
        aliases: &["antigravity", "agy", "antigravity_acp"],
        short_label: "Antigravity",
        stage_badge: "ACP · Antigravity",
        use_for: "Autonomous specialist agent (web search, structured matrices, analysis, synthesis, coding, verification, and parallel research tracks)",
        dispatch_priority: 0,
    },
    AcpSurfaceSpec {
        id: "gemini_cli",
        fabric_surface: "gemini_cli",
        aliases: &["gemini_cli", "gemini-cli", "gemini_acp", "gemini-acp"],
        short_label: "Gemini CLI",
        stage_badge: "ACP · Gemini CLI",
        use_for: "Autonomous Gemini CLI ACP specialist (long-context analysis, web search, workspace reading/editing, and verification)",
        dispatch_priority: 1,
    },
    AcpSurfaceSpec {
        id: "opencode",
        fabric_surface: "opencode",
        aliases: &["opencode", "opencode_acp", "opencode-acp"],
        short_label: "OpenCode",
        stage_badge: "ACP · OpenCode",
        use_for: "Autonomous OpenCode ACP specialist (multi-provider coding, structured reports, verification, and parallel tracks)",
        dispatch_priority: 2,
    },
    AcpSurfaceSpec {
        id: "claude",
        fabric_surface: "claude_subscription",
        aliases: &["claude", "claude_code", "claude_acp", "claude_subscription"],
        short_label: "Claude",
        stage_badge: "ACP · Claude",
        use_for: "Autonomous Claude specialist agent for deep analysis, synthesis, review, coding, and parallel research tracks",
        dispatch_priority: 3,
    },
    AcpSurfaceSpec {
        id: "codex",
        fabric_surface: "codex_acp",
        aliases: &["codex", "codex_acp", "codex-acp"],
        short_label: "Codex",
        stage_badge: "ACP · Codex",
        use_for: "Autonomous Codex ACP coding and verification specialist",
        dispatch_priority: 4,
    },
];

pub fn find_acp_surface(raw: &str) -> Option<&'static AcpSurfaceSpec> {
    let norm = raw.trim().to_ascii_lowercase();
    BUILTIN_ACP_SURFACES
        .iter()
        .find(|spec| spec.id == norm || spec.fabric_surface == norm || spec.aliases.contains(&norm.as_str()))
}

pub fn workcell_surface_label(raw: &str, stage_badge: bool) -> String {
    if let Some(spec) = find_acp_surface(raw) {
        return if stage_badge {
            spec.stage_badge.to_owned()
        } else {
            spec.short_label.to_owned()
        };
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "gemini_web_tasks" | "gemini_tasks" | "gemini" => {
            if stage_badge {
                "ACP · Gemini Browser Task".to_owned()
            } else {
                "Gemini Task".to_owned()
            }
        }
        "gemini_web_chat" | "gemini_chat" => {
            if stage_badge {
                "ACP · Gemini Browser Chat".to_owned()
            } else {
                "Gemini Chat".to_owned()
            }
        }
        "gemini_web_notebook" | "gemini_notebook" | "notebook" | "notebooklm" => {
            if stage_badge {
                "ACP · Gemini Notebook".to_owned()
            } else {
                "Gemini Notebook".to_owned()
            }
        }
        "gemini_web_agent" | "gemini_agent" => {
            if stage_badge {
                "ACP · Gemini Agent".to_owned()
            } else {
                "Gemini Agent".to_owned()
            }
        }
        "browser_envelope" => "Browser Handoff".to_owned(),
        other if !other.is_empty() => {
            if stage_badge {
                format!("ACP · {other}")
            } else {
                other.to_owned()
            }
        }
        _ => "Workcell".to_owned(),
    }
}

/// Discovered ACP model metadata from `session/new` (`configOptions` and/or `models`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Model control & catalog snapshot discovered from an ACP agent's `session/new` response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpSessionModels {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available: Vec<AcpModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_option_id: Option<String>,
    #[serde(default)]
    pub has_legacy_models: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
}

impl AcpSessionModels {
    pub fn display_name_for(&self, model_id: &str) -> Option<String> {
        let needle = model_id.trim();
        if needle.is_empty() {
            return None;
        }
        self.available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(needle))
            .and_then(|m| m.name.clone())
    }

    pub fn model_ids(&self) -> Vec<String> {
        self.available.iter().map(|m| m.id.clone()).collect()
    }
}

fn current_path_dirs() -> Vec<std::path::PathBuf> {
    std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default()
}

fn default_custom_acp_agents_path() -> Option<std::path::PathBuf> {
    if let Ok(raw) = std::env::var("AI_PERSONAS_CUSTOM_ACP_AGENTS") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Some(rest) = trimmed.strip_prefix("~/") {
                if let Some(home) = crate::platform::home_dir() {
                    return Some(home.join(rest));
                }
            }
            return Some(std::path::PathBuf::from(trimmed));
        }
    }
    crate::platform::home_dir()
        .map(|home| home.join(".config").join("ai-personas").join("acp-agents.json"))
}

fn default_custom_acp_transport() -> AcpTransport {
    AcpTransport::StdioAcp
}

fn deserialize_custom_acp_transport<'de, D>(deserializer: D) -> Result<AcpTransport, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(s) = raw else {
        return Ok(AcpTransport::StdioAcp);
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "stdio_acp" | "stdio" | "stdioacp" => Ok(AcpTransport::StdioAcp),
        "codex_app_server" | "codexappserver" => Ok(AcpTransport::CodexAppServer),
        "claude_headless" | "claudeheadless" => Ok(AcpTransport::ClaudeHeadless),
        other => Err(serde::de::Error::custom(format!(
            "unsupported ACP transport `{other}`"
        ))),
    }
}

#[derive(Deserialize)]
struct CustomAcpAgentEntry {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    bin: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(
        default = "default_custom_acp_transport",
        deserialize_with = "deserialize_custom_acp_transport"
    )]
    transport: AcpTransport,
    #[serde(default)]
    env_passthrough: Vec<String>,
}

/// Load custom ACP agent descriptors from a JSON file containing either a JSON array
/// (`[{id, display_name, bin, args, transport, env_passthrough?}, ...]`) or a wrapped
/// `{"agents": [...]}` object. Silently returns `Vec::new()` when absent or malformed.
/// Loaded descriptors are marked `custom: true` and resolved against `PATH`.
pub fn load_custom_acp_descriptors_from_path(path: &Path) -> Vec<AcpAgentDescriptor> {
    const MAX_CUSTOM_ACP_CONFIG_BYTES: u64 = 1024 * 1024;
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_CUSTOM_ACP_CONFIG_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let root: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let raw_items = match root {
        Value::Array(items) => items,
        Value::Object(mut obj) => match obj.remove("agents") {
            Some(Value::Array(items)) => items,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let path_dirs = current_path_dirs();
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        let Ok(entry) = serde_json::from_value::<CustomAcpAgentEntry>(item) else {
            continue;
        };
        let id = entry.id.trim().to_owned();
        let bin = entry.bin.trim().to_owned();
        if id.is_empty() || bin.is_empty() {
            continue;
        }
        if !seen_ids.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let display_name = entry
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| id.clone());
        let mut env_passthrough: Vec<String> = Vec::new();
        for raw_key in entry.env_passthrough {
            let key = raw_key.trim();
            if !key.is_empty() && !env_passthrough.iter().any(|existing| existing.as_str() == key) {
                env_passthrough.push(key.to_owned());
            }
        }
        let mut desc = AcpAgentDescriptor::custom(id, display_name, bin, entry.args, entry.transport);
        desc.env_passthrough = env_passthrough;
        desc.resolved_path = resolve_binary_in_dirs(&desc.bin, &path_dirs);
        desc.installed = desc.resolved_path.is_some();
        out.push(desc);
    }
    out
}

pub fn scan_installed_acp_agents() -> Vec<AcpAgentDescriptor> {
    let dirs = current_path_dirs();
    let custom = default_custom_acp_agents_path()
        .map(|path| load_custom_acp_descriptors_from_path(&path))
        .unwrap_or_default();
    scan_installed_acp_agents_in_dirs(&dirs, &custom)
}

pub fn scan_installed_acp_agents_in_dirs(
    dirs: &[std::path::PathBuf],
    custom: &[AcpAgentDescriptor],
) -> Vec<AcpAgentDescriptor> {
    let mut results = Vec::with_capacity(5 + custom.len());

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
        env_passthrough: Vec::new(),
    });

    let gemini_bin = env_bin_or("GEMINI_CLI_BIN", "gemini");
    let gemini_path = resolve_binary_in_dirs(&gemini_bin, dirs);
    results.push(AcpAgentDescriptor {
        id: "gemini_cli".to_owned(),
        display_name: "Google Gemini CLI (gemini --acp)".to_owned(),
        transport: AcpTransport::StdioAcp,
        bin: gemini_bin,
        args: vec![
            "--acp".to_owned(),
            "--skip-trust".to_owned(),
            "--allowed-mcp-server-names".to_owned(),
            "ai-personas".to_owned(),
        ],
        installed: gemini_path.is_some(),
        resolved_path: gemini_path,
        custom: false,
        env_passthrough: Vec::new(),
    });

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
        env_passthrough: Vec::new(),
    });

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
            env_passthrough: Vec::new(),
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
            env_passthrough: Vec::new(),
        });
    }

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
            env_passthrough: Vec::new(),
        });
    } else {
        let codex_bin = env_bin_or("CODEX_BIN", "codex");
        let codex_path = resolve_binary_in_dirs(&codex_bin, dirs);
        let display_name = if codex_path.is_some() {
            "Codex (codex app-server)".to_owned()
        } else {
            "OpenAI Codex (codex-acp)".to_owned()
        };
        results.push(AcpAgentDescriptor {
            id: "codex".to_owned(),
            display_name,
            transport: AcpTransport::CodexAppServer,
            bin: codex_bin,
            args: vec![
                "app-server".to_owned(),
                "--stdio".to_owned(),
                "-c".to_owned(),
                "features.apps=false".to_owned(),
            ],
            installed: codex_path.is_some(),
            resolved_path: codex_path,
            custom: false,
            env_passthrough: Vec::new(),
        });
    }

    for desc in custom {
        let mut entry = desc.clone();
        entry.custom = true;
        if results
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&entry.id))
        {
            continue;
        }
        entry.resolved_path = resolve_binary_in_dirs(&entry.bin, dirs);
        entry.installed = entry.resolved_path.is_some();
        results.push(entry);
    }
    results
}

pub fn build_initialize_request_with_caps(
    id: u64,
    client_name: &str,
    client_version: &str,
    allow_fs_read: bool,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": allow_fs_read, "writeTextFile": false },
                "terminal": false
            },
            "clientInfo": { "name": client_name, "version": client_version }
        }
    })
}

pub fn build_initialize_request(id: u64, client_name: &str, client_version: &str) -> Value {
    build_initialize_request_with_caps(id, client_name, client_version, false)
}

pub fn build_initialized_notification() -> Value {
    json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })
}

pub fn build_auth_status_request(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "auth/status", "params": {} })
}

pub fn build_session_new_request_opt(
    id: u64,
    cwd: &Path,
    local_mcp_url: Option<&str>,
    lease_token: Option<&str>,
) -> Value {
    let mcp_servers = match local_mcp_url.filter(|u| !u.trim().is_empty()) {
        Some(url) => {
            let headers = match lease_token {
                Some(tok) => json!([{ "name": "Authorization", "value": format!("Bearer {tok}") }]),
                None => json!([]),
            };
            json!([{
                "type": "http",
                "name": "ai-personas",
                "url": url,
                "headers": headers
            }])
        }
        None => json!([]),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers
        }
    })
}

pub fn build_session_new_request(
    id: u64,
    cwd: &Path,
    local_mcp_url: &str,
    lease_token: Option<&str>,
) -> Value {
    build_session_new_request_opt(id, cwd, Some(local_mcp_url), lease_token)
}

pub fn build_set_config_option_request(
    id: u64,
    session_id: &str,
    config_id: &str,
    value: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": { "sessionId": session_id, "configId": config_id, "value": value }
    })
}

pub fn build_set_model_request(id: u64, session_id: &str, model_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_model",
        "params": { "sessionId": session_id, "modelId": model_id }
    })
}

pub fn build_set_model_config_request(id: u64, session_id: &str, model: &str) -> Value {
    build_set_config_option_request(id, session_id, "model", model)
}

pub fn build_set_effort_or_speed_config_request(
    id: u64,
    session_id: &str,
    option_name: &str,
    value: &str,
) -> Value {
    build_set_config_option_request(id, session_id, option_name, value)
}

pub fn build_session_cancel_notification(session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    })
}

pub fn build_session_prompt_blocks_request(id: u64, session_id: &str, blocks: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": blocks
        }
    })
}

pub fn build_session_prompt_request(id: u64, session_id: &str, prompt: &str) -> Value {
    build_session_prompt_blocks_request(id, session_id, &[json!({ "type": "text", "text": prompt })])
}

const DEFAULT_MAX_ACP_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ACP_STDERR_TAIL_BYTES: usize = 8 * 1024;
const MAX_ACP_READ_TEXT_BYTES: u64 = 2 * 1024 * 1024;

/// Permission policy for server->client `session/request_permission` and `fs/read_text_file`
/// requests inside a `StdioAcpSession`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpPermissionPolicy {
    /// Default delegated workcell policy: confined to `worktree_root` and allowlisted
    /// `ai-personas` MCP tools.
    #[default]
    ScopedWorktree,
    /// Strictly toolless, side-effect-free inference policy (for stateless persona brain turns):
    /// denies all `session/request_permission` prompts and disables `fs/read_text_file`.
    DenyAll,
}

/// Prompt input capabilities advertised by the ACP agent in `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpPromptCapabilities {
    #[serde(default)]
    pub image: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub embedded_context: bool,
}

#[derive(Clone, Debug)]
pub struct StdioAcpSessionConfig {
    pub client_name: String,
    pub client_version: String,
    pub request_timeout: std::time::Duration,
    pub prompt_timeout: std::time::Duration,
    /// Optional hard cap for activity-extended `prompt_timeout`. When `Some(cap)` with
    /// `cap > prompt_timeout`, actively streaming substantive updates extend the effective
    /// prompt deadline in `prompt_active_extension` increments up to `cap` (default: `None`).
    pub prompt_timeout_hard_cap: Option<std::time::Duration>,
    /// Increment added to the effective prompt deadline when `prompt_timeout_hard_cap` is
    /// configured and substantive updates are actively arriving (default: 120s).
    pub prompt_active_extension: std::time::Duration,
    /// Maximum duration to wait for the first progress update from `session/prompt`
    /// before cancelling the turn as stalled (default: 40s).
    pub first_progress_timeout: std::time::Duration,
    /// Maximum duration to wait between updates after progress has started before
    /// sending `session/cancel` and failing as stalled (default: 90s).
    pub idle_stream_timeout: std::time::Duration,
    pub max_line_bytes: usize,
    /// When `false` (default, matching `clientCapabilities.fs.readTextFile: false`),
    /// `fs/read_text_file` server->client calls return JSON-RPC `-32601`.
    pub allow_fs_read: bool,
    /// Permission policy applied to `session/request_permission` and `fs/read_text_file`.
    pub permission_policy: AcpPermissionPolicy,
    /// Optional cooperative cancellation flag polled during prompt execution.
    pub cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Optional shared atomic populated with the live child PID on spawn and cleared to `0`
    /// on `shutdown()` / `Drop` so external watchdogs can kill orphaned process groups.
    pub active_child_pid: Option<std::sync::Arc<std::sync::atomic::AtomicU32>>,
    /// Optional early-completion flag (e.g. flipped by `personas_complete_task`). Once `true`,
    /// the reader grants a 5s grace window for the agent to finish naturally, then cancels the
    /// turn and returns a clean `end_turn` outcome with `"completed_via_mcp": true`.
    pub completed_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Default for StdioAcpSessionConfig {
    fn default() -> Self {
        Self {
            client_name: "ai-personas".to_owned(),
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
            request_timeout: std::time::Duration::from_secs(45),
            prompt_timeout: std::time::Duration::from_secs(900),
            prompt_timeout_hard_cap: None,
            prompt_active_extension: std::time::Duration::from_secs(120),
            first_progress_timeout: std::time::Duration::from_secs(40),
            idle_stream_timeout: std::time::Duration::from_secs(90),
            max_line_bytes: DEFAULT_MAX_ACP_LINE_BYTES,
            allow_fs_read: false,
            permission_policy: AcpPermissionPolicy::ScopedWorktree,
            cancel_flag: None,
            active_child_pid: None,
            completed_flag: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcpPromptOutcome {
    pub session_id: String,
    pub result: Value,
    pub notifications: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_models: Vec<AcpModelInfo>,
}

fn resolve_with_deepest_ancestor(path: &Path) -> Option<std::path::PathBuf> {
    if let Ok(canon) = crate::platform::canonicalize(path) {
        return Some(canon);
    }
    let mut cur = path;
    let mut suffix = Vec::new();
    while let Some(parent) = cur.parent() {
        let Some(name) = cur.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        if let Ok(canon_parent) = crate::platform::canonicalize(parent) {
            let mut rebuilt = canon_parent;
            for part in suffix.into_iter().rev() {
                rebuilt.push(part);
            }
            return Some(rebuilt);
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    None
}

fn has_no_symlink_components_under(canonical_root: &Path, rel: &Path) -> bool {
    let mut walk = canonical_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                walk.push(seg);
                match std::fs::symlink_metadata(&walk) {
                    Ok(meta) => {
                        if crate::platform::is_reparse_or_symlink(&meta) {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(_) => return false,
                }
            }
            std::path::Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

/// Walk up from `joined` checking every component strictly below the point where the
/// ancestor canonicalizes to `canonical_root` (so even an absolute path passed via an
/// external symlink alias to the worktree root cannot hide an interior symlink leaf/dir).
fn has_no_symlink_components_relative_to_root(canonical_root: &Path, joined: &Path) -> bool {
    let mut cur = joined;
    loop {
        if let Ok(canon) = crate::platform::canonicalize(cur) {
            if canon == canonical_root {
                return true;
            }
        }
        if let Ok(meta) = std::fs::symlink_metadata(cur) {
            if crate::platform::is_reparse_or_symlink(&meta) {
                return false;
            }
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => return true,
        }
    }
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
    let canonical_root = crate::platform::canonicalize(worktree_root).ok()?;
    let joined = if candidate_raw.is_absolute() {
        candidate_raw.to_path_buf()
    } else {
        canonical_root.join(candidate_raw)
    };
    if let Ok(rel_pre) = joined.strip_prefix(&canonical_root) {
        if !has_no_symlink_components_under(&canonical_root, rel_pre) {
            return None;
        }
    } else if let Ok(rel_alias) = joined.strip_prefix(worktree_root) {
        if !has_no_symlink_components_under(&canonical_root, rel_alias) {
            return None;
        }
    } else if !has_no_symlink_components_relative_to_root(&canonical_root, &joined) {
        return None;
    }
    let canonical_target = crate::platform::canonicalize(&joined).ok()?;
    let rel = canonical_target.strip_prefix(&canonical_root).ok()?;
    if !has_no_symlink_components_under(&canonical_root, rel) {
        return None;
    }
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
    let Ok(canonical_root) = crate::platform::canonicalize(worktree_root) else {
        return false;
    };
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    // Reject symlinks/reparse points on the pre-canonicalized path when matching either
    // `canonical_root`, the caller's `worktree_root` alias, or any external symlink alias.
    if let Ok(rel_pre) = joined.strip_prefix(&canonical_root) {
        if !has_no_symlink_components_under(&canonical_root, rel_pre) {
            return false;
        }
    } else if let Ok(rel_alias) = joined.strip_prefix(worktree_root) {
        if !has_no_symlink_components_under(&canonical_root, rel_alias) {
            return false;
        }
    } else if !has_no_symlink_components_relative_to_root(&canonical_root, &joined) {
        return false;
    }
    // Resolve existing files or walk up to the deepest existing ancestor via `platform::canonicalize`.
    let Some(target) = resolve_with_deepest_ancestor(&joined) else {
        return false;
    };
    let Ok(rel) = target.strip_prefix(&canonical_root) else {
        return false;
    };
    // Unconditionally walk every resolved component under `canonical_root` so dangling symlinks
    // and Windows reparse points/junctions can never escape even via non-canonical root aliases.
    if !has_no_symlink_components_under(&canonical_root, rel) {
        return false;
    }
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    !crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str)
}

fn is_ai_personas_mcp_server_name(raw: &str) -> bool {
    let norm = raw.trim().to_ascii_lowercase();
    if norm == "ai-personas" {
        return true;
    }
    norm.strip_prefix("ai-personas_").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 64
            && suffix.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

fn is_allowed_acp_mcp_schema_path_in_home(home: &Path, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let candidate = if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let rest_path = Path::new(rest);
        if rest_path.is_absolute() {
            return false;
        }
        home.join(rest_path)
    } else {
        let p = Path::new(trimmed);
        if !p.is_absolute() {
            return false;
        }
        p.to_path_buf()
    };
    for comp in candidate.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return false;
        }
    }
    // Reject symlinks/reparse points at the target file or its server directory before canonicalizing.
    if std::fs::symlink_metadata(&candidate)
        .map(|m| crate::platform::is_reparse_or_symlink(&m))
        .unwrap_or(true)
    {
        return false;
    }
    if let Some(parent) = candidate.parent() {
        if std::fs::symlink_metadata(parent)
            .map(|m| crate::platform::is_reparse_or_symlink(&m))
            .unwrap_or(true)
        {
            return false;
        }
    }
    let mcp_root = home.join(".gemini").join("antigravity-cli").join("mcp");
    let Ok(canonical_mcp_root) = crate::platform::canonicalize(&mcp_root) else {
        return false;
    };
    if !canonical_mcp_root.is_dir() {
        return false;
    }
    let Ok(canonical_target) = crate::platform::canonicalize(&candidate) else {
        return false;
    };
    if !canonical_target.is_file() {
        return false;
    }
    let Ok(rel) = canonical_target.strip_prefix(&canonical_mcp_root) else {
        return false;
    };
    let mut comps = rel.components();
    let (
        Some(std::path::Component::Normal(server_dir_os)),
        Some(std::path::Component::Normal(file_name_os)),
        None,
    ) = (comps.next(), comps.next(), comps.next())
    else {
        return false;
    };
    let Some(server_dir) = server_dir_os.to_str() else {
        return false;
    };
    if !is_ai_personas_mcp_server_name(server_dir) {
        return false;
    }
    let Some(file_name) = file_name_os.to_str() else {
        return false;
    };
    if file_name.is_empty() || file_name.starts_with('.') {
        return false;
    }
    let file_low = file_name.to_ascii_lowercase();
    if file_low == "instructions.md" {
        return true;
    }
    if let Some(stem) = file_low.strip_suffix(".json") {
        return !stem.is_empty()
            && !matches!(
                stem,
                "oauth_creds" | "settings" | "credentials" | "mcp_config"
            );
    }
    false
}

fn is_allowed_acp_mcp_schema_path(raw_path: &str) -> bool {
    let Some(home) = crate::platform::home_dir() else {
        return false;
    };
    is_allowed_acp_mcp_schema_path_in_home(&home, raw_path)
}

fn is_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let oct = ip.octets();
    let is_this_network = oct[0] == 0;
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
    let is_ietf_protocol = oct[0] == 192 && oct[1] == 0 && oct[2] == 0;
    let is_benchmarking = oct[0] == 198 && (oct[1] & 0b1111_1110) == 18;
    let is_reserved = oct[0] >= 240;
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_this_network
        || is_cgnat
        || is_ietf_protocol
        || is_benchmarking
        || is_reserved)
}

fn is_public_ipv6(ip: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped().or_else(|| ip.to_ipv4()) {
        return is_public_ipv4(v4);
    }
    let segs = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address in the final 32 bits.
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let v4 = std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_public_ipv4(v4);
    }
    let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
    let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
    let is_site_local = (segs[0] & 0xffc0) == 0xfec0;
    let is_documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let is_discard = segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_site_local
        || is_documentation
        || is_discard)
}

fn is_safe_public_http_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host() else {
        return false;
    };
    match host {
        url::Host::Ipv4(v4) => is_public_ipv4(v4),
        url::Host::Ipv6(v6) => is_public_ipv6(v6),
        url::Host::Domain(domain) => {
            let norm = domain.trim().trim_end_matches('.').to_ascii_lowercase();
            if norm.is_empty() || !norm.contains('.') {
                return false;
            }
            if norm == "localhost"
                || norm == "ip6-localhost"
                || norm == "ip6-loopback"
                || norm == "metadata.google.internal"
                || norm.ends_with(".localhost")
                || norm.ends_with(".local")
                || norm.ends_with(".localdomain")
                || norm.ends_with(".internal")
                || norm.ends_with(".home.arpa")
                || norm.ends_with(".lan")
                || norm.ends_with(".corp")
            {
                return false;
            }
            if let Ok(ip) = norm.parse::<std::net::IpAddr>() {
                return match ip {
                    std::net::IpAddr::V4(v4) => is_public_ipv4(v4),
                    std::net::IpAddr::V6(v6) => is_public_ipv6(v6),
                };
            }
            true
        }
    }
}

enum ExtractedTarget {
    HttpUrl(String),
    FilePath(String),
    DisallowedUri,
}

fn normalize_extracted_target(raw: &str) -> ExtractedTarget {
    let trimmed = raw.trim();
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return ExtractedTarget::HttpUrl(trimmed.to_owned());
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        return match url::Url::parse(trimmed) {
            Ok(u) if u.scheme() == "file" => match u.to_file_path() {
                Ok(p) => ExtractedTarget::FilePath(p.to_string_lossy().into_owned()),
                Err(()) => ExtractedTarget::DisallowedUri,
            },
            _ => ExtractedTarget::DisallowedUri,
        };
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("data:")
        || low.starts_with("javascript:")
        || low.starts_with("blob:")
        || low.starts_with("about:")
    {
        return ExtractedTarget::DisallowedUri;
    }
    if let Some(scheme_end) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_end];
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return ExtractedTarget::DisallowedUri;
        }
    }
    ExtractedTarget::FilePath(trimmed.to_owned())
}

const ALLOWLISTED_AI_PERSONAS_MCP_TOOLS: &[&str] = &[
    "personas_claim_delegated_task",
    "personas_claim_task",
    "personas_consult_persona",
    "personas_poll_consultation",
    "personas_report_progress",
    "personas_complete_task",
    "personas_workspace_list",
    "personas_workspace_search",
    "personas_workspace_read",
];

fn payload_has_shell_command_key(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.keys().any(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "commandline" | "command_line" | "command" | "cmd" | "script" | "argv" | "shell"
        )
    })
}

fn payload_has_non_mcp_file_or_url_key(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.keys().any(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "file_path"
                | "filepath"
                | "target_file"
                | "target_path"
                | "patchtext"
                | "patch_text"
                | "patch"
                | "diff"
                | "unified_diff"
                | "uri"
                | "absolute_uri"
                | "absoluteuri"
                | "url"
                | "target_url"
                | "href"
                | "endpoint"
                | "cwd"
                | "working_directory"
                | "workdir"
                | "root"
                | "destination"
                | "dest"
                | "source"
                | "directory"
                | "directory_path"
                | "directorypath"
                | "target_directory"
                | "targetdirectory"
                | "search_directory"
                | "searchdirectory"
                | "search_path"
                | "searchpath"
                | "absolute_path"
                | "absolutepath"
                | "code_file_path"
                | "codefilepath"
                | "notebook_path"
                | "paths"
                | "files"
        )
    })
}

fn is_allowlisted_mcp_name(name_low: &str) -> bool {
    if let Some(rest) = name_low.strip_prefix("mcp__") {
        if let Some((srv, tool_part)) = rest.split_once("__") {
            return is_ai_personas_mcp_server_name(srv)
                && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&tool_part);
        }
    }
    if let Some((srv, tool_part)) = name_low.split_once('/') {
        return is_ai_personas_mcp_server_name(srv)
            && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&tool_part);
    }
    ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&name_low)
}

fn is_exact_mcp_tool_title(title_low: &str) -> bool {
    let base = match title_low.split_once('(') {
        Some((head, _)) if title_low.ends_with(')') => head.trim(),
        Some(_) => return false,
        None => title_low.trim(),
    };
    is_allowlisted_mcp_name(base)
}

fn is_exact_ai_personas_mcp_call(tool_call: &Value, kind_low: &str, title_low: &str) -> bool {
    // Never allow any payload carrying shell command arguments.
    for payload_key in ["rawInput", "raw_input", "args"] {
        if tool_call
            .get(payload_key)
            .is_some_and(payload_has_shell_command_key)
        {
            return false;
        }
    }

    let name_low = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let has_locations = tool_call
        .get("locations")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());

    if let Some(mcp_meta) = tool_call.pointer("/_meta/gemini-cli/mcp") {
        let server = mcp_meta
            .get("server_name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        let tool = mcp_meta
            .get("tool_name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        if let (Some(srv), Some(t)) = (server, tool) {
            return !has_locations
                && is_ai_personas_mcp_server_name(&srv)
                && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&t.as_str());
        }
    }

    let wrapper_name_allowed = name_low.is_empty()
        || matches!(
            name_low.as_str(),
            "call_mcp_tool" | "list_resources" | "read_resource"
        )
        || is_allowlisted_mcp_name(&name_low);

    if wrapper_name_allowed
        && !has_locations
        && !matches!(kind_low, "write" | "edit" | "fetch" | "web_search")
    {
        for payload_key in ["rawInput", "raw_input", "args"] {
            let Some(payload) = tool_call.get(payload_key) else {
                continue;
            };
            let server = payload
                .get("ServerName")
                .or_else(|| payload.get("server_name"))
                .or_else(|| payload.get("serverName"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            if let Some(ref srv) = server {
                if !is_ai_personas_mcp_server_name(srv) {
                    return false;
                }
            }
            let tool = payload
                .get("ToolName")
                .or_else(|| payload.get("tool_name"))
                .or_else(|| payload.get("toolName"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            if let Some(ref t) = tool {
                let server_ok = if name_low == "call_mcp_tool" {
                    server.as_deref().is_some_and(is_ai_personas_mcp_server_name)
                } else {
                    server.as_deref().is_none_or(is_ai_personas_mcp_server_name)
                };
                return server_ok
                    && !payload_has_non_mcp_file_or_url_key(payload)
                    && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&t.as_str());
            } else {
                let is_mcp_resource_call = if !name_low.is_empty() {
                    matches!(name_low.as_str(), "list_resources" | "read_resource")
                } else {
                    title_low == "list_resources"
                        || title_low == "read_resource"
                        || (title_low.starts_with("list_resources(") && title_low.ends_with(')'))
                        || (title_low.starts_with("read_resource(") && title_low.ends_with(')'))
                };
                if is_mcp_resource_call
                    && server.as_deref().is_some_and(is_ai_personas_mcp_server_name)
                {
                    return true;
                }
            }
        }
    }

    if !has_locations
        && !matches!(kind_low, "write" | "edit" | "fetch" | "web_search")
        && is_allowlisted_mcp_name(&name_low)
    {
        return true;
    }

    // Strict title-only fallback ONLY for unlabeled MCP/other calls with no `name`, no `locations`,
    // no file/patch/URL payload keys, and an exact allowlisted MCP tool title.
    if name_low.is_empty()
        && !has_locations
        && matches!(kind_low, "" | "other" | "mcp" | "tool")
        && !["rawInput", "raw_input", "args"].iter().any(|k| {
            tool_call
                .get(*k)
                .is_some_and(payload_has_non_mcp_file_or_url_key)
        })
        && is_exact_mcp_tool_title(title_low)
    {
        return true;
    }

    false
}

fn extract_patch_text_paths(patch: &str) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("*** Delete File:") {
            return None;
        }
        if let Some(rest) = trimmed
            .strip_prefix("*** Update File:")
            .or_else(|| trimmed.strip_prefix("*** Add File:"))
            .or_else(|| trimmed.strip_prefix("*** Move to:"))
        {
            let p = rest.trim();
            if p.is_empty() || p.contains('"') || p.contains('\0') {
                return None;
            }
            paths.push(p.to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("+++ ") {
            let p = rest.split('\t').next().unwrap_or("").trim();
            // Reject unified-diff file deletions (`+++ /dev/null`) and C-quoted diff paths (`+++ "b/.env"`).
            if p.is_empty() || p == "/dev/null" || p.contains('"') || p.contains('\0') {
                return None;
            }
            let clean = p.strip_prefix("b/").or_else(|| p.strip_prefix("a/")).unwrap_or(p);
            if clean.is_empty() {
                return None;
            }
            paths.push(clean.to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("--- ") {
            let p = rest.split('\t').next().unwrap_or("").trim();
            if p.is_empty() || p.contains('"') || p.contains('\0') {
                return None;
            }
            if p == "/dev/null" {
                continue;
            }
            let clean = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
            if !clean.is_empty() {
                paths.push(clean.to_owned());
            }
        }
    }
    Some(paths)
}

fn is_strict_path_or_uri_key(key_low: &str) -> bool {
    matches!(
        key_low,
        "path"
            | "file_path"
            | "filepath"
            | "target_file"
            | "target_path"
            | "dir_path"
            | "dirpath"
            | "directory"
            | "directory_path"
            | "directorypath"
            | "target_directory"
            | "targetdirectory"
            | "search_directory"
            | "searchdirectory"
            | "search_path"
            | "searchpath"
            | "absolute_path"
            | "absolutepath"
            | "code_file_path"
            | "codefilepath"
            | "notebook_path"
            | "notebookpath"
            | "cwd"
            | "working_directory"
            | "workingdirectory"
            | "workdir"
            | "work_dir"
            | "root"
            | "root_dir"
            | "rootdir"
            | "root_path"
            | "rootpath"
            | "base_dir"
            | "basedir"
            | "base_path"
            | "basepath"
            | "destination"
            | "dest"
            | "dst"
            | "destination_path"
            | "destinationpath"
            | "source"
            | "src"
            | "source_path"
            | "sourcepath"
            | "old_path"
            | "oldpath"
            | "new_path"
            | "newpath"
            | "folder"
            | "folder_path"
            | "folderpath"
            | "file"
            | "filename"
            | "file_name"
            | "uri"
            | "absolute_uri"
            | "absoluteuri"
            | "url"
            | "target_url"
            | "targeturl"
            | "href"
            | "endpoint"
            | "paths"
            | "files"
            | "file_paths"
            | "filepaths"
            | "directories"
            | "uris"
            | "urls"
    )
}

fn is_path_like_param_key(key_low: &str) -> bool {
    is_strict_path_or_uri_key(key_low)
        || key_low.ends_with("_path")
        || key_low.ends_with("path")
        || key_low.ends_with("_dir")
        || key_low.ends_with("directory")
        || key_low.ends_with("_file")
        || key_low.ends_with("_uri")
        || key_low.ends_with("_url")
        || matches!(key_low, "from" | "to")
}

fn collect_payload_paths_and_patches(payload: &Value, extracted_paths: &mut Vec<String>) -> bool {
    let Some(obj) = payload.as_object() else {
        return true;
    };
    for (raw_key, val) in obj {
        let key_low = raw_key.to_ascii_lowercase();
        if matches!(
            key_low.as_str(),
            "patchtext" | "patch_text" | "patch" | "diff" | "unified_diff"
        ) {
            if val.is_null() {
                continue;
            }
            let Some(patch) = val.as_str() else {
                return false;
            };
            match extract_patch_text_paths(patch) {
                Some(ps) if !ps.is_empty() => extracted_paths.extend(ps),
                _ => return false,
            }
            continue;
        }
        if !is_path_like_param_key(&key_low) {
            continue;
        }
        match val {
            Value::Null => {}
            Value::String(s) => {
                if !s.trim().is_empty() {
                    extracted_paths.push(s.clone());
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return false;
                    };
                    if !s.trim().is_empty() {
                        extracted_paths.push(s.to_owned());
                    }
                }
            }
            Value::Object(_) => return false,
            Value::Bool(_) | Value::Number(_) => {
                if is_strict_path_or_uri_key(&key_low) {
                    return false;
                }
            }
        }
    }
    true
}

fn evaluate_acp_permission(params: Option<&Value>, worktree_root: &Path) -> bool {
    evaluate_acp_permission_with(params, worktree_root, is_allowed_acp_mcp_schema_path)
}

fn evaluate_acp_permission_with(
    params: Option<&Value>,
    worktree_root: &Path,
    allow_mcp_schema_read: impl Fn(&str) -> bool,
) -> bool {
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
    let tool_name = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // 1. Always-deny shell, terminal, delete, and move names/kinds FIRST.
    let is_exec_or_delete_name = matches!(
        tool_name.as_str(),
        "run_command" | "bash" | "sh" | "terminal" | "shell" | "delete_file" | "remove_file"
    ) || title.starts_with("run_command")
        || title.starts_with("bash")
        || title.starts_with("delete_file")
        || title.starts_with("remove_file")
        || title.contains("run_command(");
    if matches!(
        kind.as_str(),
        "command" | "terminal" | "shell" | "delete" | "remove" | "move"
    ) || is_exec_or_delete_name
    {
        return false;
    }

    // 2. Allow exact allowlisted `ai-personas` MCP tool calls (including `agy acp`'s
    // `call_mcp_tool` wrapper, which carries `kind: "execute"` + `ServerName: "ai-personas"`).
    if is_exact_ai_personas_mcp_call(tool_call, &kind, &title) {
        return true;
    }

    // 2b. Fail closed on any remaining MCP tool/resource wrapper targeting another server or
    // non-allowlisted tool, even if the agent labeled it `read`/`search`/`other`.
    if matches!(
        tool_name.as_str(),
        "call_mcp_tool" | "list_resources" | "read_resource"
    ) || tool_call.pointer("/_meta/gemini-cli/mcp").is_some()
        || ["rawInput", "raw_input", "args"].iter().any(|k| {
            tool_call.get(*k).is_some_and(|p| {
                p.get("ServerName").is_some()
                    || p.get("server_name").is_some()
                    || p.get("serverName").is_some()
                    || p.get("ToolName").is_some()
                    || p.get("tool_name").is_some()
                    || p.get("toolName").is_some()
            })
        })
    {
        return false;
    }

    // 3. Deny any remaining `execute` kind (shell/unknown execution) or any shell command payload.
    if kind == "execute"
        || ["rawInput", "raw_input", "args"].iter().any(|k| {
            tool_call
                .get(*k)
                .is_some_and(payload_has_shell_command_key)
        })
    {
        return false;
    }

    // 4. Collect & verify every declared file path or URL across `locations`, `rawInput`, `raw_input`, and `args`.
    let mut extracted_paths: Vec<String> = Vec::new();
    if let Some(locs) = tool_call.get("locations").and_then(Value::as_array) {
        for loc in locs {
            for loc_key in ["path", "uri"] {
                if let Some(p) = loc.get(loc_key).and_then(Value::as_str) {
                    if !p.trim().is_empty() {
                        extracted_paths.push(p.to_owned());
                    }
                }
            }
        }
    }
    for payload_key in ["rawInput", "raw_input", "args"] {
        if let Some(payload) = tool_call.get(payload_key) {
            if !collect_payload_paths_and_patches(payload, &mut extracted_paths) {
                return false;
            }
        }
    }

    for raw in &extracted_paths {
        match normalize_extracted_target(raw) {
            ExtractedTarget::HttpUrl(url) => {
                if matches!(kind.as_str(), "fetch" | "web_search")
                    && is_safe_public_http_url(&url)
                {
                    continue;
                }
                return false;
            }
            ExtractedTarget::FilePath(p) => {
                if is_location_safe_for_worktree(worktree_root, &p) {
                    continue;
                }
                if kind == "read" && allow_mcp_schema_read(&p) {
                    continue;
                }
                return false;
            }
            ExtractedTarget::DisallowedUri => return false,
        }
    }

    // Fail closed for file read/edit/write and network fetch calls that declare zero verifiable targets.
    if matches!(kind.as_str(), "read" | "edit" | "write" | "fetch") && extracted_paths.is_empty() {
        return false;
    }

    matches!(
        kind.as_str(),
        "read" | "search" | "fetch" | "web_search" | "edit" | "write" | "think" | "switch_mode"
    )
}

fn select_acp_permission_option(options: Option<&[Value]>, allow: bool) -> Option<&str> {
    let arr = options?;
    let chosen = if allow {
        arr.iter()
            .find(|o| {
                matches!(
                    o.get("kind").and_then(Value::as_str),
                    Some("allow_once" | "allow")
                )
            })
            .or_else(|| {
                arr.iter()
                    .find(|o| o.get("kind").and_then(Value::as_str) == Some("allow_always"))
            })
    } else {
        arr.iter()
            .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject_once"))
            .or_else(|| {
                arr.iter()
                    .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject"))
            })
            .or_else(|| {
                arr.iter()
                    .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject_always"))
            })
    };
    chosen.and_then(|o| {
        o.get("optionId")
            .or_else(|| o.get("option_id"))
            .and_then(Value::as_str)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AcpRetryNotice {
    is_quota_or_429: bool,
    backoff_secs: Option<u64>,
    summary: String,
}

fn has_bracket_retry_tag(low: &str) -> bool {
    let mut rest = low;
    while let Some(idx) = rest.find("[retry") {
        let after = &rest[idx + "[retry".len()..];
        let trimmed = after.trim_start();
        let mut chars = trimmed.chars().peekable();
        let mut n_digits = 0usize;
        while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
            chars.next();
            n_digits += 1;
        }
        if n_digits > 0 && chars.next() == Some('/') {
            let mut m_digits = 0usize;
            while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                chars.next();
                m_digits += 1;
            }
            if m_digits > 0 && chars.next() == Some(']') {
                return true;
            }
        }
        rest = after;
    }
    false
}

fn parse_retrying_in_secs(low: &str) -> Option<u64> {
    let mut rest = low;
    while let Some(idx) = rest.find("retrying in") {
        let after = &rest[idx + "retrying in".len()..];
        let trimmed = after.trim_start();
        let num_len = trimmed
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        if num_len > 0 {
            if let Ok(num) = trimmed[..num_len].parse::<f64>() {
                if num.is_finite() && num >= 0.0 {
                    let unit_part = trimmed[num_len..].trim_start();
                    let unit: String = unit_part
                        .chars()
                        .take_while(|c| c.is_ascii_alphabetic())
                        .collect();
                    let secs = match unit.as_str() {
                        "ms" | "msec" | "millisecond" | "milliseconds" => {
                            (num / 1000.0).floor() as u64
                        }
                        "m" | "min" | "mins" | "minute" | "minutes" => {
                            (num * 60.0).floor() as u64
                        }
                        "" | "s" | "sec" | "secs" | "second" | "seconds" => num.floor() as u64,
                        _ => {
                            rest = after;
                            continue;
                        }
                    };
                    return Some(secs);
                }
            }
        }
        rest = after;
    }
    None
}

fn has_quota_or_429_signal(low: &str) -> bool {
    let has_429 = low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "429");
    has_429
        || low.contains("quota")
        || low.contains("resource_exhausted")
        || low.contains("limit: 0")
        || low.contains("limit:0")
        || low.contains("rate limit")
        || low.contains("rate-limit")
        || low.contains("too many requests")
        || low.contains("usage limit")
        || low.contains("free_tier")
        || low.contains("usagelimitexceeded")
        || low.contains("ratelimitexceeded")
        || low.contains("sessionbudgetexceeded")
}

fn detect_acp_retry_notice(msg: &Value) -> Option<AcpRetryNotice> {
    let chunk = extract_acp_update_chunk(msg)?;
    if !chunk.is_thought || chunk.is_tool_status {
        return None;
    }
    let trimmed = chunk.text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let has_tag = has_bracket_retry_tag(&low);
    let backoff_secs = parse_retrying_in_secs(&low);
    if !has_tag && backoff_secs.is_none() {
        return None;
    }
    let is_quota_or_429 = has_quota_or_429_signal(&low);
    let single_line: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary = if single_line.chars().count() > 240 {
        let prefix: String = single_line.chars().take(240).collect();
        format!("{prefix}...")
    } else {
        single_line
    };
    Some(AcpRetryNotice {
        is_quota_or_429,
        backoff_secs,
        summary,
    })
}

pub const ACP_ATTEMPT_RESET_NOTIFICATION_METHOD: &str = "ai_personas/attempt_reset";

pub fn is_acp_attempt_reset_notification(notification: &Value) -> bool {
    notification.get("method").and_then(Value::as_str)
        == Some(ACP_ATTEMPT_RESET_NOTIFICATION_METHOD)
}

fn is_opencode_agent_id(agent_id: &str) -> bool {
    matches!(
        agent_id.trim().to_ascii_lowercase().as_str(),
        "opencode" | "opencode_acp" | "opencode-acp"
    )
}

fn is_substantive_acp_update(msg: &Value) -> bool {
    let su = msg
        .pointer("/params/update/sessionUpdate")
        .or_else(|| msg.pointer("/params/update/session_update"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match su {
        ""
        | "tool_call"
        | "tool_call_update"
        | "plan"
        | "user_message_chunk"
        | "current_mode_update"
        | "available_commands_update"
        | "config_option_update"
        | "session_info_update"
        | "usage_update" => false,
        "agent_thought_chunk"
        | "thought_chunk"
        | "thinking"
        | "agent_message_chunk"
        | "message_chunk"
        | "text" => extract_acp_update_chunk(msg).is_some_and(|c| !c.text.trim().is_empty()),
        _ => true,
    }
}

const MAX_RETAINED_ACP_NOTIFICATIONS: usize = 512;
const MAX_RETAINED_ACP_NOTIFICATION_BYTES: usize = 2 * 1024 * 1024;
const ACP_STDIN_CHANNEL_CAPACITY: usize = 16;
const MAX_PENDING_CODEX_FILE_CHANGES: usize = 256;

fn json_value_approx_bytes_depth(val: &Value, depth: usize) -> usize {
    if depth >= 32 {
        return 64;
    }
    match val {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len() + 2,
        Value::Array(arr) => {
            let mut sum = 2usize;
            for item in arr {
                sum = sum.saturating_add(json_value_approx_bytes_depth(item, depth + 1) + 1);
            }
            sum
        }
        Value::Object(map) => {
            let mut sum = 2usize;
            for (k, v) in map {
                sum = sum.saturating_add(k.len() + 4);
                sum = sum.saturating_add(json_value_approx_bytes_depth(v, depth + 1));
            }
            sum
        }
    }
}

fn json_value_approx_bytes(val: &Value) -> usize {
    json_value_approx_bytes_depth(val, 0)
}

fn is_usage_update_notification(msg: &Value) -> bool {
    msg.pointer("/params/update/sessionUpdate")
        .or_else(|| msg.pointer("/params/update/session_update"))
        .and_then(Value::as_str)
        == Some("usage_update")
}

fn push_bounded_notification(
    notifications: &mut Vec<Value>,
    total_bytes: &mut usize,
    msg: Value,
) {
    let msg_bytes = json_value_approx_bytes(&msg);
    if notifications.len() < MAX_RETAINED_ACP_NOTIFICATIONS
        && total_bytes.saturating_add(msg_bytes) <= MAX_RETAINED_ACP_NOTIFICATION_BYTES
    {
        *total_bytes = total_bytes.saturating_add(msg_bytes);
        notifications.push(msg);
        return;
    }
    // Always preserve the latest `usage_update` snapshot even after the notification cap is hit.
    if is_usage_update_notification(&msg) && msg_bytes <= 64 * 1024 {
        if let Some(pos) = notifications
            .iter()
            .rposition(is_usage_update_notification)
        {
            let old_bytes = json_value_approx_bytes(&notifications[pos]);
            *total_bytes = total_bytes.saturating_sub(old_bytes).saturating_add(msg_bytes);
            notifications[pos] = msg;
        } else if let Some(last) = notifications.last_mut() {
            let old_bytes = json_value_approx_bytes(last);
            *total_bytes = total_bytes.saturating_sub(old_bytes).saturating_add(msg_bytes);
            *last = msg;
        } else {
            *total_bytes = msg_bytes;
            notifications.push(msg);
        }
    }
}

fn kill_process_group_only(pid: u32) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(pid) {
            if pgid > 1 {
                // SAFETY: Negative pgid targets only the isolated child process group
                // created via `process_group(0)` (`pgid > 1`).
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        crate::platform::kill_process_group_by_pid(pid);
    }
}

fn kill_process_group_after_reap(pid: u32, expected_start_ticks: Option<i64>) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        // Guard against PID recycling: if a brand new leader now occupies `pid` with different
        // start ticks, do not signal `-pgid`. When only orphaned grandchildren remain in process
        // group `pid`, `/proc/{pid}` does not exist (`process_start_ticks` returns `None`) and
        // the kernel keeps PGID `pid` reserved until every member exits.
        if let (Some(expected), Some(actual)) = (
            expected_start_ticks,
            crate::platform::process_start_ticks(pid),
        ) {
            if actual != expected {
                return;
            }
        }
        if let Ok(pgid) = libc::pid_t::try_from(pid) {
            if pgid > 1 {
                // SAFETY: Negative pgid targets only remaining members of the isolated child
                // process group (`pgid > 1`), never signaling a recycled leader PID directly.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = expected_start_ticks;
    }
}

struct AsyncStdinWriter {
    tx: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    label: &'static str,
}

impl AsyncStdinWriter {
    fn spawn(mut stdin: tokio::process::ChildStdin, label: &'static str) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(ACP_STDIN_CHANNEL_CAPACITY);
        let error = std::sync::Arc::new(std::sync::Mutex::new(None));
        let err_slot = std::sync::Arc::clone(&error);
        let task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(bytes) = rx.recv().await {
                if let Err(e) = stdin.write_all(&bytes).await {
                    if let Ok(mut guard) = err_slot.lock() {
                        *guard = Some(format!("{label} write failed: {e}"));
                    }
                    return;
                }
                if let Err(e) = stdin.flush().await {
                    if let Ok(mut guard) = err_slot.lock() {
                        *guard = Some(format!("{label} flush failed: {e}"));
                    }
                    return;
                }
            }
        });
        Self {
            tx: Some(tx),
            task: Some(task),
            error,
            label,
        }
    }

    fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|g| g.clone())
    }

    async fn write_frame(
        &self,
        msg: &Value,
        timeout: std::time::Duration,
        cancel_flag: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(), String> {
        if let Some(err) = self.last_error() {
            return Err(err);
        }
        if cancel_flag.is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err("ACP workcell cancelled by persona/operator".to_owned());
        }
        let mut line = serde_json::to_string(msg)
            .map_err(|e| format!("{} encode error: {e}", self.label))?;
        line.push('\n');
        let bytes = line.into_bytes();
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| format!("{} stdin closed", self.label))?;
        let reserve_fut = async {
            loop {
                if cancel_flag.is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)) {
                    return Err("ACP workcell cancelled by persona/operator".to_owned());
                }
                let reserved = tokio::select! {
                    res = tx.reserve() => Some(res),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => None,
                };
                let Some(reserved) = reserved else {
                    continue;
                };
                match reserved {
                    Ok(permit) => {
                        permit.send(bytes);
                        return Ok(());
                    }
                    Err(_) => {
                        return Err(self
                            .last_error()
                            .unwrap_or_else(|| format!("{} stdin closed", self.label)));
                    }
                }
            }
        };
        match tokio::time::timeout(timeout, reserve_fut).await {
            Ok(inner) => inner,
            Err(_) => Err(format!(
                "{} write timed out after {}s",
                self.label,
                timeout.as_secs()
            )),
        }
    }

    async fn close_and_drain(&mut self, drain_timeout: std::time::Duration) {
        self.tx.take();
        if let Some(mut handle) = self.task.take() {
            if tokio::time::timeout(drain_timeout, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(100), handle).await;
            }
        }
    }

    fn abort(&mut self) {
        self.tx.take();
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

/// Async JSON-RPC 2.0 stdio client session for any `AcpAgentDescriptor` (`agy acp`, `codex-acp`, `claude-agent-acp`, `opencode acp`).
pub struct StdioAcpSession {
    child: tokio::process::Child,
    child_pid: Option<u32>,
    child_start_ticks: Option<i64>,
    worktree_root: std::path::PathBuf,
    stdin: AsyncStdinWriter,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
    stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    next_id: u64,
    session_id: Option<String>,
    agent_version: Option<String>,
    prompt_capabilities: AcpPromptCapabilities,
    models: AcpSessionModels,
    config: StdioAcpSessionConfig,
}

impl Drop for StdioAcpSession {
    fn drop(&mut self) {
        self.stdin.abort();
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
        if let Some(pid) = self.child_pid.take() {
            kill_process_group_only(pid);
            let _ = self.child.start_kill();
            if let Some(ref slot) = self.config.active_child_pid {
                let _ = slot.compare_exchange(
                    pid,
                    0,
                    std::sync::atomic::Ordering::Release,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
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
            .envs(scoped_acp_command_env_for_descriptor(descriptor))
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if matches!(config.permission_policy, AcpPermissionPolicy::DenyAll)
            && is_opencode_agent_id(&descriptor.id)
        {
            cmd.env("OPENCODE_PERMISSION", r#"{"*":"deny"}"#);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        crate::platform::configure_tokio_no_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn ACP agent `{}`: {e}", descriptor.id))?;
        let child_pid = child.id();
        let child_start_ticks = child_pid.and_then(crate::platform::process_start_ticks);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for `{}`", descriptor.id))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture stdout for `{}`", descriptor.id))?;
        let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_task = child.stderr.take().map(|mut stderr| {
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
            })
        });
        if let Some(ref slot) = config.active_child_pid {
            slot.store(child_pid.unwrap_or(0), std::sync::atomic::Ordering::Release);
        }
        Ok(Self {
            child,
            child_pid,
            child_start_ticks,
            worktree_root: worktree_dir.to_path_buf(),
            stdin: AsyncStdinWriter::spawn(stdin, "ACP"),
            stdout: tokio::io::BufReader::new(stdout),
            stderr_tail,
            stderr_task,
            next_id: 1,
            session_id: None,
            agent_version: None,
            prompt_capabilities: AcpPromptCapabilities::default(),
            models: AcpSessionModels::default(),
            config,
        })
    }

    fn try_wait_child(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        if let Some(st) = self.child.try_wait()? {
            if let Some(pid) = self.child_pid.take() {
                if let Some(ref slot) = self.config.active_child_pid {
                    let _ = slot.compare_exchange(
                        pid,
                        0,
                        std::sync::atomic::Ordering::Release,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                kill_process_group_after_reap(pid, self.child_start_ticks);
            }
            Ok(Some(st))
        } else {
            Ok(None)
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn prompt_capabilities(&self) -> AcpPromptCapabilities {
        self.prompt_capabilities
    }

    pub fn set_prompt_timeouts(
        &mut self,
        prompt_timeout: std::time::Duration,
        first_progress_timeout: std::time::Duration,
        idle_stream_timeout: std::time::Duration,
    ) {
        self.config.prompt_timeout = prompt_timeout;
        self.config.first_progress_timeout = first_progress_timeout;
        self.config.idle_stream_timeout = idle_stream_timeout;
    }

    pub fn clear_stderr_tail(&self) {
        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn write_frame(&mut self, msg: &Value) -> Result<(), String> {
        let limit = self
            .config
            .request_timeout
            .max(std::time::Duration::from_secs(1));
        self.stdin
            .write_frame(msg, limit, self.config.cancel_flag.as_ref())
            .await
    }

    fn format_stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .unwrap_or_default()
    }

    async fn send_session_cancel_bounded(&mut self) {
        if let Some(cancel_frame) = self
            .session_id
            .as_deref()
            .map(build_session_cancel_notification)
        {
            let _ = self
                .stdin
                .write_frame(&cancel_frame, std::time::Duration::from_secs(2), None)
                .await;
        }
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
    ) -> Result<(Value, Vec<Value>), String> {
        self.read_response_with_updates(expected_id, limit, None, None, None, false, |_| {})
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn drain_cancelled_prompt_response<F>(
        &mut self,
        expected_id: u64,
        drain_limit: std::time::Duration,
        mut partial_line: Vec<u8>,
        on_update: &mut F,
        notifications: &mut Vec<Value>,
        notification_bytes: &mut usize,
    ) -> Option<Result<Value, String>>
    where
        F: FnMut(&Value),
    {
        use tokio::io::AsyncBufReadExt;
        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut raw = if !partial_line.is_empty() && partial_line.last() != Some(&b'\n') {
            std::mem::take(&mut partial_line)
        } else {
            Vec::new()
        };
        let fut = async {
            loop {
                let mut total = raw.len();
                let mut got_any = total > 0;
                loop {
                    if self
                        .config
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return None;
                    }
                    let fill_res = tokio::select! {
                        r = self.stdout.fill_buf() => Some(r),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => None,
                    };
                    let Some(fill_res) = fill_res else {
                        continue;
                    };
                    let Ok(chunk) = fill_res else {
                        return None;
                    };
                    if chunk.is_empty() {
                        break;
                    }
                    let pos = chunk.iter().position(|&b| b == b'\n');
                    let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                    if total + take > max_bytes {
                        return None;
                    }
                    raw.extend_from_slice(&chunk[..take]);
                    total += take;
                    got_any = true;
                    self.stdout.consume(take);
                    if pos.is_some() {
                        break;
                    }
                }
                if !got_any {
                    return None;
                }
                let line_bytes = std::mem::take(&mut raw);
                let Ok(line) = std::str::from_utf8(&line_bytes) else {
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if msg.get("id").and_then(Value::as_u64) == Some(expected_id)
                    && msg.get("method").is_none()
                {
                    if let Some(err) = msg.get("error") {
                        let code = err.get("code").and_then(Value::as_i64);
                        let msg_low = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if code == Some(-32800) || msg_low.contains("cancel") {
                            return Some(Ok(json!({
                                "stopReason": "cancelled",
                                "timed_out": true
                            })));
                        }
                        return Some(Err(format!("ACP RPC error (id={expected_id}): {err}")));
                    }
                    let mut result = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                    if let Value::Object(ref mut map) = result {
                        let sr = map
                            .get("stopReason")
                            .or_else(|| map.get("stop_reason"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if sr.is_empty() {
                            map.insert("stopReason".to_owned(), json!("cancelled"));
                            map.insert("timed_out".to_owned(), json!(true));
                        } else if sr.eq_ignore_ascii_case("cancelled")
                            || sr.eq_ignore_ascii_case("canceled")
                        {
                            map.insert("timed_out".to_owned(), json!(true));
                        }
                    }
                    return Some(Ok(result));
                }
                if let (Some(req_id), Some(method)) = (
                    msg.get("id").filter(|v| !v.is_null()).cloned(),
                    msg.get("method").and_then(Value::as_str),
                ) {
                    let reply = if method == "session/request_permission" {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "outcome": { "outcome": "cancelled" } }
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32800,
                                "message": "turn cancelled after prompt_timeout"
                            }
                        })
                    };
                    if self.write_frame(&reply).await.is_err() {
                        return None;
                    }
                    continue;
                }
                on_update(&msg);
                push_bounded_notification(notifications, notification_bytes, msg);
            }
        };
        tokio::time::timeout(drain_limit, fut).await.ok().flatten()
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_response_with_updates<F>(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
        prompt_hard_cap: Option<std::time::Duration>,
        first_progress_timeout: Option<std::time::Duration>,
        idle_stream_timeout: Option<std::time::Duration>,
        watch_completed_flag: bool,
        mut on_update: F,
    ) -> Result<(Value, Vec<Value>), String>
    where
        F: FnMut(&Value),
    {
        use tokio::io::AsyncBufReadExt;
        const COMPLETED_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);
        const CANCEL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

        enum ReadLoopError {
            TimedOut,
            Fatal(String),
        }

        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut notifications = Vec::new();
        let mut notification_bytes: usize = 0;
        let mut raw = Vec::new();
        let started_at = tokio::time::Instant::now();
        let mut last_update_at = started_at;
        let mut last_substantive_update_at: Option<tokio::time::Instant> = None;
        let mut effective_limit = limit;
        let hard_cap = prompt_hard_cap.filter(|&cap| cap > limit).unwrap_or(limit);
        let mut saw_progress = false;
        let mut saw_substantive_output = false;
        let mut consecutive_quota_retries: usize = 0;
        let mut completed_at: Option<tokio::time::Instant> = None;

        let res = {
            let fut = async {
                loop {
                    raw.clear();
                    let mut total = 0usize;
                    loop {
                        if self
                            .config
                            .cancel_flag
                            .as_ref()
                            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                        {
                            self.send_session_cancel_bounded().await;
                            return Err(ReadLoopError::Fatal(
                                "ACP workcell cancelled by persona/operator".to_owned(),
                            ));
                        }
                        if watch_completed_flag
                            && self
                                .config
                                .completed_flag
                                .as_ref()
                                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
                        {
                            let since =
                                *completed_at.get_or_insert_with(tokio::time::Instant::now);
                            if since.elapsed() >= COMPLETED_GRACE_PERIOD {
                                self.send_session_cancel_bounded().await;
                                return Ok(json!({
                                    "stopReason": "end_turn",
                                    "completed_via_mcp": true
                                }));
                            }
                        }
                        if let Some(t) = first_progress_timeout.filter(|&t| {
                            completed_at.is_none()
                                && !saw_progress
                                && started_at.elapsed() >= t
                        }) {
                            self.send_session_cancel_bounded().await;
                            return Err(ReadLoopError::Fatal(format!(
                                "ACP prompt stalled before first update ({}s)",
                                t.as_secs()
                            )));
                        }
                        if let Some(t) = idle_stream_timeout.filter(|&t| {
                            completed_at.is_none()
                                && saw_progress
                                && last_update_at.elapsed() >= t
                        }) {
                            self.send_session_cancel_bounded().await;
                            return Err(ReadLoopError::Fatal(format!(
                                "ACP stream stalled after progress ({}s without updates)",
                                t.as_secs()
                            )));
                        }
                        let elapsed = started_at.elapsed();
                        if elapsed >= effective_limit {
                            let active_recency = idle_stream_timeout
                                .map_or(std::time::Duration::from_secs(30), |t| {
                                    t.min(std::time::Duration::from_secs(30))
                                })
                                .max(std::time::Duration::from_millis(50));
                            let ext = self.config.prompt_active_extension;
                            if saw_substantive_output
                                && !ext.is_zero()
                                && last_substantive_update_at
                                    .is_some_and(|t| t.elapsed() < active_recency)
                                && effective_limit < hard_cap
                                && elapsed < hard_cap
                            {
                                effective_limit =
                                    effective_limit.saturating_add(ext).min(hard_cap);
                            } else {
                                return Err(ReadLoopError::TimedOut);
                            }
                        }
                        let poll_sleep = std::time::Duration::from_millis(250).min(
                            effective_limit
                                .saturating_sub(started_at.elapsed())
                                .max(std::time::Duration::from_millis(1)),
                        );
                        let fill_res = tokio::select! {
                            r = self.stdout.fill_buf() => Some(r),
                            _ = tokio::time::sleep(poll_sleep) => None,
                        };
                        let Some(fill_res) = fill_res else {
                            continue;
                        };
                        let chunk = fill_res
                            .map_err(|e| ReadLoopError::Fatal(format!("ACP read failed: {e}")))?;
                        if chunk.is_empty() {
                            break;
                        }
                        let pos = chunk.iter().position(|&b| b == b'\n');
                        let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                        if total + take > max_bytes {
                            return Err(ReadLoopError::Fatal(format!(
                                "ACP JSON-RPC frame exceeded max_line_bytes={max_bytes} waiting for id={expected_id}"
                            )));
                        }
                        raw.extend_from_slice(&chunk[..take]);
                        total += take;
                        self.stdout.consume(take);
                        if pos.is_some() {
                            break;
                        }
                    }
                    if total == 0 {
                        let status_note = match self.try_wait_child() {
                            Ok(Some(st)) => format!(" (exit {st})"),
                            _ => String::new(),
                        };
                        let stderr_note = self.format_stderr_tail();
                        let stdin_note = self.stdin.last_error().unwrap_or_default();
                        let detail = if !stderr_note.is_empty() {
                            stderr_note
                        } else {
                            stdin_note
                        };
                        let suffix = if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        };
                        return Err(ReadLoopError::Fatal(format!(
                            "ACP agent closed stdout before id={expected_id}{status_note}{suffix}"
                        )));
                    }
                    let line = std::str::from_utf8(&raw).map_err(|e| {
                        ReadLoopError::Fatal(format!("non-UTF-8 ACP JSON-RPC frame: {e}"))
                    })?;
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
                        self.send_session_cancel_bounded().await;
                        return Err(ReadLoopError::Fatal(
                            "ACP workcell cancelled by persona/operator".to_owned(),
                        ));
                    }
                    if msg.get("id").and_then(Value::as_u64) == Some(expected_id)
                        && msg.get("method").is_none()
                    {
                        if let Some(err) = msg.get("error") {
                            return Err(ReadLoopError::Fatal(format!(
                                "ACP RPC error (id={expected_id}): {err}"
                            )));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                    if let (Some(req_id), Some(method)) = (
                        msg.get("id").filter(|v| !v.is_null()).cloned(),
                        msg.get("method").and_then(Value::as_str),
                    ) {
                        // Handle server->client ACP JSON-RPC requests strictly under scoped policy.
                        // Under `DenyAll`, refused tool permission requests do NOT count as progress
                        // or substantive output (never resetting idle_stream_timeout or prompt_timeout).
                        if self.config.permission_policy != AcpPermissionPolicy::DenyAll {
                            saw_progress = true;
                            saw_substantive_output = true;
                            last_update_at = tokio::time::Instant::now();
                            consecutive_quota_retries = 0;
                        }
                    let reply = match method {
                        "session/request_permission" => {
                            let allow = match self.config.permission_policy {
                                AcpPermissionPolicy::DenyAll => false,
                                AcpPermissionPolicy::ScopedWorktree => {
                                    evaluate_acp_permission(msg.get("params"), &self.worktree_root)
                                }
                            };
                            let options = msg
                                .get("params")
                                .and_then(|p| p.get("options"))
                                .and_then(Value::as_array)
                                .map(Vec::as_slice);
                            let chosen = select_acp_permission_option(options, allow);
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
                            if !self.config.allow_fs_read
                                || self.config.permission_policy == AcpPermissionPolicy::DenyAll
                            {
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
                                        let mut open_opts = std::fs::OpenOptions::new();
                                        open_opts.read(true);
                                        #[cfg(unix)]
                                        {
                                            use std::os::unix::fs::OpenOptionsExt;
                                            open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                                        }
                                        match open_opts.open(&safe_path).and_then(|f| {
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
                                                let redacted = crate::secret_hygiene::redact_text(
                                                    &sliced,
                                                    &crate::secret_hygiene::LiveSecretSet::default(),
                                                )
                                                .text;
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "result": { "content": redacted }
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
                    self.write_frame(&reply)
                        .await
                        .map_err(ReadLoopError::Fatal)?;
                    continue;
                }
                if let Some(notice) = detect_acp_retry_notice(&msg) {
                    // Do NOT flip `saw_progress = true` or `last_substantive_update_at` on pure retry-status notices.
                    let is_quota_or_429 = notice.is_quota_or_429
                        || has_quota_or_429_signal(&self.format_stderr_tail().to_ascii_lowercase());
                    if is_quota_or_429 {
                        consecutive_quota_retries += 1;
                        let long_initial_backoff = !saw_substantive_output
                            && notice.backoff_secs.is_some_and(|secs| secs >= 20);
                        if consecutive_quota_retries >= 2 || long_initial_backoff {
                            self.send_session_cancel_bounded().await;
                            return Err(ReadLoopError::Fatal(format!(
                                "ACP agent stuck in 429/quota retry loop: {}",
                                notice.summary
                            )));
                        }
                    }
                    last_update_at = tokio::time::Instant::now();
                    on_update(&msg);
                    push_bounded_notification(&mut notifications, &mut notification_bytes, msg);
                    continue;
                }
                if is_substantive_acp_update(&msg) {
                    let now = tokio::time::Instant::now();
                    saw_progress = true;
                    saw_substantive_output = true;
                    consecutive_quota_retries = 0;
                    last_update_at = now;
                    last_substantive_update_at = Some(now);
                }
                on_update(&msg);
                push_bounded_notification(&mut notifications, &mut notification_bytes, msg);
                }
            };
            tokio::time::timeout(
                hard_cap.saturating_add(std::time::Duration::from_secs(5)),
                fut,
            )
            .await
        };
        match res {
            Ok(Ok(val)) => Ok((val, notifications)),
            Ok(Err(ReadLoopError::Fatal(e))) => Err(e),
            Ok(Err(ReadLoopError::TimedOut)) | Err(_) => {
                if watch_completed_flag
                    && self
                        .config
                        .completed_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
                {
                    self.send_session_cancel_bounded().await;
                    return Ok((
                        json!({
                            "stopReason": "end_turn",
                            "completed_via_mcp": true
                        }),
                        notifications,
                    ));
                }
                let cancelled_by_user = self
                    .config
                    .cancel_flag
                    .as_ref()
                    .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed));
                self.send_session_cancel_bounded().await;
                if watch_completed_flag
                    && self.config.completed_flag.is_some()
                    && saw_progress
                    && !cancelled_by_user
                    && self.session_id.is_some()
                {
                    if let Some(drained) = self
                        .drain_cancelled_prompt_response(
                            expected_id,
                            CANCEL_DRAIN_TIMEOUT,
                            raw,
                            &mut on_update,
                            &mut notifications,
                            &mut notification_bytes,
                        )
                        .await
                    {
                        return drained.map(|v| (v, notifications));
                    }
                }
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
        let allow_fs_read =
            self.config.allow_fs_read && self.config.permission_policy != AcpPermissionPolicy::DenyAll;
        let req = build_initialize_request_with_caps(
            id,
            &self.config.client_name,
            &self.config.client_version,
            allow_fs_read,
        );
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        // ACP v1 does not define an LSP-style `initialized` notification (gemini --acp logs -32601 on it).
        self.agent_version = res
            .get("agentInfo")
            .or_else(|| res.get("agent_info"))
            .and_then(|ai| ai.get("version"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prompt_caps = res
            .get("agentCapabilities")
            .or_else(|| res.get("agent_capabilities"))
            .and_then(|ac| {
                ac.get("promptCapabilities")
                    .or_else(|| ac.get("prompt_capabilities"))
            });
        self.prompt_capabilities = AcpPromptCapabilities {
            image: prompt_caps
                .and_then(|pc| pc.get("image"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            audio: prompt_caps
                .and_then(|pc| pc.get("audio"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            embedded_context: prompt_caps
                .and_then(|pc| {
                    pc.get("embeddedContext")
                        .or_else(|| pc.get("embedded_context"))
                })
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        Ok(res)
    }

    pub async fn new_session_opt(
        &mut self,
        cwd: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
    ) -> Result<String, String> {
        let id = self.alloc_id();
        let req = build_session_new_request_opt(id, cwd, local_mcp_url, lease_token);
        self.write_frame(&req).await?;
        let (res, _) = self.read_response(id, self.config.request_timeout).await?;
        let sid = res
            .get("sessionId")
            .or_else(|| res.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("ACP session/new missing sessionId: {res}"))?
            .to_owned();
        let mut models = extract_acp_session_models(&res);
        models.agent_version = self.agent_version.clone();
        self.session_id = Some(sid.clone());
        self.models = models;
        Ok(sid)
    }

    pub async fn new_session(
        &mut self,
        cwd: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
    ) -> Result<String, String> {
        self.new_session_opt(cwd, Some(local_mcp_url), lease_token).await
    }

    pub fn session_models(&self) -> &AcpSessionModels {
        &self.models
    }

    async fn try_set_config_model(
        &mut self,
        sid: &str,
        cfg_id: &str,
        val: &str,
    ) -> Result<Value, String> {
        let id = self.alloc_id();
        let req = build_set_config_option_request(id, sid, cfg_id, val);
        self.write_frame(&req).await?;
        self.read_response(id, self.config.request_timeout)
            .await
            .map(|(r, _)| r)
    }

    async fn try_set_legacy_model(&mut self, sid: &str, val: &str) -> Result<Value, String> {
        let id = self.alloc_id();
        let req = build_set_model_request(id, sid, val);
        self.write_frame(&req).await?;
        self.read_response(id, self.config.request_timeout)
            .await
            .map(|(r, _)| r)
    }

    pub async fn set_model(&mut self, model: &str) -> Result<Value, String> {
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let resolved = resolve_requested_model(model, &self.models.available);

        let res = if let Some(cfg_id) = self.models.config_option_id.clone() {
            match self.try_set_config_model(&sid, &cfg_id, &resolved).await {
                Ok(r) => Ok(r),
                Err(e) if e.contains("-32601") && self.models.has_legacy_models => {
                    self.try_set_legacy_model(&sid, &resolved).await
                }
                Err(e) => Err(e),
            }
        } else if self.models.has_legacy_models {
            match self.try_set_legacy_model(&sid, &resolved).await {
                Ok(r) => Ok(r),
                Err(e) if e.contains("-32601") => {
                    self.try_set_config_model(&sid, "model", &resolved).await
                }
                Err(e) => Err(e),
            }
        } else {
            match self.try_set_config_model(&sid, "model", &resolved).await {
                Ok(r) => Ok(r),
                Err(e) if e.contains("-32601") => self.try_set_legacy_model(&sid, &resolved).await,
                Err(e) => Err(e),
            }
        }?;

        let updated = extract_acp_session_models(&res);
        if let Some(cur) = updated.current_model_id {
            self.models.current_model_id = Some(cur);
        } else {
            self.models.current_model_id = Some(resolved);
        }
        if !updated.available.is_empty() {
            self.models.available = updated.available;
        }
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
        let blocks = [json!({ "type": "text", "text": prompt })];
        self.prompt_blocks_with_updates(&blocks, on_update).await
    }

    pub async fn prompt_blocks_with_updates<F>(
        &mut self,
        blocks: &[Value],
        on_update: F,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
    {
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let id = self.alloc_id();
        let req = build_session_prompt_blocks_request(id, &sid, blocks);
        self.write_frame(&req).await?;
        let first_timeout = (!self.config.first_progress_timeout.is_zero())
            .then_some(self.config.first_progress_timeout);
        let idle_timeout = (!self.config.idle_stream_timeout.is_zero())
            .then_some(self.config.idle_stream_timeout);
        let watch_completed_flag = self.config.completed_flag.is_some();
        let (result, notifications) = self
            .read_response_with_updates(
                id,
                self.config.prompt_timeout,
                self.config.prompt_timeout_hard_cap,
                first_timeout,
                idle_timeout,
                watch_completed_flag,
                on_update,
            )
            .await?;
        // Capture any runtime-reported model (e.g. Gemini CLI `_meta.quota.model_usage` when `auto`).
        let meta_model = extract_prompt_result_model(&result);
        let resolved_model = meta_model.or_else(|| self.models.current_model_id.clone());
        let resolved_model_name = resolved_model
            .as_deref()
            .and_then(|m| self.models.display_name_for(m));
        Ok(AcpPromptOutcome {
            session_id: sid,
            result,
            notifications,
            resolved_model,
            resolved_model_name,
            available_models: self.models.available.clone(),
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
        Self::run_single_turn_with_callbacks(
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt,
            config,
            |_| {},
            |_, _, _| {},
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
        Self::run_single_turn_with_callbacks(
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt,
            config,
            on_update,
            |_, _, _| {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt: &str,
        config: StdioAcpSessionConfig,
        on_update: F,
        on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let blocks = [json!({ "type": "text", "text": prompt })];
        Self::run_single_turn_blocks_with_callbacks(
            descriptor,
            worktree_dir,
            Some(local_mcp_url),
            lease_token,
            model,
            effort,
            &blocks,
            config,
            on_update,
            on_model_active,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_prompt_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt_blocks: &[Value],
        config: StdioAcpSessionConfig,
        on_update: F,
        on_model_active: M,
    ) -> Result<(Self, AcpPromptOutcome), String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let mut session = Self::spawn(descriptor, worktree_dir, config.clone())?;
        let outcome = Self::prompt_with_model_fallback(
            &mut session,
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt_blocks,
            &config,
            on_update,
            on_model_active,
        )
        .await;
        match outcome {
            Ok(ok) => Ok((session, ok)),
            Err(err) => {
                session.shutdown().await;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn_blocks_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt_blocks: &[Value],
        config: StdioAcpSessionConfig,
        on_update: F,
        on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let (mut session, outcome) = Self::connect_and_prompt_with_callbacks(
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt_blocks,
            config,
            on_update,
            on_model_active,
        )
        .await?;
        session.shutdown().await;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    async fn prompt_with_model_fallback<F, M>(
        session: &mut Self,
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt_blocks: &[Value],
        config: &StdioAcpSessionConfig,
        mut on_update: F,
        mut on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let image_block_count = prompt_blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
            .count();
        session.initialize().await?;
        if image_block_count > 0 && !session.prompt_capabilities().image {
            return Err(format!(
                "ACP agent `{}` does not advertise image prompt capability (`promptCapabilities.image == false`); refusing to drop {image_block_count} image input(s)",
                descriptor.id
            ));
        }
        session
            .new_session_opt(worktree_dir, local_mcp_url, lease_token)
            .await?;
        // Model and effort overrides are best-effort hints: never abort the entire ACP
        // turn when an agent uses different model IDs or omits `session/set_config_option`.
        if descriptor.id == "gemini_cli" && is_gemini_cli_auto_request(model) {
            // Normalize None / "auto" / "auto-gemini-*" onto a concrete non-Pro Flash model
            // unified with `fabric.rs` (`gemini-3-flash-preview` / `gemini-2.5-flash` fallback list)
            // so gemini-cli doesn't wrap onto `gemini-3.1-pro-preview-customtools` (free-tier limit 0).
            let preferred_flash =
                pick_preferred_gemini_cli_flash_model(&session.models.available).or_else(|| {
                    (session.models.available.is_empty()
                        && session
                            .models
                            .current_model_id
                            .as_deref()
                            .is_none_or(is_acp_auto_model_alias))
                    .then(|| GEMINI_CLI_PREFERRED_FLASH_MODELS[0].to_owned())
                });
            if let Some(preferred_flash) = preferred_flash {
                if !session
                    .models
                    .current_model_id
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&preferred_flash))
                {
                    let _ = session.set_model(&preferred_flash).await;
                }
            }
        } else if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
            let _ = session.set_model(m).await;
        }
        if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
            let _ = session.set_effort_or_speed("effort", e).await;
        }
        if let Some(cur) = session.models.current_model_id.clone() {
            let name = session.models.display_name_for(&cur);
            on_model_active(&cur, name.as_deref(), &session.models);
        }
        session.clear_stderr_tail();
        let wall_started = tokio::time::Instant::now();
        let wall_cap = config
            .prompt_timeout_hard_cap
            .filter(|&cap| cap > config.prompt_timeout)
            .unwrap_or(config.prompt_timeout);
        match session
            .prompt_blocks_with_updates(prompt_blocks, &mut on_update)
            .await
        {
            Ok(ok) => {
                if let Some(ref rm) = ok.resolved_model {
                    on_model_active(rm, ok.resolved_model_name.as_deref(), &session.models);
                }
                Ok(ok)
            }
            Err(first_err)
                if descriptor.id != "browser_acp"
                    && is_acp_retryable_model_or_auth_error(&first_err) =>
            {
                let skip_same_provider = is_acp_provider_auth_error(&first_err);
                let candidates = pick_fallback_models(
                    &session.models.available,
                    session.models.current_model_id.as_deref(),
                    skip_same_provider,
                );
                let mut last_err = first_err;
                for candidate in candidates {
                    if config
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        last_err = "ACP workcell cancelled by persona/operator".to_owned();
                        break;
                    }
                    let Some(remaining_wall) = wall_cap.checked_sub(wall_started.elapsed()) else {
                        break;
                    };
                    if remaining_wall < std::time::Duration::from_millis(50) {
                        break;
                    }
                    let mut attempt_cfg = config.clone();
                    attempt_cfg.request_timeout = config.request_timeout.min(remaining_wall);
                    attempt_cfg.prompt_timeout = config.prompt_timeout.min(remaining_wall);
                    attempt_cfg.prompt_timeout_hard_cap = config
                        .prompt_timeout_hard_cap
                        .map(|cap| cap.min(remaining_wall));
                    let mut respawned = false;
                    if needs_acp_session_respawn(&last_err) {
                        session.shutdown().await;
                        *session = Self::spawn(descriptor, worktree_dir, attempt_cfg.clone())?;
                        session.initialize().await?;
                        if image_block_count > 0 && !session.prompt_capabilities().image {
                            last_err = format!(
                                "ACP agent `{}` does not advertise image prompt capability (`promptCapabilities.image == false`); refusing to drop {image_block_count} image input(s)",
                                descriptor.id
                            );
                            break;
                        }
                        session
                            .new_session_opt(worktree_dir, local_mcp_url, lease_token)
                            .await?;
                        respawned = true;
                    } else {
                        session.config.request_timeout = attempt_cfg.request_timeout;
                        session.config.prompt_timeout = attempt_cfg.prompt_timeout;
                        session.config.prompt_timeout_hard_cap = attempt_cfg.prompt_timeout_hard_cap;
                    }
                    session.clear_stderr_tail();
                    if let Err(set_err) = session.set_model(&candidate).await {
                        if config
                            .cancel_flag
                            .as_ref()
                            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                            || set_err.contains("cancelled by persona/operator")
                        {
                            last_err =
                                "ACP workcell cancelled by persona/operator".to_owned();
                            break;
                        }
                        if needs_acp_session_respawn(&set_err) {
                            last_err = set_err;
                        }
                        continue;
                    }
                    if respawned {
                        if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
                            if let Err(eff_err) = session.set_effort_or_speed("effort", e).await {
                                if config.cancel_flag.as_ref().is_some_and(|f| {
                                    f.load(std::sync::atomic::Ordering::Relaxed)
                                }) || eff_err.contains("cancelled by persona/operator")
                                {
                                    last_err =
                                        "ACP workcell cancelled by persona/operator".to_owned();
                                    break;
                                }
                            }
                        }
                    }
                    let Some(rem_before_prompt) = wall_cap.checked_sub(wall_started.elapsed())
                    else {
                        break;
                    };
                    if rem_before_prompt < std::time::Duration::from_millis(50) {
                        break;
                    }
                    session.config.prompt_timeout = config.prompt_timeout.min(rem_before_prompt);
                    session.config.prompt_timeout_hard_cap = config
                        .prompt_timeout_hard_cap
                        .map(|cap| cap.min(rem_before_prompt));
                    if let Some(cur) = session.models.current_model_id.clone() {
                        let name = session.models.display_name_for(&cur);
                        on_model_active(&cur, name.as_deref(), &session.models);
                    }
                    on_update(&json!({
                        "jsonrpc": "2.0",
                        "method": ACP_ATTEMPT_RESET_NOTIFICATION_METHOD,
                        "params": {
                            "candidateModel": candidate
                        }
                    }));
                    session.clear_stderr_tail();
                    match session
                        .prompt_blocks_with_updates(prompt_blocks, &mut on_update)
                        .await
                    {
                        Ok(ok) => {
                            session.config.request_timeout = config.request_timeout;
                            session.config.prompt_timeout = config.prompt_timeout;
                            session.config.prompt_timeout_hard_cap = config.prompt_timeout_hard_cap;
                            if let Some(ref rm) = ok.resolved_model {
                                on_model_active(
                                    rm,
                                    ok.resolved_model_name.as_deref(),
                                    &session.models,
                                );
                            }
                            return Ok(ok);
                        }
                        Err(next_err) => {
                            let retryable = is_acp_retryable_model_or_auth_error(&next_err);
                            last_err = next_err;
                            if !retryable {
                                break;
                            }
                        }
                    }
                }
                session.config.request_timeout = config.request_timeout;
                session.config.prompt_timeout = config.prompt_timeout;
                session.config.prompt_timeout_hard_cap = config.prompt_timeout_hard_cap;
                Err(last_err)
            }
            Err(err) => Err(err),
        }
    }

    pub async fn shutdown(&mut self) {
        self.stdin
            .close_and_drain(std::time::Duration::from_millis(200))
            .await;
        if let Some(pid) = self.child_pid.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
                .await
                .is_err()
            {
                kill_process_group_only(pid);
                let _ = self.child.start_kill();
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
                        .await;
            } else {
                kill_process_group_after_reap(pid, self.child_start_ticks);
            }
            if let Some(ref slot) = self.config.active_child_pid {
                let _ = slot.compare_exchange(
                    pid,
                    0,
                    std::sync::atomic::Ordering::Release,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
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
        "user_message_chunk"
        | "plan"
        | "current_mode_update"
        | "available_commands_update"
        | "config_option_update"
        | "session_info_update"
        | "usage_update" => None,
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

/// Extract non-empty fallback assistant text directly from a `session/prompt` result payload
/// (`result.text`, `result.output`, `result.message`, or `result.content` string/object/array)
/// when an ACP agent omits incremental `agent_message_chunk` notifications.
pub fn extract_acp_result_fallback_text(result: &Value) -> Option<String> {
    for key in ["text", "output", "message"] {
        if let Some(s) = result.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.to_owned());
            }
        }
    }
    if let Some(content) = result.get("content") {
        if let Some(s) = content.as_str().filter(|s| !s.trim().is_empty()) {
            return Some(s.to_owned());
        }
        if let Some(s) = content
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s.to_owned());
        }
        if let Some(arr) = content.as_array() {
            let joined: String = arr
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("text").and_then(Value::as_str))
                })
                .collect();
            if !joined.trim().is_empty() {
                return Some(joined);
            }
        }
    }
    None
}

/// Parse BOTH `configOptions` (flat & grouped) AND legacy/dual `models` (`currentModelId`,
/// `availableModels`) from an ACP `session/new` or `session/set_config_option` result.
pub fn extract_acp_session_models(session_result: &Value) -> AcpSessionModels {
    let mut out = AcpSessionModels::default();
    let mut push_model = |id: &str, name: Option<&str>, desc: Option<&str>| {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        let clean_name = name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let clean_desc = desc.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if let Some(existing) = out.available.iter_mut().find(|m| m.id == trimmed) {
            if existing.name.is_none() {
                existing.name = clean_name;
            }
            if existing.description.is_none() {
                existing.description = clean_desc;
            }
        } else {
            out.available.push(AcpModelInfo {
                id: trimmed.to_owned(),
                name: clean_name,
                description: clean_desc,
            });
        }
    };

    if let Some(opts) = session_result
        .get("configOptions")
        .or_else(|| session_result.get("config_options"))
        .and_then(Value::as_array)
    {
        for opt in opts {
            let opt_id = opt.get("id").and_then(Value::as_str);
            let is_model = opt_id == Some("model")
                || opt.get("category").and_then(Value::as_str) == Some("model");
            if !is_model {
                continue;
            }
            out.config_option_id = Some(opt_id.unwrap_or("model").to_owned());
            if let Some(cv) = opt
                .get("currentValue")
                .or_else(|| opt.get("current_value"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.current_model_id = Some(cv.to_owned());
            }
            if let Some(arr) = opt.get("options").and_then(Value::as_array) {
                for item in arr {
                    if let Some(v) = item.get("value").and_then(Value::as_str) {
                        push_model(
                            v,
                            item.get("name").and_then(Value::as_str),
                            item.get("description").and_then(Value::as_str),
                        );
                    } else if let Some(sub) = item.get("options").and_then(Value::as_array) {
                        for sub_item in sub {
                            if let Some(v) = sub_item.get("value").and_then(Value::as_str) {
                                push_model(
                                    v,
                                    sub_item.get("name").and_then(Value::as_str),
                                    sub_item.get("description").and_then(Value::as_str),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(models_obj) = session_result.get("models").and_then(Value::as_object) {
        out.has_legacy_models = true;
        if out.current_model_id.is_none() {
            if let Some(cm) = models_obj
                .get("currentModelId")
                .or_else(|| models_obj.get("current_model_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.current_model_id = Some(cm.to_owned());
            }
        }
        if let Some(arr) = models_obj
            .get("availableModels")
            .or_else(|| models_obj.get("available_models"))
            .and_then(Value::as_array)
        {
            for item in arr {
                if let Some(mid) = item
                    .get("modelId")
                    .or_else(|| item.get("model_id"))
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                {
                    push_model(
                        mid,
                        item.get("name").and_then(Value::as_str),
                        item.get("description").and_then(Value::as_str),
                    );
                }
            }
        }
    }

    // Prefer `models.currentModelId` when more specific than `configOptions.currentValue`
    // (e.g. agy returns `gemini-4-neon-high` in `models` and base `gemini-4-neon` in `configOptions`).
    if let Some(cm) = session_result
        .get("models")
        .and_then(|m| m.get("currentModelId").or_else(|| m.get("current_model_id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if out
            .current_model_id
            .as_deref()
            .is_some_and(|base| cm.starts_with(base) && cm.len() > base.len())
        {
            out.current_model_id = Some(cm.to_owned());
        }
    }

    out
}

/// Extract runtime-resolved model from `session/prompt` result `_meta.quota.model_usage` (Gemini CLI).
fn extract_prompt_result_model(result: &Value) -> Option<String> {
    result
        .get("_meta")
        .and_then(|m| m.get("quota"))
        .and_then(|q| q.get("model_usage"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|entry| entry.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn resolve_requested_model(requested: &str, available: &[AcpModelInfo]) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() || available.is_empty() {
        return trimmed.to_owned();
    }
    if let Some(exact) = available.iter().find(|m| m.id == trimmed) {
        return exact.id.clone();
    }
    if let Some(ci) = available.iter().find(|m| m.id.eq_ignore_ascii_case(trimmed)) {
        return ci.id.clone();
    }
    if let Some(by_name) = available
        .iter()
        .find(|m| m.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(trimmed)))
    {
        return by_name.id.clone();
    }
    let suffix_matches: Vec<&AcpModelInfo> = available
        .iter()
        .filter(|m| {
            m.id.rsplit_once('/')
                .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(trimmed))
        })
        .collect();
    if suffix_matches.len() == 1 {
        return suffix_matches[0].id.clone();
    }
    trimmed.to_owned()
}

fn is_acp_provider_auth_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("authentication required")
        || low.contains("provider authentication required")
        || (low.contains("\"code\":-32000")
            && (low.contains("auth") || low.contains("api key") || low.contains("unauthorized")))
}

fn is_acp_auto_model_alias(model_id: &str) -> bool {
    let low = model_id.trim().to_ascii_lowercase();
    low == "auto" || low.starts_with("auto-")
}

fn is_gemini_cli_auto_request(requested: Option<&str>) -> bool {
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let low = raw.to_ascii_lowercase();
    low == "auto" || low.starts_with("auto-gemini-")
}

/// Unified preferred Flash model fallback order for `gemini_cli` ACP sessions,
/// keeping `protocol::acp` and `fabric` discovery in sync.
pub const GEMINI_CLI_PREFERRED_FLASH_MODELS: &[&str] = &[
    "gemini-3-flash-preview",
    "gemini-2.5-flash",
    "gemini-3.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-3.5-flash-lite",
];

pub fn pick_preferred_gemini_cli_flash_model(available: &[AcpModelInfo]) -> Option<String> {
    for &wanted in GEMINI_CLI_PREFERRED_FLASH_MODELS {
        if let Some(found) = available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(wanted))
        {
            return Some(found.id.clone());
        }
    }
    if let Some(found) = available.iter().find(|m| {
        let low = m.id.to_ascii_lowercase();
        !is_acp_auto_model_alias(&low)
            && low.contains("flash")
            && !low.contains("lite")
            && !low.contains("pro")
            && !low.contains("customtools")
    }) {
        return Some(found.id.clone());
    }
    available
        .iter()
        .find(|m| {
            let low = m.id.to_ascii_lowercase();
            !is_acp_auto_model_alias(&low)
                && low.contains("flash")
                && !low.contains("pro")
                && !low.contains("customtools")
        })
        .map(|m| m.id.clone())
}

fn needs_acp_session_respawn(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("stalled before first update")
        || low.contains("acp stream stalled")
        || low.contains("retry loop")
        || low.contains("timed out")
        || low.contains("acp agent closed stdout")
        || low.contains("closed stdout")
        || low.contains("stdin closed")
        || low.contains("acp write failed")
        || low.contains("acp flush failed")
        || low.contains("acp read failed")
        || low.contains("no active acp session")
        || low.contains("session not found")
        || low.contains("session closed")
        || low.contains("session expired")
        || low.contains("invalid session")
}

fn is_acp_retryable_model_or_auth_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    if low.contains("cancelled") || (low.contains("timed out") && !low.contains("retry loop")) {
        return false;
    }
    is_acp_provider_auth_error(err)
        || low.contains("model_not_found")
        || low.contains("is not supported when using")
        || low.contains("provider.invalid-request")
        || low.contains("provider.quota")
        || low.contains("model not found")
        || low.contains("no longer available")
        || low.contains("stalled before first update")
        || low.contains("acp stream stalled")
        || low.contains("acp agent closed stdout")
        || low.contains("\"code\":429")
        || low.contains("\"code\":503")
        || low.contains("high demand")
        || low.contains("service unavailable")
        || low.contains("temporarily unavailable")
        || low.contains("overloaded")
        || low.contains("quota exceeded")
        || low.contains("exhausted your daily quota")
        || low.contains("usage limit")
        || low.contains("limit: 0")
        || low.contains("free_tier")
        || low.contains("quota retry loop")
        || low.contains("retry loop")
        || low.contains("rate limit")
        || low.contains("rate-limits")
        || low.contains("resource_exhausted")
        || low.contains("too many requests")
        || low.contains("usagelimitexceeded")
        || low.contains("sessionbudgetexceeded")
        || low.contains("ratelimitexceeded")
        || low.contains("policycapacityunavailable")
        || low.contains("flexunavailable")
}

fn pick_fallback_models(
    available: &[AcpModelInfo],
    current: Option<&str>,
    skip_same_provider: bool,
) -> Vec<String> {
    let has_slash_providers = available.iter().any(|m| m.id.contains('/'));
    if has_slash_providers {
        let failed_provider = current
            .and_then(|m| m.split_once('/'))
            .map(|(p, _)| p.to_ascii_lowercase());
        let mut same_provider_alt: Vec<String> = Vec::new();
        let mut paid_by_provider: Vec<(String, String)> = Vec::new();
        let mut free_by_provider: Vec<(String, String)> = Vec::new();
        let mut seen_paid = std::collections::BTreeSet::new();
        let mut seen_free = std::collections::BTreeSet::new();
        for info in available {
            if current.is_some_and(|c| c.eq_ignore_ascii_case(&info.id))
                || is_acp_auto_model_alias(&info.id)
            {
                continue;
            }
            let Some((prov, model_name)) = info.id.split_once('/') else {
                continue;
            };
            if is_acp_auto_model_alias(model_name) {
                continue;
            }
            let prov_low = prov.to_ascii_lowercase();
            if failed_provider.as_deref() == Some(prov_low.as_str()) {
                if !skip_same_provider && same_provider_alt.len() < 2 {
                    same_provider_alt.push(info.id.clone());
                }
                continue;
            }
            let is_free =
                model_name.to_ascii_lowercase().ends_with("-free") || prov_low == "opencode";
            if is_free {
                if seen_free.insert(prov_low.clone()) {
                    free_by_provider.push((prov_low, info.id.clone()));
                }
            } else if seen_paid.insert(prov_low.clone()) {
                paid_by_provider.push((prov_low, info.id.clone()));
            }
        }
        paid_by_provider.sort_by_key(|(p, _)| match p.as_str() {
            "openai" => 0,
            "anthropic" => 1,
            "google" | "google-ai-plan" => 2,
            _ => 3,
        });
        same_provider_alt
            .into_iter()
            .chain(paid_by_provider.into_iter().map(|(_, m)| m))
            .chain(free_by_provider.into_iter().map(|(_, m)| m))
            .take(4)
            .collect()
    } else {
        let has_gemini_3 = available
            .iter()
            .any(|m| m.id.to_ascii_lowercase().contains("gemini-3"));
        let mut candidates: Vec<String> = available
            .iter()
            .filter(|m| {
                !(current.is_some_and(|c| c.eq_ignore_ascii_case(&m.id))
                    || is_acp_auto_model_alias(&m.id)
                    || has_gemini_3 && m.id.eq_ignore_ascii_case("gemini-2.5-pro"))
            })
            .map(|m| m.id.clone())
            .collect();
        candidates.sort_by_key(|id| {
            let low = id.to_ascii_lowercase();
            let is_customtools = low.contains("customtools");
            let is_pro_preview = low.contains("pro") && low.contains("preview");
            if is_customtools {
                8
            } else if is_pro_preview {
                7
            } else if low == "gemini-3.5-flash" {
                0
            } else if low == "gemini-2.5-flash" {
                1
            } else if low.contains("flash") && !low.contains("lite") && !low.contains("preview") {
                2
            } else if low.contains("flash") && !low.contains("lite") {
                3
            } else if low == "gemini-3.5-flash-lite" {
                4
            } else if low == "gemini-2.5-flash-lite" || low.contains("flash-lite") {
                5
            } else {
                6
            }
        });
        candidates.truncate(4);
        candidates
    }
}

#[derive(Clone, Debug)]
struct CachedAcpModelEntry {
    fingerprint: (String, u64, u64),
    probed_unix: i64,
    result: Result<AcpSessionModels, String>,
}

fn acp_model_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, CachedAcpModelEntry>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, CachedAcpModelEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn descriptor_fingerprint(desc: &AcpAgentDescriptor) -> (String, u64, u64) {
    let path = desc
        .resolved_path
        .as_deref()
        .unwrap_or_else(|| Path::new(&desc.bin));
    let (mtime, size) = std::fs::metadata(path)
        .ok()
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (mt, m.len())
        })
        .unwrap_or((0, 0));
    (path.to_string_lossy().into_owned(), mtime, size)
}

/// Record a fresh `AcpSessionModels` snapshot into the in-process binary-fingerprinted cache
/// (called passively whenever a real ACP workcell connects, or after a zero-token probe).
pub fn cache_acp_models(desc: &AcpAgentDescriptor, models: AcpSessionModels) {
    let fp = descriptor_fingerprint(desc);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Ok(mut map) = acp_model_cache().lock() {
        map.insert(
            desc.id.clone(),
            CachedAcpModelEntry {
                fingerprint: fp,
                probed_unix: now_unix,
                result: Ok(models),
            },
        );
    }
}

fn build_codex_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "id": id,
        "method": method,
        "params": params,
    })
}

fn build_codex_notification(method: &str, params: Option<Value>) -> Value {
    match params {
        Some(p) => json!({ "method": method, "params": p }),
        None => json!({ "method": method }),
    }
}

fn build_codex_response(id: Value, result: Value) -> Value {
    json!({
        "id": id,
        "result": result,
    })
}

fn build_codex_error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn build_codex_initialize_request(id: u64) -> Value {
    build_codex_request(
        id,
        "initialize",
        json!({
            "clientInfo": {
                "name": "ai-personas",
                "title": "Personas Workcell",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "experimentalApi": false
            }
        }),
    )
}

fn build_synthetic_acp_text_update(session_id: &str, session_update: &str, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": session_update,
                "content": {
                    "type": "text",
                    "text": text,
                }
            }
        }
    })
}

fn build_synthetic_acp_tool_update(
    session_id: &str,
    session_update: &str,
    title: &str,
    status: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": session_update,
                "title": title,
                "status": status,
            }
        }
    })
}

fn extract_codex_rate_limits_resets_at(val: &Value) -> Option<i64> {
    let rl = val.get("rateLimits").unwrap_or(val);
    rl.pointer("/primary/resetsAt")
        .or_else(|| rl.pointer("/primary/resets_at"))
        .or_else(|| rl.pointer("/secondary/resetsAt"))
        .or_else(|| rl.pointer("/secondary/resets_at"))
        .and_then(Value::as_i64)
}

fn check_codex_rate_limits_exhausted(res: &Value) -> Option<String> {
    let ordinary_allowed = res
        .get("ordinaryUsageAllowed")
        .or_else(|| res.get("ordinary_usage_allowed"))
        .and_then(Value::as_bool);
    let rl = res.get("rateLimits").unwrap_or(res);
    let reached_type = rl
        .get("rateLimitReachedType")
        .or_else(|| rl.get("rate_limit_reached_type"))
        .filter(|v| !v.is_null());
    let spend_control = rl
        .get("spendControlReached")
        .or_else(|| rl.get("spend_control_reached"))
        .or_else(|| res.get("spendControlReached"))
        .and_then(Value::as_bool);
    let primary_pct = rl
        .pointer("/primary/usedPercent")
        .or_else(|| rl.pointer("/primary/used_percent"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let has_credits = rl
        .pointer("/credits/hasCredits")
        .or_else(|| rl.pointer("/credits/has_credits"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unlimited = rl
        .pointer("/credits/unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let exhausted = ordinary_allowed == Some(false)
        || reached_type.is_some()
        || spend_control == Some(true)
        || (primary_pct >= 100 && !has_credits && !unlimited);

    if !exhausted {
        return None;
    }

    let resets_at = extract_codex_rate_limits_resets_at(res);
    Some(match resets_at {
        Some(ts) => format!(
            "Codex usage limit exceeded (usageLimitExceeded, resets_at={ts}): free/plan rate limit reached"
        ),
        None => "Codex usage limit exceeded (usageLimitExceeded): free/plan rate limit reached"
            .to_owned(),
    })
}

fn extract_codex_error_code_and_status(turn_error: Option<&Value>) -> (Option<&str>, Option<u16>) {
    let Some(err) = turn_error else {
        return (None, None);
    };
    let direct_status = err
        .get("httpStatusCode")
        .or_else(|| err.get("http_status_code"))
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok());
    let Some(info) = err
        .get("codexErrorInfo")
        .or_else(|| err.get("codex_error_info"))
    else {
        return (None, direct_status);
    };
    if let Some(s) = info.as_str() {
        return (Some(s), direct_status);
    }
    if let Some(obj) = info.as_object() {
        if let Some((k, v)) = obj.iter().next() {
            let nested_status = v
                .get("httpStatusCode")
                .or_else(|| v.get("http_status_code"))
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            return (Some(k.as_str()), nested_status.or(direct_status));
        }
    }
    (None, direct_status)
}

fn is_codex_quota_or_429_error(turn_error: Option<&Value>, stderr_low: &str) -> bool {
    let (code, http_status) = extract_codex_error_code_and_status(turn_error);
    if http_status == Some(429) {
        return true;
    }
    if let Some(c) = code {
        if matches!(
            c,
            "usageLimitExceeded"
                | "sessionBudgetExceeded"
                | "rateLimitExceeded"
                | "policyCapacityUnavailable"
                | "flexUnavailable"
                | "serverOverloaded"
        ) {
            return true;
        }
    }
    let msg_low = turn_error
        .and_then(|e| e.get("message").and_then(Value::as_str))
        .unwrap_or("")
        .to_ascii_lowercase();
    has_quota_or_429_signal(&msg_low) || has_quota_or_429_signal(stderr_low)
}

fn format_codex_turn_error(turn_error: Option<&Value>, resets_at: Option<i64>) -> String {
    let (code, http_status) = extract_codex_error_code_and_status(turn_error);
    let msg = turn_error
        .and_then(|e| e.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let extra = turn_error
        .and_then(|e| {
            e.get("additionalDetails")
                .or_else(|| e.get("additional_details"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let detail = match (msg, extra) {
        (Some(m), Some(ex)) if !m.contains(ex) => format!("{m} ({ex})"),
        (Some(m), _) => m.to_owned(),
        (None, Some(ex)) => ex.to_owned(),
        (None, None) => "unknown Codex app-server turn failure".to_owned(),
    };
    let effective_resets_at = turn_error
        .and_then(|e| {
            e.get("resetsAt")
                .or_else(|| e.get("resets_at"))
                .and_then(Value::as_i64)
        })
        .or(resets_at);
    let resets_suffix = effective_resets_at
        .map(|ts| format!(", resets_at={ts}"))
        .unwrap_or_default();

    match (code, http_status) {
        (Some("usageLimitExceeded"), _) => {
            format!("Codex usage limit exceeded (usageLimitExceeded{resets_suffix}): {detail}")
        }
        (Some("sessionBudgetExceeded"), _) => {
            format!("Codex session budget exceeded (sessionBudgetExceeded{resets_suffix}): {detail}")
        }
        (Some("rateLimitExceeded"), _) => {
            format!("Codex rate limit exceeded (rateLimitExceeded{resets_suffix}): {detail}")
        }
        (code_opt, Some(429)) => {
            let tag = code_opt.unwrap_or("rateLimitExceeded");
            format!(
                "Codex HTTP 429 rate limit exceeded ({tag}, \"code\":429{resets_suffix}): {detail}"
            )
        }
        (Some("serverOverloaded"), _) => {
            format!("Codex server overloaded (serverOverloaded{resets_suffix}): {detail}")
        }
        (Some("policyCapacityUnavailable"), _) => {
            format!(
                "Codex capacity unavailable (policyCapacityUnavailable{resets_suffix}): {detail}"
            )
        }
        (Some("flexUnavailable"), _) => {
            format!("Codex flex capacity unavailable (flexUnavailable{resets_suffix}): {detail}")
        }
        (Some("unauthorized"), _) | (_, Some(401)) => {
            format!("Codex authentication required (unauthorized): {detail}")
        }
        (Some("modelNotFound"), _) => {
            format!("Codex model not found (modelNotFound): {detail}")
        }
        (Some(other_code), Some(st)) => {
            format!("Codex app-server error ({other_code}, HTTP {st}{resets_suffix}): {detail}")
        }
        (Some(other_code), None) => {
            format!("Codex app-server error ({other_code}{resets_suffix}): {detail}")
        }
        (None, Some(st)) => {
            format!("Codex app-server error (HTTP {st}{resets_suffix}): {detail}")
        }
        (None, None) => format!("Codex app-server error: {detail}"),
    }
}

fn format_codex_rpc_error(expected_id: u64, err: &Value, resets_at: Option<i64>) -> String {
    if let Some(data) = err.get("data").filter(|v| v.is_object()) {
        if data.get("codexErrorInfo").is_some()
            || data.get("codex_error_info").is_some()
            || data.get("httpStatusCode").is_some()
        {
            let mut merged = data.clone();
            if let Value::Object(ref mut map) = merged {
                if !map.contains_key("message") {
                    if let Some(m) = err.get("message").and_then(Value::as_str) {
                        map.insert("message".to_owned(), json!(m));
                    }
                }
            }
            return format_codex_turn_error(Some(&merged), resets_at);
        }
    }
    let resets_suffix = resets_at
        .map(|ts| format!(" (resets_at={ts})"))
        .unwrap_or_default();
    format!("Codex app-server RPC error (id={expected_id}){resets_suffix}: {err}")
}

fn resolve_codex_model(
    requested: Option<&str>,
    available: &[AcpModelInfo],
    default_model: Option<&str>,
) -> Option<String> {
    let fallback_default = || {
        default_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| available.first().map(|m| m.id.clone()))
    };
    let Some(req) = requested
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_acp_auto_model_alias(s))
    else {
        return fallback_default();
    };
    if available.is_empty() {
        return Some(req.to_owned());
    }
    if let Some(exact) = available.iter().find(|m| m.id == req) {
        return Some(exact.id.clone());
    }
    if let Some(ci) = available.iter().find(|m| m.id.eq_ignore_ascii_case(req)) {
        return Some(ci.id.clone());
    }
    if let Some(by_name) = available
        .iter()
        .find(|m| m.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(req)))
    {
        return Some(by_name.id.clone());
    }
    if let Some((_, tail)) = req.rsplit_once('/') {
        if let Some(m) = available.iter().find(|m| m.id.eq_ignore_ascii_case(tail)) {
            return Some(m.id.clone());
        }
    }
    let suffix_matches: Vec<&AcpModelInfo> = available
        .iter()
        .filter(|m| {
            m.id.rsplit_once('/')
                .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(req))
        })
        .collect();
    if suffix_matches.len() == 1 {
        return Some(suffix_matches[0].id.clone());
    }
    fallback_default()
}

fn map_acp_blocks_to_codex_inputs(blocks: &[Value]) -> Result<Vec<Value>, String> {
    let mut inputs = Vec::with_capacity(blocks.len().max(1));
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
        match kind {
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                inputs.push(json!({
                    "type": "text",
                    "text": text,
                    "text_elements": [],
                }));
            }
            "image" => {
                if let Some(url) = block
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    inputs.push(json!({
                        "type": "image",
                        "url": url,
                    }));
                } else if let Some(data) = block
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = block
                        .get("mimeType")
                        .or_else(|| block.get("mime_type"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("image/png");
                    inputs.push(json!({
                        "type": "image",
                        "url": format!("data:{mime};base64,{data}"),
                    }));
                } else {
                    return Err("Codex app-server image input block missing url/data".to_owned());
                }
            }
            other => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    inputs.push(json!({
                        "type": "text",
                        "text": text,
                        "text_elements": [],
                    }));
                } else {
                    return Err(format!(
                        "Codex app-server does not support prompt block type `{other}`"
                    ));
                }
            }
        }
    }
    if inputs.is_empty() {
        inputs.push(json!({
            "type": "text",
            "text": "",
            "text_elements": [],
        }));
    }
    Ok(inputs)
}

fn build_codex_turn_sandbox_policy(policy: AcpPermissionPolicy, cwd_str: &str) -> Value {
    if policy == AcpPermissionPolicy::DenyAll {
        json!({
            "type": "readOnly",
            "networkAccess": false
        })
    } else {
        json!({
            "type": "workspaceWrite",
            "writableRoots": [cwd_str],
            "networkAccess": false,
            "excludeTmpdirEnvVar": false,
            "excludeSlashTmp": false
        })
    }
}

fn is_codex_grant_root_safe(params: Option<&Value>, worktree_root: &Path) -> bool {
    let Some(raw) = params.and_then(|p| p.get("grantRoot").or_else(|| p.get("grant_root"))) else {
        return true;
    };
    if raw.is_null() {
        return true;
    }
    raw.as_str()
        .is_some_and(|s| is_location_safe_for_worktree(worktree_root, s))
}

fn validate_codex_file_changes(
    params: Option<&Value>,
    worktree_root: &Path,
    pending_file_changes: &std::collections::HashMap<String, Vec<Value>>,
) -> bool {
    if !is_codex_grant_root_safe(params, worktree_root) {
        return false;
    }
    let Some(item_id) = params
        .and_then(|p| p.get("itemId").or_else(|| p.get("item_id")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Some(changes) = pending_file_changes.get(item_id) else {
        return false;
    };
    if changes.is_empty() {
        return false;
    }
    for change in changes {
        let Some(path) = change.get("path").and_then(Value::as_str) else {
            return false;
        };
        if !is_location_safe_for_worktree(worktree_root, path) {
            return false;
        }
        let kind = change.get("kind");
        let kind_type = kind
            .and_then(|k| k.get("type").or_else(|| k.as_str().map(|_| k)))
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind_type {
            "add" => {}
            "update" => {
                if let Some(move_val) = kind
                    .and_then(|k| k.get("move_path").or_else(|| k.get("movePath")))
                    .filter(|v| !v.is_null())
                {
                    let Some(move_path) = move_val.as_str() else {
                        return false;
                    };
                    if !is_location_safe_for_worktree(worktree_root, move_path) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn validate_legacy_codex_apply_patch(params: Option<&Value>, worktree_root: &Path) -> bool {
    if !is_codex_grant_root_safe(params, worktree_root) {
        return false;
    }
    let Some(file_changes) = params
        .and_then(|p| p.get("fileChanges").or_else(|| p.get("file_changes")))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if file_changes.is_empty() {
        return false;
    }
    for (path, change) in file_changes {
        if !is_location_safe_for_worktree(worktree_root, path) {
            return false;
        }
        let change_type = change.get("type").and_then(Value::as_str).unwrap_or("");
        match change_type {
            "add" => {}
            "update" => {
                if let Some(move_val) = change
                    .get("move_path")
                    .or_else(|| change.get("movePath"))
                    .filter(|v| !v.is_null())
                {
                    let Some(move_path) = move_val.as_str() else {
                        return false;
                    };
                    if !is_location_safe_for_worktree(worktree_root, move_path) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn handle_codex_server_request(
    req_id: Value,
    method: &str,
    params: Option<&Value>,
    policy: AcpPermissionPolicy,
    worktree_root: &Path,
    pending_file_changes: &std::collections::HashMap<String, Vec<Value>>,
) -> Value {
    match method {
        "item/commandExecution/requestApproval" => {
            build_codex_response(req_id, json!({ "decision": "decline" }))
        }
        "item/fileChange/requestApproval" => {
            let allow = match policy {
                AcpPermissionPolicy::DenyAll => false,
                AcpPermissionPolicy::ScopedWorktree => {
                    validate_codex_file_changes(params, worktree_root, pending_file_changes)
                }
            };
            let decision = if allow { "accept" } else { "decline" };
            build_codex_response(req_id, json!({ "decision": decision }))
        }
        "item/permissions/requestApproval" => build_codex_response(
            req_id,
            json!({
                "permissions": {},
                "scope": "turn"
            }),
        ),
        "item/tool/requestUserInput" => {
            build_codex_response(req_id, json!({ "answers": {} }))
        }
        "mcpServer/elicitation/request" => build_codex_response(
            req_id,
            json!({
                "action": "decline",
                "content": null,
                "_meta": null
            }),
        ),
        "item/tool/call" => build_codex_response(
            req_id,
            json!({
                "contentItems": [],
                "success": false
            }),
        ),
        "execCommandApproval" => {
            build_codex_response(req_id, json!({ "decision": "denied" }))
        }
        "applyPatchApproval" => {
            let allow = match policy {
                AcpPermissionPolicy::DenyAll => false,
                AcpPermissionPolicy::ScopedWorktree => {
                    validate_legacy_codex_apply_patch(params, worktree_root)
                }
            };
            let decision = if allow { "approved" } else { "denied" };
            build_codex_response(req_id, json!({ "decision": decision }))
        }
        _ => build_codex_error_response(
            req_id,
            -32601,
            &format!("unsupported Codex app-server client method: {method}"),
        ),
    }
}

fn cache_codex_file_change_item(
    pending_file_changes: &mut std::collections::HashMap<String, Vec<Value>>,
    method: &str,
    params: &Value,
) {
    match method {
        "item/started" | "item/completed" => {
            if let Some(item) = params.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("fileChange") {
                    if let (Some(id), Some(changes)) = (
                        item.get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty()),
                        item.get("changes").and_then(Value::as_array),
                    ) {
                        if pending_file_changes.contains_key(id)
                            || pending_file_changes.len() < MAX_PENDING_CODEX_FILE_CHANGES
                        {
                            pending_file_changes.insert(id.to_owned(), changes.clone());
                        }
                    }
                }
            }
        }
        "item/fileChange/patchUpdated" => {
            if let (Some(id), Some(changes)) = (
                params
                    .get("itemId")
                    .or_else(|| params.get("item_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                params.get("changes").and_then(Value::as_array),
            ) {
                if pending_file_changes.contains_key(id)
                    || pending_file_changes.len() < MAX_PENDING_CODEX_FILE_CHANGES
                {
                    pending_file_changes.insert(id.to_owned(), changes.clone());
                }
            }
        }
        _ => {}
    }
}

fn codex_item_tool_title(item: &Value) -> Option<String> {
    match item.get("type").and_then(Value::as_str)? {
        "fileChange" => {
            let first_path = item
                .get("changes")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("path"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            Some(match first_path {
                Some(p) => format!("fileChange({p})"),
                None => "fileChange".to_owned(),
            })
        }
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("mcp");
            if server.is_empty() {
                Some(tool.to_owned())
            } else {
                Some(format!("{server}/{tool}"))
            }
        }
        "commandExecution" => Some("commandExecution".to_owned()),
        "webSearch" => Some("webSearch".to_owned()),
        "dynamicToolCall" => Some(
            item.get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("dynamicToolCall")
                .to_owned(),
        ),
        "collabAgentToolCall" => Some("collabAgentToolCall".to_owned()),
        "imageView" => Some("imageView".to_owned()),
        "imageGeneration" => Some("imageGeneration".to_owned()),
        _ => None,
    }
}

/// Native async stdio client session for `codex app-server --stdio` (Codex JSON-RPC NDJSON
/// omitting `"jsonrpc": "2.0"`), providing zero-token rate-limit preflight, zero-token model
/// discovery, fail-closed `ServerRequest` approvals, and ACP-compatible streaming updates.
pub struct CodexAppServerSession {
    child: tokio::process::Child,
    child_pid: Option<u32>,
    child_start_ticks: Option<i64>,
    worktree_root: std::path::PathBuf,
    stdin: AsyncStdinWriter,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
    stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    next_id: u64,
    thread_id: Option<String>,
    agent_version: Option<String>,
    models: AcpSessionModels,
    default_model_id: Option<String>,
    latest_resets_at: Option<i64>,
    has_lease_token: bool,
    pending_file_changes: std::collections::HashMap<String, Vec<Value>>,
    buffered_notifications: std::collections::VecDeque<Value>,
    config: StdioAcpSessionConfig,
}

impl Drop for CodexAppServerSession {
    fn drop(&mut self) {
        self.stdin.abort();
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
        if let Some(pid) = self.child_pid.take() {
            kill_process_group_only(pid);
            let _ = self.child.start_kill();
            if let Some(ref slot) = self.config.active_child_pid {
                let _ = slot.compare_exchange(
                    pid,
                    0,
                    std::sync::atomic::Ordering::Release,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
    }
}

impl CodexAppServerSession {
    pub fn spawn(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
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
            .envs(scoped_acp_command_env_for_descriptor(descriptor))
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
            .env_remove("AI_PERSONAS_MCP_LEASE_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut has_lease_token = false;
        if local_mcp_url.is_some_and(|u| !u.trim().is_empty())
            && config.permission_policy != AcpPermissionPolicy::DenyAll
        {
            if let Some(tok) = lease_token.map(str::trim).filter(|s| !s.is_empty()) {
                cmd.env("AI_PERSONAS_MCP_LEASE_TOKEN", tok);
                has_lease_token = true;
            }
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        crate::platform::configure_tokio_no_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn Codex app-server `{}`: {e}",
                descriptor.id
            )
        })?;
        let child_pid = child.id();
        let child_start_ticks = child_pid.and_then(crate::platform::process_start_ticks);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for `{}`", descriptor.id))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture stdout for `{}`", descriptor.id))?;
        let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_task = child.stderr.take().map(|mut stderr| {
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
            })
        });
        if let Some(ref slot) = config.active_child_pid {
            slot.store(child_pid.unwrap_or(0), std::sync::atomic::Ordering::Release);
        }
        Ok(Self {
            child,
            child_pid,
            child_start_ticks,
            worktree_root: worktree_dir.to_path_buf(),
            stdin: AsyncStdinWriter::spawn(stdin, "Codex app-server"),
            stdout: tokio::io::BufReader::new(stdout),
            stderr_tail,
            stderr_task,
            next_id: 1,
            thread_id: None,
            agent_version: None,
            models: AcpSessionModels::default(),
            default_model_id: None,
            latest_resets_at: None,
            has_lease_token,
            pending_file_changes: std::collections::HashMap::new(),
            buffered_notifications: std::collections::VecDeque::new(),
            config,
        })
    }

    fn try_wait_child(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        if let Some(st) = self.child.try_wait()? {
            if let Some(pid) = self.child_pid.take() {
                if let Some(ref slot) = self.config.active_child_pid {
                    let _ = slot.compare_exchange(
                        pid,
                        0,
                        std::sync::atomic::Ordering::Release,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                kill_process_group_after_reap(pid, self.child_start_ticks);
            }
            Ok(Some(st))
        } else {
            Ok(None)
        }
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub fn session_models(&self) -> &AcpSessionModels {
        &self.models
    }

    pub fn set_prompt_timeouts(
        &mut self,
        prompt_timeout: std::time::Duration,
        first_progress_timeout: std::time::Duration,
        idle_stream_timeout: std::time::Duration,
    ) {
        self.config.prompt_timeout = prompt_timeout;
        self.config.first_progress_timeout = first_progress_timeout;
        self.config.idle_stream_timeout = idle_stream_timeout;
    }

    pub fn clear_stderr_tail(&self) {
        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn write_frame(&mut self, msg: &Value) -> Result<(), String> {
        let limit = self
            .config
            .request_timeout
            .max(std::time::Duration::from_secs(1));
        self.stdin
            .write_frame(msg, limit, self.config.cancel_flag.as_ref())
            .await
    }

    fn format_stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .unwrap_or_default()
    }

    async fn read_rpc_response_inner(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
        buffer_notifications: bool,
    ) -> Result<Value, String> {
        use tokio::io::AsyncBufReadExt;
        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut raw = Vec::new();
        let fut = async {
            loop {
                raw.clear();
                let mut total = 0usize;
                loop {
                    if self
                        .config
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return Err("ACP workcell cancelled by persona/operator".to_owned());
                    }
                    let fill_res = tokio::select! {
                        r = self.stdout.fill_buf() => Some(r),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => None,
                    };
                    let Some(fill_res) = fill_res else {
                        continue;
                    };
                    let chunk =
                        fill_res.map_err(|e| format!("Codex app-server read failed: {e}"))?;
                    if chunk.is_empty() {
                        break;
                    }
                    let pos = chunk.iter().position(|&b| b == b'\n');
                    let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                    if total + take > max_bytes {
                        return Err(format!(
                            "Codex app-server NDJSON frame exceeded max_line_bytes={max_bytes} waiting for id={expected_id}"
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
                    let status_note = match self.try_wait_child() {
                        Ok(Some(st)) => format!(" (exit {st})"),
                        _ => String::new(),
                    };
                    let stderr_note = self.format_stderr_tail();
                    let stdin_note = self.stdin.last_error().unwrap_or_default();
                    let detail = if !stderr_note.is_empty() {
                        stderr_note
                    } else {
                        stdin_note
                    };
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    };
                    return Err(format!(
                        "Codex app-server closed stdout before id={expected_id}{status_note}{suffix}"
                    ));
                }
                let line = std::str::from_utf8(&raw)
                    .map_err(|e| format!("non-UTF-8 Codex app-server frame: {e}"))?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => {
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
                if msg.get("method").is_none()
                    && msg.get("id").and_then(Value::as_u64) == Some(expected_id)
                {
                    if let Some(err) = msg.get("error") {
                        return Err(format_codex_rpc_error(
                            expected_id,
                            err,
                            self.latest_resets_at,
                        ));
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
                if let (Some(req_id), Some(method)) = (
                    msg.get("id").filter(|v| !v.is_null()).cloned(),
                    msg.get("method").and_then(Value::as_str),
                ) {
                    let reply = handle_codex_server_request(
                        req_id,
                        method,
                        msg.get("params"),
                        self.config.permission_policy,
                        &self.worktree_root,
                        &self.pending_file_changes,
                    );
                    self.write_frame(&reply).await?;
                    continue;
                }
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    if let Some(params) = msg.get("params") {
                        if method == "account/rateLimits/updated" {
                            if let Some(ts) = extract_codex_rate_limits_resets_at(params) {
                                self.latest_resets_at = Some(ts);
                            }
                        }
                        cache_codex_file_change_item(&mut self.pending_file_changes, method, params);
                    }
                    if buffer_notifications
                        && self.buffered_notifications.len() < MAX_RETAINED_ACP_NOTIFICATIONS
                    {
                        self.buffered_notifications.push_back(msg);
                    }
                }
            }
        };
        match tokio::time::timeout(limit, fut).await {
            Ok(inner) => inner,
            Err(_) => {
                let stderr_note = self.format_stderr_tail();
                let suffix = if stderr_note.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr_note}")
                };
                Err(format!(
                    "Codex app-server RPC timed out waiting for id={expected_id}{suffix}"
                ))
            }
        }
    }

    async fn interrupt_and_drain(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        drain_limit: std::time::Duration,
        mut partial_line: Vec<u8>,
        abort_on_cancel: bool,
    ) -> Option<Value> {
        use tokio::io::AsyncBufReadExt;
        let id = self.alloc_id();
        let req = build_codex_request(
            id,
            "turn/interrupt",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
            }),
        );
        let _ = self
            .stdin
            .write_frame(&req, std::time::Duration::from_secs(1), None)
            .await;
        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut raw = if !partial_line.is_empty() && partial_line.last() != Some(&b'\n') {
            std::mem::take(&mut partial_line)
        } else {
            Vec::new()
        };
        let fut = async {
            loop {
                let mut total = raw.len();
                let mut got_any = total > 0;
                loop {
                    if abort_on_cancel
                        && self
                            .config
                            .cancel_flag
                            .as_ref()
                            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return None;
                    }
                    let fill_res = tokio::select! {
                        r = self.stdout.fill_buf() => Some(r),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => None,
                    };
                    let Some(fill_res) = fill_res else {
                        continue;
                    };
                    let Ok(chunk) = fill_res else {
                        return None;
                    };
                    if chunk.is_empty() {
                        break;
                    }
                    let pos = chunk.iter().position(|&b| b == b'\n');
                    let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                    if total + take > max_bytes {
                        return None;
                    }
                    raw.extend_from_slice(&chunk[..take]);
                    total += take;
                    got_any = true;
                    self.stdout.consume(take);
                    if pos.is_some() {
                        break;
                    }
                }
                if !got_any {
                    return None;
                }
                let line_bytes = std::mem::take(&mut raw);
                let Ok(line) = std::str::from_utf8(&line_bytes) else {
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if let (Some(req_id), Some(method)) = (
                    msg.get("id").filter(|v| !v.is_null()).cloned(),
                    msg.get("method").and_then(Value::as_str),
                ) {
                    let reply = handle_codex_server_request(
                        req_id,
                        method,
                        msg.get("params"),
                        AcpPermissionPolicy::DenyAll,
                        &self.worktree_root,
                        &self.pending_file_changes,
                    );
                    if self
                        .stdin
                        .write_frame(&reply, std::time::Duration::from_secs(1), None)
                        .await
                        .is_err()
                    {
                        return None;
                    }
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) == Some("turn/completed") {
                    if let Some(params) = msg.get("params") {
                        let tid_ok = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .is_none_or(|t| t == thread_id);
                        let turn_ok = params
                            .pointer("/turn/id")
                            .or_else(|| params.get("turnId"))
                            .and_then(Value::as_str)
                            == Some(turn_id);
                        if tid_ok && turn_ok {
                            return Some(params.clone());
                        }
                    }
                }
            }
        };
        tokio::time::timeout(drain_limit, fut).await.ok().flatten()
    }

    pub async fn initialize(&mut self) -> Result<Value, String> {
        let id = self.alloc_id();
        let req = build_codex_initialize_request(id);
        self.write_frame(&req).await?;
        let res = self
            .read_rpc_response_inner(id, self.config.request_timeout, false)
            .await?;
        self.agent_version = res
            .get("userAgent")
            .or_else(|| res.pointer("/serverInfo/version"))
            .or_else(|| res.get("version"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let init_notif = build_codex_notification("initialized", None);
        self.write_frame(&init_notif).await?;
        Ok(res)
    }

    pub async fn preflight_rate_limits(&mut self) -> Result<(), String> {
        let id = self.alloc_id();
        let req = build_codex_request(
            id,
            "account/rateLimits/read",
            json!({ "excludeResetCreditDetails": true }),
        );
        self.write_frame(&req).await?;
        match self
            .read_rpc_response_inner(id, self.config.request_timeout, false)
            .await
        {
            Ok(res) => {
                if let Some(ts) = extract_codex_rate_limits_resets_at(&res) {
                    self.latest_resets_at = Some(ts);
                }
                if let Some(exhausted_err) = check_codex_rate_limits_exhausted(&res) {
                    return Err(exhausted_err);
                }
                Ok(())
            }
            Err(err) => {
                let low = err.to_ascii_lowercase();
                if low.contains("cancelled by persona/operator")
                    || low.contains("closed stdout")
                    || low.contains("read failed")
                    || low.contains("write failed")
                    || low.contains("flush failed")
                    || low.contains("timed out")
                    || has_quota_or_429_signal(&low)
                    || low.contains("usagelimitexceeded")
                    || low.contains("ratelimitexceeded")
                    || low.contains("sessionbudgetexceeded")
                {
                    Err(err)
                } else {
                    Ok(())
                }
            }
        }
    }

    pub async fn list_models(&mut self) -> Result<AcpSessionModels, String> {
        let mut available: Vec<AcpModelInfo> = Vec::new();
        let mut default_model: Option<String> = None;
        let mut cursor: Option<String> = None;

        for _ in 0..5 {
            let id = self.alloc_id();
            let mut params = serde_json::Map::new();
            params.insert("includeHidden".to_owned(), json!(false));
            if let Some(ref c) = cursor {
                params.insert("cursor".to_owned(), json!(c));
            }
            let req = build_codex_request(id, "model/list", Value::Object(params));
            self.write_frame(&req).await?;
            let res = self
                .read_rpc_response_inner(id, self.config.request_timeout, false)
                .await?;
            if let Some(items) = res.get("data").and_then(Value::as_array) {
                for item in items {
                    let Some(mid) = item
                        .get("model")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let name = item
                        .get("displayName")
                        .or_else(|| item.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if item
                        .get("isDefault")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        && default_model.is_none()
                    {
                        default_model = Some(mid.to_owned());
                    }
                    if !available.iter().any(|m| m.id == mid) {
                        available.push(AcpModelInfo {
                            id: mid.to_owned(),
                            name,
                            description,
                        });
                    }
                }
            }
            cursor = res
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }

        if default_model.is_none() {
            default_model = available.first().map(|m| m.id.clone());
        }
        self.default_model_id = default_model.clone();
        self.models = AcpSessionModels {
            current_model_id: default_model,
            available,
            config_option_id: None,
            has_legacy_models: false,
            agent_version: self.agent_version.clone(),
        };
        Ok(self.models.clone())
    }

    pub async fn start_thread(
        &mut self,
        cwd: &Path,
        local_mcp_url: Option<&str>,
        model: Option<&str>,
    ) -> Result<String, String> {
        let canonical_cwd =
            crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let cwd_str = canonical_cwd.to_string_lossy().into_owned();
        let sandbox = if self.config.permission_policy == AcpPermissionPolicy::DenyAll {
            "read-only"
        } else {
            "workspace-write"
        };
        let mut mcp_servers = serde_json::Map::new();
        if self.config.permission_policy != AcpPermissionPolicy::DenyAll {
            if let Some(url) = local_mcp_url.map(str::trim).filter(|s| !s.is_empty()) {
                let mut srv = serde_json::Map::new();
                srv.insert("url".to_owned(), json!(url));
                if self.has_lease_token {
                    srv.insert(
                        "bearer_token_env_var".to_owned(),
                        json!("AI_PERSONAS_MCP_LEASE_TOKEN"),
                    );
                }
                srv.insert("enabled".to_owned(), json!(true));
                srv.insert("required".to_owned(), json!(false));
                mcp_servers.insert("ai-personas".to_owned(), Value::Object(srv));
            }
        }
        let mut params = serde_json::Map::new();
        params.insert("cwd".to_owned(), json!(cwd_str));
        params.insert("ephemeral".to_owned(), json!(true));
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert("model".to_owned(), json!(m));
        }
        params.insert("approvalPolicy".to_owned(), json!("untrusted"));
        params.insert("approvalsReviewer".to_owned(), json!("user"));
        params.insert("sandbox".to_owned(), json!(sandbox));
        params.insert(
            "config".to_owned(),
            json!({ "mcp_servers": mcp_servers }),
        );

        let id = self.alloc_id();
        let req = build_codex_request(id, "thread/start", Value::Object(params));
        self.write_frame(&req).await?;
        let res = self
            .read_rpc_response_inner(id, self.config.request_timeout, false)
            .await?;
        let tid = res
            .pointer("/thread/id")
            .or_else(|| res.get("threadId"))
            .or_else(|| res.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Codex app-server thread/start missing thread.id: {res}"))?
            .to_owned();
        if let Some(m) = res
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.models.current_model_id = Some(m.to_owned());
        } else if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            self.models.current_model_id = Some(m.to_owned());
        }
        self.thread_id = Some(tid.clone());
        Ok(tid)
    }

    pub async fn prompt_with_updates<F>(
        &mut self,
        prompt: &str,
        model: Option<&str>,
        effort: Option<&str>,
        on_update: F,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
    {
        let blocks = [json!({ "type": "text", "text": prompt })];
        self.prompt_blocks_with_updates(&blocks, model, effort, on_update)
            .await
    }

    pub async fn prompt_blocks_with_updates<F>(
        &mut self,
        blocks: &[Value],
        model: Option<&str>,
        effort: Option<&str>,
        mut on_update: F,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
    {
        use tokio::io::AsyncBufReadExt;
        const COMPLETED_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);
        const INTERRUPT_DRAIN_TIMEOUT: std::time::Duration =
            std::time::Duration::from_millis(1500);

        let tid = self
            .thread_id
            .clone()
            .ok_or_else(|| "no active Codex app-server thread".to_owned())?;
        let inputs = map_acp_blocks_to_codex_inputs(blocks)?;
        let canonical_cwd = crate::platform::canonicalize(&self.worktree_root)
            .unwrap_or_else(|_| self.worktree_root.clone());
        let cwd_str = canonical_cwd.to_string_lossy().into_owned();
        let sandbox_policy =
            build_codex_turn_sandbox_policy(self.config.permission_policy, &cwd_str);
        let effective_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.models.current_model_id.as_deref())
            .map(str::to_owned);

        let mut start_params = serde_json::Map::new();
        start_params.insert("threadId".to_owned(), json!(tid));
        start_params.insert("input".to_owned(), Value::Array(inputs));
        start_params.insert("cwd".to_owned(), json!(cwd_str));
        if let Some(ref m) = effective_model {
            start_params.insert("model".to_owned(), json!(m));
        }
        if let Some(e) = effort
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        {
            start_params.insert("effort".to_owned(), json!(e));
        }
        start_params.insert("approvalPolicy".to_owned(), json!("untrusted"));
        start_params.insert("approvalsReviewer".to_owned(), json!("user"));
        start_params.insert("sandboxPolicy".to_owned(), sandbox_policy);

        self.buffered_notifications.clear();
        self.pending_file_changes.clear();
        let start_id = self.alloc_id();
        let start_req = build_codex_request(start_id, "turn/start", Value::Object(start_params));
        self.write_frame(&start_req).await?;
        let start_res = self
            .read_rpc_response_inner(start_id, self.config.request_timeout, true)
            .await?;
        let turn_id = start_res
            .pointer("/turn/id")
            .or_else(|| start_res.get("turnId"))
            .or_else(|| start_res.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Codex app-server turn/start missing turn.id: {start_res}"))?
            .to_owned();

        enum CodexLoopError {
            TimedOut,
            Fatal(String),
        }

        let first_progress_timeout = (!self.config.first_progress_timeout.is_zero())
            .then_some(self.config.first_progress_timeout);
        let idle_stream_timeout = (!self.config.idle_stream_timeout.is_zero())
            .then_some(self.config.idle_stream_timeout);
        let mut effective_limit = self.config.prompt_timeout;
        let hard_cap = self
            .config
            .prompt_timeout_hard_cap
            .filter(|&cap| cap > effective_limit)
            .unwrap_or(effective_limit);
        let max_bytes = self.config.max_line_bytes.max(1024);

        let mut notifications: Vec<Value> = Vec::new();
        let mut notification_bytes: usize = 0;
        let mut raw: Vec<u8> = Vec::new();
        let started_at = tokio::time::Instant::now();
        let mut last_update_at = started_at;
        let mut last_substantive_update_at: Option<tokio::time::Instant> = None;
        let mut saw_progress = false;
        let mut saw_substantive_output = false;
        let mut saw_delta_text = false;
        let mut delta_seen_item_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut last_agent_message_text: Option<String> = None;
        let mut last_non_retry_error: Option<String> = None;
        let mut consecutive_quota_retries: usize = 0;
        let mut completed_at: Option<tokio::time::Instant> = None;
        let mut rerouted_model: Option<String> = None;

        let res = {
            let fut = async {
                loop {
                    if self
                        .config
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        let _ = self
                            .interrupt_and_drain(
                                &tid,
                                &turn_id,
                                INTERRUPT_DRAIN_TIMEOUT,
                                Vec::new(),
                                false,
                            )
                            .await;
                        return Err(CodexLoopError::Fatal(
                            "ACP workcell cancelled by persona/operator".to_owned(),
                        ));
                    }
                    if self
                        .config
                        .completed_flag
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
                    {
                        let since = *completed_at.get_or_insert_with(tokio::time::Instant::now);
                        if since.elapsed() >= COMPLETED_GRACE_PERIOD {
                            let _ = self
                                .interrupt_and_drain(
                                    &tid,
                                    &turn_id,
                                    INTERRUPT_DRAIN_TIMEOUT,
                                    Vec::new(),
                                    false,
                                )
                                .await;
                            return Ok(json!({
                                "stopReason": "end_turn",
                                "completed_via_mcp": true,
                                "turnId": turn_id,
                            }));
                        }
                    }

                    let msg: Value = if let Some(buffered) = self.buffered_notifications.pop_front()
                    {
                        buffered
                    } else {
                        raw.clear();
                        let mut total = 0usize;
                        loop {
                            if self
                                .config
                                .cancel_flag
                                .as_ref()
                                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                            {
                                let _ = self
                                    .interrupt_and_drain(
                                        &tid,
                                        &turn_id,
                                        INTERRUPT_DRAIN_TIMEOUT,
                                        std::mem::take(&mut raw),
                                        false,
                                    )
                                    .await;
                                return Err(CodexLoopError::Fatal(
                                    "ACP workcell cancelled by persona/operator".to_owned(),
                                ));
                            }
                            if self
                                .config
                                .completed_flag
                                .as_ref()
                                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
                            {
                                let since =
                                    *completed_at.get_or_insert_with(tokio::time::Instant::now);
                                if since.elapsed() >= COMPLETED_GRACE_PERIOD {
                                    let _ = self
                                        .interrupt_and_drain(
                                            &tid,
                                            &turn_id,
                                            INTERRUPT_DRAIN_TIMEOUT,
                                            std::mem::take(&mut raw),
                                            false,
                                        )
                                        .await;
                                    return Ok(json!({
                                        "stopReason": "end_turn",
                                        "completed_via_mcp": true,
                                        "turnId": turn_id,
                                    }));
                                }
                            }
                            if let Some(t) = first_progress_timeout.filter(|&t| {
                                completed_at.is_none()
                                    && !saw_progress
                                    && started_at.elapsed() >= t
                            }) {
                                let _ = self
                                    .interrupt_and_drain(
                                        &tid,
                                        &turn_id,
                                        INTERRUPT_DRAIN_TIMEOUT,
                                        std::mem::take(&mut raw),
                                        true,
                                    )
                                    .await;
                                return Err(CodexLoopError::Fatal(format!(
                                    "ACP prompt stalled before first update ({}s)",
                                    t.as_secs()
                                )));
                            }
                            if let Some(t) = idle_stream_timeout.filter(|&t| {
                                completed_at.is_none()
                                    && saw_progress
                                    && last_update_at.elapsed() >= t
                            }) {
                                let _ = self
                                    .interrupt_and_drain(
                                        &tid,
                                        &turn_id,
                                        INTERRUPT_DRAIN_TIMEOUT,
                                        std::mem::take(&mut raw),
                                        true,
                                    )
                                    .await;
                                return Err(CodexLoopError::Fatal(format!(
                                    "ACP stream stalled after progress ({}s without updates)",
                                    t.as_secs()
                                )));
                            }
                            let elapsed = started_at.elapsed();
                            if elapsed >= effective_limit {
                                let active_recency = idle_stream_timeout
                                    .map_or(std::time::Duration::from_secs(30), |t| {
                                        t.min(std::time::Duration::from_secs(30))
                                    })
                                    .max(std::time::Duration::from_millis(50));
                                let ext = self.config.prompt_active_extension;
                                if saw_substantive_output
                                    && !ext.is_zero()
                                    && last_substantive_update_at
                                        .is_some_and(|t| t.elapsed() < active_recency)
                                    && effective_limit < hard_cap
                                    && elapsed < hard_cap
                                {
                                    effective_limit =
                                        effective_limit.saturating_add(ext).min(hard_cap);
                                } else {
                                    return Err(CodexLoopError::TimedOut);
                                }
                            }
                            let poll_sleep = std::time::Duration::from_millis(250).min(
                                effective_limit
                                    .saturating_sub(started_at.elapsed())
                                    .max(std::time::Duration::from_millis(1)),
                            );
                            let fill_res = tokio::select! {
                                r = self.stdout.fill_buf() => Some(r),
                                _ = tokio::time::sleep(poll_sleep) => None,
                            };
                            let Some(fill_res) = fill_res else {
                                continue;
                            };
                            let chunk = fill_res.map_err(|e| {
                                CodexLoopError::Fatal(format!("Codex app-server read failed: {e}"))
                            })?;
                            if chunk.is_empty() {
                                break;
                            }
                            let pos = chunk.iter().position(|&b| b == b'\n');
                            let take = pos.map(|p| p + 1).unwrap_or(chunk.len());
                            if total + take > max_bytes {
                                return Err(CodexLoopError::Fatal(format!(
                                    "Codex app-server NDJSON frame exceeded max_line_bytes={max_bytes}"
                                )));
                            }
                            raw.extend_from_slice(&chunk[..take]);
                            total += take;
                            self.stdout.consume(take);
                            if pos.is_some() {
                                break;
                            }
                        }
                        if total == 0 {
                            let status_note = match self.try_wait_child() {
                                Ok(Some(st)) => format!(" (exit {st})"),
                                _ => String::new(),
                            };
                            let stderr_note = self.format_stderr_tail();
                            let stdin_note = self.stdin.last_error().unwrap_or_default();
                            let detail = if !stderr_note.is_empty() {
                                stderr_note
                            } else {
                                stdin_note
                            };
                            let suffix = if detail.is_empty() {
                                String::new()
                            } else {
                                format!(": {detail}")
                            };
                            return Err(CodexLoopError::Fatal(format!(
                                "Codex app-server closed stdout before turn/completed{status_note}{suffix}"
                            )));
                        }
                        let line = std::str::from_utf8(&raw).map_err(|e| {
                            CodexLoopError::Fatal(format!("non-UTF-8 Codex app-server frame: {e}"))
                        })?;
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(v) => v,
                            Err(_) => {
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
                        }
                    };

                    if let (Some(req_id), Some(method)) = (
                        msg.get("id").filter(|v| !v.is_null()).cloned(),
                        msg.get("method").and_then(Value::as_str),
                    ) {
                        let reply = handle_codex_server_request(
                            req_id,
                            method,
                            msg.get("params"),
                            self.config.permission_policy,
                            &self.worktree_root,
                            &self.pending_file_changes,
                        );
                        // Under `DenyAll`, refused approval requests MUST NOT reset idle/first-progress timeouts.
                        if self.config.permission_policy != AcpPermissionPolicy::DenyAll {
                            saw_progress = true;
                            last_update_at = tokio::time::Instant::now();
                            consecutive_quota_retries = 0;
                        }
                        self.write_frame(&reply)
                            .await
                            .map_err(CodexLoopError::Fatal)?;
                        continue;
                    }

                    let Some(method) = msg.get("method").and_then(Value::as_str) else {
                        continue;
                    };
                    let empty_params = Value::Null;
                    let params = msg.get("params").unwrap_or(&empty_params);

                    if method == "account/rateLimits/updated" {
                        if let Some(ts) = extract_codex_rate_limits_resets_at(params) {
                            self.latest_resets_at = Some(ts);
                        }
                        continue;
                    }

                    if let Some(ntid) = params.get("threadId").and_then(Value::as_str) {
                        if ntid != tid {
                            continue;
                        }
                    }

                    if method == "turn/completed" {
                        let completed_turn_id = params
                            .pointer("/turn/id")
                            .or_else(|| params.get("turnId"))
                            .and_then(Value::as_str);
                        if completed_turn_id != Some(turn_id.as_str()) {
                            continue;
                        }
                        let status = params
                            .pointer("/turn/status")
                            .and_then(Value::as_str)
                            .unwrap_or("completed");
                        match status {
                            "completed" => {
                                let mut result = json!({
                                    "stopReason": "end_turn",
                                    "turnId": turn_id,
                                    "status": status,
                                });
                                if let Some(ref text) = last_agent_message_text {
                                    if !text.trim().is_empty() {
                                        result["text"] = json!(text);
                                    }
                                }
                                return Ok(result);
                            }
                            "failed" => {
                                let turn_err = params
                                    .pointer("/turn/error")
                                    .filter(|v| !v.is_null());
                                let err_msg = if turn_err.is_some() {
                                    format_codex_turn_error(turn_err, self.latest_resets_at)
                                } else if let Some(prev) = last_non_retry_error.take() {
                                    prev
                                } else {
                                    format_codex_turn_error(None, self.latest_resets_at)
                                };
                                return Err(CodexLoopError::Fatal(err_msg));
                            }
                            "interrupted" => {
                                if completed_at.is_some() {
                                    return Ok(json!({
                                        "stopReason": "end_turn",
                                        "completed_via_mcp": true,
                                        "turnId": turn_id,
                                    }));
                                }
                                let turn_err = params
                                    .pointer("/turn/error")
                                    .filter(|v| !v.is_null());
                                if turn_err.is_some() {
                                    return Err(CodexLoopError::Fatal(format_codex_turn_error(
                                        turn_err,
                                        self.latest_resets_at,
                                    )));
                                }
                                return Ok(json!({
                                    "stopReason": "cancelled",
                                    "turnId": turn_id,
                                    "status": "interrupted",
                                }));
                            }
                            _ => {
                                return Ok(json!({
                                    "stopReason": "end_turn",
                                    "turnId": turn_id,
                                    "status": status,
                                }));
                            }
                        }
                    }

                    if let Some(nturn) = params.get("turnId").and_then(Value::as_str) {
                        if nturn != turn_id {
                            continue;
                        }
                    }

                    match method {
                        "item/agentMessage/delta" => {
                            let delta = params
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !delta.is_empty() {
                                saw_delta_text = true;
                                if let Some(item_id) =
                                    params.get("itemId").and_then(Value::as_str)
                                {
                                    if !item_id.is_empty() {
                                        delta_seen_item_ids.insert(item_id.to_owned());
                                    }
                                }
                                if !delta.trim().is_empty() {
                                    let now = tokio::time::Instant::now();
                                    saw_progress = true;
                                    saw_substantive_output = true;
                                    last_update_at = now;
                                    last_substantive_update_at = Some(now);
                                    consecutive_quota_retries = 0;
                                }
                                let synth = build_synthetic_acp_text_update(
                                    &tid,
                                    "agent_message_chunk",
                                    delta,
                                );
                                on_update(&synth);
                                push_bounded_notification(
                                    &mut notifications,
                                    &mut notification_bytes,
                                    synth,
                                );
                            }
                        }
                        "item/reasoning/summaryTextDelta"
                        | "item/reasoning/textDelta"
                        | "item/plan/delta" => {
                            let delta = params
                                .get("delta")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !delta.is_empty() {
                                if !delta.trim().is_empty() {
                                    let now = tokio::time::Instant::now();
                                    saw_progress = true;
                                    saw_substantive_output = true;
                                    last_update_at = now;
                                    last_substantive_update_at = Some(now);
                                    consecutive_quota_retries = 0;
                                }
                                let synth = build_synthetic_acp_text_update(
                                    &tid,
                                    "agent_thought_chunk",
                                    delta,
                                );
                                on_update(&synth);
                                push_bounded_notification(
                                    &mut notifications,
                                    &mut notification_bytes,
                                    synth,
                                );
                            }
                        }
                        "item/fileChange/patchUpdated" => {
                            cache_codex_file_change_item(
                                &mut self.pending_file_changes,
                                method,
                                params,
                            );
                        }
                        "item/started" => {
                            cache_codex_file_change_item(
                                &mut self.pending_file_changes,
                                method,
                                params,
                            );
                            if let Some(item) = params.get("item") {
                                if let Some(title) = codex_item_tool_title(item) {
                                    if self.config.permission_policy != AcpPermissionPolicy::DenyAll
                                    {
                                        saw_progress = true;
                                        last_update_at = tokio::time::Instant::now();
                                        consecutive_quota_retries = 0;
                                    }
                                    let synth = build_synthetic_acp_tool_update(
                                        &tid,
                                        "tool_call",
                                        &title,
                                        "running",
                                    );
                                    on_update(&synth);
                                    push_bounded_notification(
                                        &mut notifications,
                                        &mut notification_bytes,
                                        synth,
                                    );
                                }
                            }
                        }
                        "item/completed" => {
                            cache_codex_file_change_item(
                                &mut self.pending_file_changes,
                                method,
                                params,
                            );
                            if let Some(item) = params.get("item") {
                                let item_type =
                                    item.get("type").and_then(Value::as_str).unwrap_or("");
                                if item_type == "agentMessage" {
                                    if let Some(text) =
                                        item.get("text").and_then(Value::as_str)
                                    {
                                        if !text.is_empty() {
                                            last_agent_message_text = Some(text.to_owned());
                                            let item_id = item
                                                .get("id")
                                                .and_then(Value::as_str)
                                                .unwrap_or("");
                                            let already_streamed = if !item_id.is_empty() {
                                                delta_seen_item_ids.contains(item_id)
                                            } else {
                                                saw_delta_text
                                            };
                                            if !already_streamed {
                                                if !text.trim().is_empty() {
                                                    let now = tokio::time::Instant::now();
                                                    saw_progress = true;
                                                    saw_substantive_output = true;
                                                    last_update_at = now;
                                                    last_substantive_update_at = Some(now);
                                                    consecutive_quota_retries = 0;
                                                }
                                                let synth = build_synthetic_acp_text_update(
                                                    &tid,
                                                    "agent_message_chunk",
                                                    text,
                                                );
                                                on_update(&synth);
                                                push_bounded_notification(
                                                    &mut notifications,
                                                    &mut notification_bytes,
                                                    synth,
                                                );
                                            }
                                        }
                                    }
                                } else if let Some(title) = codex_item_tool_title(item) {
                                    let status = item
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed");
                                    if self.config.permission_policy != AcpPermissionPolicy::DenyAll
                                    {
                                        saw_progress = true;
                                        last_update_at = tokio::time::Instant::now();
                                        consecutive_quota_retries = 0;
                                    }
                                    let synth = build_synthetic_acp_tool_update(
                                        &tid,
                                        "tool_call_update",
                                        &title,
                                        status,
                                    );
                                    on_update(&synth);
                                    push_bounded_notification(
                                        &mut notifications,
                                        &mut notification_bytes,
                                        synth,
                                    );
                                }
                            }
                        }
                        "model/rerouted" => {
                            if let Some(to_model) = params
                                .get("toModel")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                self.models.current_model_id = Some(to_model.to_owned());
                                rerouted_model = Some(to_model.to_owned());
                            }
                        }
                        "error" => {
                            let will_retry = params
                                .get("willRetry")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let turn_error = params.get("error");
                            if will_retry {
                                let stderr_low = self.format_stderr_tail().to_ascii_lowercase();
                                if is_codex_quota_or_429_error(turn_error, &stderr_low) {
                                    consecutive_quota_retries += 1;
                                    if consecutive_quota_retries >= 2 {
                                        let formatted = format_codex_turn_error(
                                            turn_error,
                                            self.latest_resets_at,
                                        );
                                        let _ = self
                                            .interrupt_and_drain(
                                                &tid,
                                                &turn_id,
                                                INTERRUPT_DRAIN_TIMEOUT,
                                                Vec::new(),
                                                true,
                                            )
                                            .await;
                                        return Err(CodexLoopError::Fatal(formatted));
                                    }
                                }
                            } else {
                                last_non_retry_error = Some(format_codex_turn_error(
                                    turn_error,
                                    self.latest_resets_at,
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            };
            tokio::time::timeout(
                hard_cap.saturating_add(std::time::Duration::from_secs(5)),
                fut,
            )
            .await
        };

        let result = match res {
            Ok(Ok(val)) => val,
            Ok(Err(CodexLoopError::Fatal(e))) => return Err(e),
            Ok(Err(CodexLoopError::TimedOut)) | Err(_) => {
                if self
                    .config
                    .completed_flag
                    .as_ref()
                    .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
                {
                    let _ = self
                        .interrupt_and_drain(
                            &tid,
                            &turn_id,
                            INTERRUPT_DRAIN_TIMEOUT,
                            raw,
                            false,
                        )
                        .await;
                    json!({
                        "stopReason": "end_turn",
                        "completed_via_mcp": true,
                        "turnId": turn_id,
                    })
                } else {
                    let drained = self
                        .interrupt_and_drain(
                            &tid,
                            &turn_id,
                            INTERRUPT_DRAIN_TIMEOUT,
                            raw,
                            true,
                        )
                        .await;
                    if drained
                        .as_ref()
                        .and_then(|p| p.pointer("/turn/status").and_then(Value::as_str))
                        == Some("completed")
                    {
                        let mut r = json!({
                            "stopReason": "end_turn",
                            "turnId": turn_id,
                            "status": "completed",
                        });
                        if let Some(ref text) = last_agent_message_text {
                            if !text.trim().is_empty() {
                                r["text"] = json!(text);
                            }
                        }
                        r
                    } else {
                        let stderr_note = self.format_stderr_tail();
                        let suffix = if stderr_note.is_empty() {
                            String::new()
                        } else {
                            format!(": {stderr_note}")
                        };
                        return Err(format!(
                            "Codex app-server turn timed out after {}s{suffix}",
                            effective_limit.as_secs()
                        ));
                    }
                }
            }
        };

        let resolved_model = rerouted_model
            .or(effective_model)
            .or_else(|| self.models.current_model_id.clone());
        let resolved_model_name = resolved_model
            .as_deref()
            .and_then(|m| self.models.display_name_for(m));
        Ok(AcpPromptOutcome {
            session_id: tid,
            result,
            notifications,
            resolved_model,
            resolved_model_name,
            available_models: self.models.available.clone(),
        })
    }

    pub async fn shutdown(&mut self) {
        if let Some(tid) = self.thread_id.take() {
            let id = self.alloc_id();
            let req = build_codex_request(id, "thread/unsubscribe", json!({ "threadId": tid }));
            if self
                .stdin
                .write_frame(&req, std::time::Duration::from_millis(500), None)
                .await
                .is_ok()
            {
                let _ = self
                    .read_rpc_response_inner(id, std::time::Duration::from_millis(500), false)
                    .await;
            }
        }
        self.stdin
            .close_and_drain(std::time::Duration::from_millis(200))
            .await;
        if let Some(pid) = self.child_pid.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
                .await
                .is_err()
            {
                kill_process_group_only(pid);
                let _ = self.child.start_kill();
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
                        .await;
            } else {
                kill_process_group_after_reap(pid, self.child_start_ticks);
            }
            if let Some(ref slot) = self.config.active_child_pid {
                let _ = slot.compare_exchange(
                    pid,
                    0,
                    std::sync::atomic::Ordering::Release,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_prompt_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt_blocks: &[Value],
        config: StdioAcpSessionConfig,
        on_update: F,
        mut on_model_active: M,
    ) -> Result<(Self, AcpPromptOutcome), String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let mut session =
            Self::spawn(descriptor, worktree_dir, local_mcp_url, lease_token, config)?;
        let outcome = async {
            session.initialize().await?;
            session.preflight_rate_limits().await?;
            match session.list_models().await {
                Ok(discovered) => {
                    if !discovered.available.is_empty() {
                        cache_acp_models(descriptor, discovered);
                    }
                }
                Err(e) if e.contains("-32601") => {}
                Err(e) => return Err(e),
            }
            let resolved_model = resolve_codex_model(
                model,
                &session.models.available,
                session.default_model_id.as_deref(),
            );
            session
                .start_thread(worktree_dir, local_mcp_url, resolved_model.as_deref())
                .await?;
            if let Some(active) = resolved_model
                .as_deref()
                .or(session.models.current_model_id.as_deref())
                .map(str::to_owned)
            {
                let display_name = session.models.display_name_for(&active);
                on_model_active(&active, display_name.as_deref(), &session.models);
            }
            session.clear_stderr_tail();
            let outcome = session
                .prompt_blocks_with_updates(
                    prompt_blocks,
                    resolved_model.as_deref(),
                    effort,
                    on_update,
                )
                .await?;
            if let Some(ref rm) = outcome.resolved_model {
                on_model_active(rm, outcome.resolved_model_name.as_deref(), &session.models);
            }
            Ok::<AcpPromptOutcome, String>(outcome)
        }
        .await;
        match outcome {
            Ok(ok) => Ok((session, ok)),
            Err(err) => {
                session.shutdown().await;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn_blocks_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: Option<&str>,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt_blocks: &[Value],
        config: StdioAcpSessionConfig,
        on_update: F,
        on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let (mut session, outcome) = Self::connect_and_prompt_with_callbacks(
            descriptor,
            worktree_dir,
            local_mcp_url,
            lease_token,
            model,
            effort,
            prompt_blocks,
            config,
            on_update,
            on_model_active,
        )
        .await?;
        session.shutdown().await;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_turn_with_callbacks<F, M>(
        descriptor: &AcpAgentDescriptor,
        worktree_dir: &Path,
        local_mcp_url: &str,
        lease_token: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        prompt: &str,
        config: StdioAcpSessionConfig,
        on_update: F,
        on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let blocks = [json!({ "type": "text", "text": prompt })];
        Self::run_single_turn_blocks_with_callbacks(
            descriptor,
            worktree_dir,
            Some(local_mcp_url),
            lease_token,
            model,
            effort,
            &blocks,
            config,
            on_update,
            on_model_active,
        )
        .await
    }
}

/// Zero-token ACP model discovery probe (`initialize` -> `session/new(mcpServers: [])` -> `shutdown`,
/// or `initialize` -> `model/list` -> `shutdown` for `AcpTransport::CodexAppServer`).
pub fn probe_acp_agent_models_blocking(
    desc: &AcpAgentDescriptor,
    timeout: std::time::Duration,
) -> Result<AcpSessionModels, String> {
    if !desc.installed {
        return Err(format!("ACP agent `{}` is not installed", desc.id));
    }
    if !matches!(
        desc.transport,
        AcpTransport::StdioAcp | AcpTransport::CodexAppServer
    ) {
        return Err(format!(
            "ACP model probe only supports StdioAcp and CodexAppServer transports (got {:?})",
            desc.transport
        ));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime for ACP probe: {e}"))?;
    let isolated_tempdir = tempfile::Builder::new()
        .prefix("ai-personas-acp-probe-")
        .tempdir()
        .map_err(|e| format!("failed to create isolated ACP probe directory: {e}"))?;
    let cwd = isolated_tempdir.path().to_path_buf();
    let cfg = StdioAcpSessionConfig {
        request_timeout: timeout,
        prompt_timeout: timeout,
        permission_policy: AcpPermissionPolicy::DenyAll,
        ..StdioAcpSessionConfig::default()
    };
    let res = match desc.transport {
        AcpTransport::StdioAcp => rt.block_on(async {
            let mut session = StdioAcpSession::spawn(desc, &cwd, cfg)?;
            let out = async {
                session.initialize().await?;
                session.new_session_opt(&cwd, None, None).await?;
                Ok::<AcpSessionModels, String>(session.session_models().clone())
            }
            .await;
            session.shutdown().await;
            out
        }),
        AcpTransport::CodexAppServer => rt.block_on(async {
            let mut session = CodexAppServerSession::spawn(desc, &cwd, None, None, cfg)?;
            let out = async {
                session.initialize().await?;
                session.list_models().await
            }
            .await;
            session.shutdown().await;
            out
        }),
        AcpTransport::ClaudeHeadless => unreachable!(),
    };
    if let Ok(ref models) = res {
        cache_acp_models(desc, models.clone());
    }
    res
}

/// Return cached zero-token ACP models if fresh (6h TTL for hits, 5m TTL for errors),
/// or run a bounded zero-token probe when `allow_probe` is true.
pub fn get_or_probe_acp_models(
    desc: &AcpAgentDescriptor,
    allow_probe: bool,
    timeout: std::time::Duration,
) -> Option<Result<AcpSessionModels, String>> {
    if !desc.installed
        || !matches!(
            desc.transport,
            AcpTransport::StdioAcp | AcpTransport::CodexAppServer
        )
    {
        return None;
    }
    let fp = descriptor_fingerprint(desc);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Ok(map) = acp_model_cache().lock() {
        if let Some(entry) = map.get(&desc.id) {
            let ttl = if entry.result.is_ok() { 6 * 3600 } else { 300 };
            if entry.fingerprint == fp && (now_unix - entry.probed_unix) < ttl {
                return Some(entry.result.clone());
            }
        }
    }
    if !allow_probe {
        return None;
    }
    let res = probe_acp_agent_models_blocking(desc, timeout);
    let probed_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(now_unix);
    if let Ok(mut map) = acp_model_cache().lock() {
        map.insert(
            desc.id.clone(),
            CachedAcpModelEntry {
                fingerprint: fp,
                probed_unix,
                result: res.clone(),
            },
        );
    }
    Some(res)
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
                    {"value": "google-ai-plan/gemini-4-hydrogen", "name": "Google AI Ultra / Gemini 4 Hydrogen"},
                    {"value": "google-ai-plan/gemini-4-carbon", "name": "Google AI Ultra / Gemini 4 Carbon"},
                    {"value": "openai/gpt-5.6-luna", "name": "OpenAI / GPT-5.6 Luna"},
                    {"value": "openai/gpt-6-astra", "name": "OpenAI / GPT-6 Astra"},
                    {"value": "opencode/deepseek-v4.1-flash-free", "name": "DeepSeek Flash Free"}
                ]
            }]
        });
        let models = extract_acp_session_models(&res);
        assert_eq!(
            models.current_model_id.as_deref(),
            Some("google-ai-plan/gemini-4-hydrogen")
        );
        assert_eq!(models.available.len(), 5);
        assert_eq!(
            models.display_name_for("openai/gpt-5.6-luna").as_deref(),
            Some("OpenAI / GPT-5.6 Luna")
        );
        let cands = pick_fallback_models(
            &models.available,
            models.current_model_id.as_deref(),
            true,
        );
        assert_eq!(
            cands,
            vec![
                "openai/gpt-5.6-luna".to_owned(),
                "opencode/deepseek-v4.1-flash-free".to_owned()
            ]
        );
        let intra = pick_fallback_models(
            &models.available,
            Some("openai/gpt-6-astra"),
            false,
        );
        assert_eq!(intra[0], "openai/gpt-5.6-luna");
        assert!(is_acp_provider_auth_error(
            r#"ACP RPC error (id=3): {"code":-32000,"message":"Authentication required: provider authentication required"}"#
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            r#"ACP RPC error (id=5): {"code":-32603,"message":"Internal error: model_not_found: The 'gpt-6-astra' model is not supported when using Codex with a ChatGPT account."}"#
        ));
    }

    #[test]
    fn extracts_legacy_models_from_agy_and_gemini_cli() {
        let agy_res = json!({
            "sessionId": "s1",
            "models": {
                "currentModelId": "gemini-4-neon-high",
                "availableModels": [
                    {"modelId": "gemini-4-neon-high", "name": "Gemini Neon (High)"},
                    {"modelId": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)"}
                ]
            },
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "gemini-4-neon",
                "options": [{"value": "gemini-4-neon", "name": "Gemini Neon"}]
            }]
        });
        let m = extract_acp_session_models(&agy_res);
        assert!(m.has_legacy_models);
        assert_eq!(m.current_model_id.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(
            m.display_name_for("gemini-4-neon-high").as_deref(),
            Some("Gemini Neon (High)")
        );
    }

    #[test]
    fn permission_policy_denies_shell_even_when_workspace_path_contains_ai_personas() {
        let dir = tempfile::tempdir().unwrap();
        let shell_call = json!({
            "toolCall": {
                "kind": "execute",
                "name": "run_command",
                "title": "Run rm -rf /home/tester/.local/share/ai-personas/workspaces/demo"
            }
        });
        assert!(!evaluate_acp_permission(Some(&shell_call), dir.path()));
        let other_call = json!({
            "toolCall": {
                "kind": "other",
                "title": "github/delete_file"
            }
        });
        assert!(!evaluate_acp_permission(Some(&other_call), dir.path()));
        let mcp_call = json!({
            "toolCall": {
                "kind": "other",
                "title": "Call personas_workspace_list",
                "rawInput": {
                    "ServerName": "ai-personas",
                    "ToolName": "personas_workspace_list"
                }
            }
        });
        assert!(evaluate_acp_permission(Some(&mcp_call), dir.path()));

        // agy acp wraps MCP calls under `kind: "execute"` + `name: "call_mcp_tool"`.
        let agy_mcp = json!({
            "toolCall": {
                "kind": "execute",
                "name": "call_mcp_tool",
                "title": "MCP Tool personas_claim_delegated_task",
                "rawInput": {
                    "ServerName": "ai-personas",
                    "ToolName": "personas_claim_delegated_task",
                    "Arguments": {"task_id": "wc_1"}
                }
            }
        });
        assert!(evaluate_acp_permission(Some(&agy_mcp), dir.path()));

        // Other MCP servers or shell commands mentioning an allowlisted tool name stay denied.
        let other_srv = json!({
            "toolCall": {
                "kind": "execute",
                "name": "call_mcp_tool",
                "rawInput": {
                    "ServerName": "github",
                    "ToolName": "personas_claim_delegated_task"
                }
            }
        });
        assert!(!evaluate_acp_permission(Some(&other_srv), dir.path()));

        let spoofed_shell = json!({
            "toolCall": {
                "kind": "execute",
                "name": "bash",
                "title": "echo personas_complete_task",
                "rawInput": {"command": "echo personas_complete_task"}
            }
        });
        assert!(!evaluate_acp_permission(Some(&spoofed_shell), dir.path()));

        assert!(is_acp_retryable_model_or_auth_error(
            r#"ACP RPC error (id=3): {"code":429,"message":"You exceeded your current quota"}"#
        ));
        let gemini_models = vec![
            AcpModelInfo { id: "auto".into(), name: Some("Auto".into()), description: None },
            AcpModelInfo { id: "gemini-3.1-pro-preview".into(), name: Some("Pro".into()), description: None },
            AcpModelInfo { id: "gemini-3-flash-preview".into(), name: Some("Flash".into()), description: None },
            AcpModelInfo { id: "gemini-3.5-flash-lite".into(), name: Some("Flash Lite".into()), description: None },
        ];
        let fb = pick_fallback_models(&gemini_models, Some("auto"), false);
        assert_eq!(fb[0], "gemini-3-flash-preview");

        // gemini --acp sends structured `_meta["gemini-cli"].mcp` metadata.
        let gemini_mcp_ok = json!({
            "toolCall": {
                "kind": "other",
                "title": "personas_claim_delegated_task(task_id: wc_1)",
                "_meta": {
                    "gemini-cli": {
                        "mcp": {
                            "server_name": "ai-personas",
                            "tool_name": "personas_claim_delegated_task"
                        }
                    }
                }
            }
        });
        assert!(evaluate_acp_permission(Some(&gemini_mcp_ok), dir.path()));
        let gemini_mcp_other = json!({
            "toolCall": {
                "kind": "other",
                "title": "personas_claim_delegated_task(task_id: wc_1)",
                "_meta": {
                    "gemini-cli": {
                        "mcp": {
                            "server_name": "untrusted-server",
                            "tool_name": "personas_claim_delegated_task"
                        }
                    }
                }
            }
        });
        assert!(!evaluate_acp_permission(Some(&gemini_mcp_other), dir.path()));
    }

    #[test]
    fn scoped_acp_command_env_from_isolates_byok_keys_per_harness() {
        let mut parent = std::collections::BTreeMap::new();
        parent.insert("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned());
        parent.insert("HOME".to_owned(), "/home/tester".to_owned());
        parent.insert(
            "ANTHROPIC_API_KEY".to_owned(),
            "sk-ant-api03-test-key-1234567890".to_owned(),
        );
        parent.insert(
            "ANTHROPIC_BASE_URL".to_owned(),
            "https://anthropic.proxy.internal".to_owned(),
        );
        parent.insert(
            "GEMINI_API_KEY".to_owned(),
            "AIzaSyTestGeminiKey1234567890abcdef".to_owned(),
        );
        parent.insert(
            "GOOGLE_API_KEY".to_owned(),
            "AIzaSyTestGoogleKey1234567890abcdef".to_owned(),
        );
        parent.insert(
            "OPENAI_API_KEY".to_owned(),
            "sk-proj-test-openai-key-1234567890".to_owned(),
        );
        parent.insert(
            "OPENAI_BASE_URL".to_owned(),
            "https://openai.proxy.internal/v1".to_owned(),
        );
        parent.insert("CODEX_HOME".to_owned(), "/tmp/custom-codex-home".to_owned());
        parent.insert(
            "OPENROUTER_API_KEY".to_owned(),
            "sk-or-v1-test-openrouter-key-1234567890".to_owned(),
        );
        parent.insert(
            "OPENCODE_API_KEY".to_owned(),
            "oc-test-opencode-key-1234567890".to_owned(),
        );
        parent.insert(
            "AWS_SECRET_ACCESS_KEY".to_owned(),
            "aws-test-secret-placeholder-not-real".to_owned(),
        );
        parent.insert(
            "GITHUB_TOKEN".to_owned(),
            "ghp_test_placeholder_token_not_real".to_owned(),
        );
        parent.insert(
            "ARBITRARY_SECRET".to_owned(),
            "top-secret-arbitrary-value-123456".to_owned(),
        );
        parent.insert("SSH_AUTH_SOCK".to_owned(), "/tmp/ssh-agent.sock".to_owned());
        parent.insert(
            "AI_PERSONAS_MCP_BOOTSTRAP_TOKEN".to_owned(),
            "ap_boot_secret_123456".to_owned(),
        );
        parent.insert(
            "CUSTOM_ACP_API_KEY".to_owned(),
            "custom-agent-secret-9876543210".to_owned(),
        );

        for claude_id in ["claude", "claude_code", "claude_acp"] {
            let env = scoped_acp_command_env_from(claude_id, &parent, &[]);
            assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/local/bin:/usr/bin"));
            assert_eq!(
                env.get("ANTHROPIC_API_KEY").map(String::as_str),
                Some("sk-ant-api03-test-key-1234567890")
            );
            assert_eq!(
                env.get("ANTHROPIC_BASE_URL").map(String::as_str),
                Some("https://anthropic.proxy.internal")
            );
            assert!(!env.contains_key("OPENAI_API_KEY"));
            assert!(!env.contains_key("OPENAI_BASE_URL"));
            assert!(!env.contains_key("CODEX_HOME"));
            assert!(!env.contains_key("GEMINI_API_KEY"));
            assert!(!env.contains_key("GOOGLE_API_KEY"));
            assert!(!env.contains_key("OPENROUTER_API_KEY"));
            assert!(!env.contains_key("OPENCODE_API_KEY"));
            assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));
            assert!(!env.contains_key("SSH_AUTH_SOCK"));
            assert!(!env.contains_key("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN"));
        }

        for gemini_id in ["gemini_cli", "gemini"] {
            let env = scoped_acp_command_env_from(gemini_id, &parent, &[]);
            assert_eq!(
                env.get("GEMINI_API_KEY").map(String::as_str),
                Some("AIzaSyTestGeminiKey1234567890abcdef")
            );
            assert_eq!(
                env.get("GOOGLE_API_KEY").map(String::as_str),
                Some("AIzaSyTestGoogleKey1234567890abcdef")
            );
            assert!(!env.contains_key("ANTHROPIC_API_KEY"));
            assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
            assert!(!env.contains_key("OPENAI_API_KEY"));
            assert!(!env.contains_key("CODEX_HOME"));
            assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));
        }

        for codex_id in ["codex", "codex_acp"] {
            let env = scoped_acp_command_env_from(codex_id, &parent, &[]);
            assert_eq!(
                env.get("OPENAI_API_KEY").map(String::as_str),
                Some("sk-proj-test-openai-key-1234567890")
            );
            assert_eq!(
                env.get("OPENAI_BASE_URL").map(String::as_str),
                Some("https://openai.proxy.internal/v1")
            );
            assert_eq!(
                env.get("CODEX_HOME").map(String::as_str),
                Some("/tmp/custom-codex-home")
            );
            assert!(!env.contains_key("ANTHROPIC_API_KEY"));
            assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
            assert!(!env.contains_key("GEMINI_API_KEY"));
            assert!(!env.contains_key("GOOGLE_API_KEY"));
            assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));
        }

        let opencode_env = scoped_acp_command_env_from("opencode", &parent, &[]);
        assert_eq!(
            opencode_env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-proj-test-openai-key-1234567890")
        );
        assert_eq!(
            opencode_env.get("OPENROUTER_API_KEY").map(String::as_str),
            Some("sk-or-v1-test-openrouter-key-1234567890")
        );
        assert_eq!(
            opencode_env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-api03-test-key-1234567890")
        );
        assert_eq!(
            opencode_env.get("GEMINI_API_KEY").map(String::as_str),
            Some("AIzaSyTestGeminiKey1234567890abcdef")
        );
        assert_eq!(
            opencode_env.get("GOOGLE_API_KEY").map(String::as_str),
            Some("AIzaSyTestGoogleKey1234567890abcdef")
        );
        assert_eq!(
            opencode_env.get("OPENCODE_API_KEY").map(String::as_str),
            Some("oc-test-opencode-key-1234567890")
        );
        assert!(!opencode_env.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!opencode_env.contains_key("GITHUB_TOKEN"));
        assert!(!opencode_env.contains_key("ARBITRARY_SECRET"));
        assert!(!opencode_env.contains_key("CODEX_HOME"));
        assert!(!opencode_env.contains_key("SSH_AUTH_SOCK"));
        assert!(!opencode_env.contains_key("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN"));

        let custom_passthrough = vec![
            "CUSTOM_ACP_API_KEY".to_owned(),
            "SSH_AUTH_SOCK".to_owned(),
            "AI_PERSONAS_MCP_BOOTSTRAP_TOKEN".to_owned(),
        ];
        let custom_env =
            scoped_acp_command_env_from("my_custom_acp", &parent, &custom_passthrough);
        assert_eq!(
            custom_env.get("CUSTOM_ACP_API_KEY").map(String::as_str),
            Some("custom-agent-secret-9876543210")
        );
        assert!(!custom_env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!custom_env.contains_key("OPENAI_API_KEY"));
        assert!(!custom_env.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!custom_env.contains_key("SSH_AUTH_SOCK"));
        assert!(!custom_env.contains_key("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN"));

        let mut blank_parent = std::collections::BTreeMap::new();
        blank_parent.insert("ANTHROPIC_API_KEY".to_owned(), "   ".to_owned());
        let blank_env = scoped_acp_command_env_from("claude", &blank_parent, &[]);
        assert!(!blank_env.contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn loads_custom_acp_descriptors_from_path_array_wrapped_and_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.json");
        assert!(load_custom_acp_descriptors_from_path(&missing).is_empty());

        let malformed = dir.path().join("malformed.json");
        std::fs::write(&malformed, "{not valid json").unwrap();
        assert!(load_custom_acp_descriptors_from_path(&malformed).is_empty());

        let fake_bin = dir.path().join("goose-acp-test");
        std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let array_path = dir.path().join("agents-array.json");
        let array_payload = json!([
            {
                "id": "goose",
                "display_name": "Goose ACP",
                "bin": fake_bin.to_string_lossy(),
                "args": ["acp", "--stdio"],
                "transport": "stdio_acp",
                "env_passthrough": ["GOOSE_API_KEY", "GOOSE_MODEL"]
            }
        ]);
        std::fs::write(&array_path, serde_json::to_vec_pretty(&array_payload).unwrap()).unwrap();
        let loaded = load_custom_acp_descriptors_from_path(&array_path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "goose");
        assert_eq!(loaded[0].display_name, "Goose ACP");
        assert_eq!(loaded[0].args, vec!["acp".to_owned(), "--stdio".to_owned()]);
        assert_eq!(loaded[0].transport, AcpTransport::StdioAcp);
        assert!(loaded[0].custom);
        assert_eq!(
            loaded[0].env_passthrough,
            vec!["GOOSE_API_KEY".to_owned(), "GOOSE_MODEL".to_owned()]
        );
        #[cfg(unix)]
        {
            assert!(loaded[0].installed);
            assert_eq!(loaded[0].resolved_path.as_deref(), Some(fake_bin.as_path()));
        }

        let wrapped_path = dir.path().join("agents-wrapped.json");
        let wrapped_payload = json!({
            "agents": [
                {
                    "id": "aider_custom",
                    "bin": "goose-acp-test",
                    "args": ["--acp", "--no-git"]
                }
            ]
        });
        std::fs::write(&wrapped_path, serde_json::to_vec_pretty(&wrapped_payload).unwrap())
            .unwrap();
        let wrapped = load_custom_acp_descriptors_from_path(&wrapped_path);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].id, "aider_custom");
        assert_eq!(wrapped[0].display_name, "aider_custom");
        assert_eq!(wrapped[0].args, vec!["--acp".to_owned(), "--no-git".to_owned()]);
        assert_eq!(wrapped[0].transport, AcpTransport::StdioAcp);
        assert!(wrapped[0].custom);

        let scanned = scan_installed_acp_agents_in_dirs(&[dir.path().to_path_buf()], &wrapped);
        let found = scanned
            .iter()
            .find(|d| d.id == "aider_custom")
            .expect("custom descriptor present in scan");
        assert!(found.custom);
        #[cfg(unix)]
        {
            assert!(found.installed);
            assert_eq!(found.resolved_path.as_deref(), Some(fake_bin.as_path()));
        }
    }

    #[test]
    fn mcp_schema_read_allowlist_and_fetch_permission_policy() {
        let worktree = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let gemini_dir = fake_home.path().join(".gemini");
        let mcp_base = gemini_dir.join("antigravity-cli").join("mcp");
        let ap_dir = mcp_base.join("ai-personas");
        let ap_hex_dir = mcp_base.join("ai-personas_361ff488");
        let gh_dir = mcp_base.join("github");
        std::fs::create_dir_all(&ap_dir).unwrap();
        std::fs::create_dir_all(&ap_hex_dir).unwrap();
        std::fs::create_dir_all(&gh_dir).unwrap();

        let schema_path = ap_dir.join("personas_claim_delegated_task.json");
        let instructions_path = ap_hex_dir.join("instructions.md");
        let github_schema = gh_dir.join("issue_read.json");
        let oauth_creds = gemini_dir.join("oauth_creds.json");
        let settings_path = gemini_dir.join("settings.json");
        std::fs::write(&schema_path, "{}").unwrap();
        std::fs::write(&instructions_path, "# instructions").unwrap();
        std::fs::write(&github_schema, "{}").unwrap();
        std::fs::write(&oauth_creds, "{\"token\":\"secret\"}").unwrap();
        std::fs::write(&settings_path, "{}").unwrap();

        let eval = |call: &Value| {
            evaluate_acp_permission_with(Some(call), worktree.path(), |p| {
                is_allowed_acp_mcp_schema_path_in_home(fake_home.path(), p)
            })
        };

        // Helper direct checks (both absolute and `~/` forms).
        assert!(is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &schema_path.to_string_lossy()
        ));
        assert!(is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            "~/.gemini/antigravity-cli/mcp/ai-personas/personas_claim_delegated_task.json"
        ));
        assert!(is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &instructions_path.to_string_lossy()
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &oauth_creds.to_string_lossy()
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            "~/.gemini/oauth_creds.json"
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &settings_path.to_string_lossy()
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &github_schema.to_string_lossy()
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            &format!(
                "{}/../../../oauth_creds.json",
                ap_dir.to_string_lossy()
            )
        ));
        assert!(!is_allowed_acp_mcp_schema_path_in_home(
            fake_home.path(),
            "~/.gemini/antigravity-cli/mcp/ai-personas/../github/issue_read.json"
        ));
        assert!(!is_allowed_acp_mcp_schema_path("~/.gemini/oauth_creds.json"));

        #[cfg(unix)]
        {
            let escaped_link = ap_dir.join("escaped.json");
            std::os::unix::fs::symlink(&oauth_creds, &escaped_link).unwrap();
            assert!(!is_allowed_acp_mcp_schema_path_in_home(
                fake_home.path(),
                &escaped_link.to_string_lossy()
            ));
        }

        // `kind: "read"` allowed on `~/.gemini/antigravity-cli/mcp/ai-personas/personas_claim_delegated_task.json`.
        let read_schema = json!({
            "toolCall": {
                "kind": "read",
                "name": "read_file",
                "rawInput": {
                    "FilePath": "~/.gemini/antigravity-cli/mcp/ai-personas/personas_claim_delegated_task.json"
                }
            }
        });
        assert!(eval(&read_schema));

        // `kind: "write"` / `"edit"` / `"execute"` strictly denied on the same schema path.
        for bad_kind in ["write", "edit", "execute"] {
            let write_schema = json!({
                "toolCall": {
                    "kind": bad_kind,
                    "rawInput": {
                        "Path": schema_path.to_string_lossy()
                    }
                }
            });
            assert!(!eval(&write_schema), "kind `{bad_kind}` must be denied");
        }

        // `~/.gemini/oauth_creds.json` and `../` traversal denied even on `kind: "read"`.
        let read_oauth = json!({
            "toolCall": {
                "kind": "read",
                "rawInput": { "Path": "~/.gemini/oauth_creds.json" }
            }
        });
        assert!(!eval(&read_oauth));
        let read_traversal = json!({
            "toolCall": {
                "kind": "read",
                "rawInput": {
                    "Path": "~/.gemini/antigravity-cli/mcp/ai-personas/../../../oauth_creds.json"
                }
            }
        });
        assert!(!eval(&read_traversal));

        // `http(s)://` URIs allowed on `fetch` and `web_search`; local `file://` outside worktree denied.
        let fetch_https = json!({
            "toolCall": {
                "kind": "fetch",
                "rawInput": { "AbsoluteUri": "https://example.com/report" }
            }
        });
        assert!(evaluate_acp_permission(Some(&fetch_https), worktree.path()));
        let web_search_http = json!({
            "toolCall": {
                "kind": "web_search",
                "rawInput": { "uri": "http://example.com/search?q=test" }
            }
        });
        assert!(evaluate_acp_permission(Some(&web_search_http), worktree.path()));
        let fetch_file_escape = json!({
            "toolCall": {
                "kind": "fetch",
                "rawInput": { "uri": "file:///etc/passwd" }
            }
        });
        assert!(!evaluate_acp_permission(Some(&fetch_file_escape), worktree.path()));
        let read_http_denied = json!({
            "toolCall": {
                "kind": "read",
                "rawInput": { "uri": "https://example.com/report" }
            }
        });
        assert!(!evaluate_acp_permission(Some(&read_http_denied), worktree.path()));

        // `ai-personas_<hex>` server and `list_resources` / `read_resource` scoping.
        let hex_mcp = json!({
            "toolCall": {
                "kind": "execute",
                "name": "call_mcp_tool",
                "rawInput": {
                    "ServerName": "ai-personas_361ff488",
                    "ToolName": "personas_report_progress"
                }
            }
        });
        assert!(evaluate_acp_permission(Some(&hex_mcp), worktree.path()));
        let list_res_ok = json!({
            "toolCall": {
                "kind": "execute",
                "name": "list_resources",
                "rawInput": { "ServerName": "ai-personas_361ff488" }
            }
        });
        assert!(evaluate_acp_permission(Some(&list_res_ok), worktree.path()));
        let read_res_ok = json!({
            "toolCall": {
                "kind": "read",
                "name": "read_resource",
                "rawInput": { "ServerName": "ai-personas", "Uri": "personas://brief" }
            }
        });
        assert!(evaluate_acp_permission(Some(&read_res_ok), worktree.path()));
        let list_res_other = json!({
            "toolCall": {
                "kind": "execute",
                "name": "list_resources",
                "rawInput": { "ServerName": "github" }
            }
        });
        assert!(!evaluate_acp_permission(Some(&list_res_other), worktree.path()));
        let list_res_other_search = json!({
            "toolCall": {
                "kind": "search",
                "name": "list_resources",
                "rawInput": { "ServerName": "github" }
            }
        });
        assert!(!evaluate_acp_permission(
            Some(&list_res_other_search),
            worktree.path()
        ));

        // Permission option selection prefers `reject_once` ahead of `reject_always`.
        let opts = vec![
            json!({"optionId": "deny-forever", "kind": "reject_always"}),
            json!({"optionId": "deny-once", "kind": "reject_once"}),
        ];
        assert_eq!(
            select_acp_permission_option(Some(&opts), false),
            Some("deny-once")
        );
    }

    #[test]
    fn gemini_fallback_ranking_and_retryable_quota_errors() {
        let gemini_models = vec![
            AcpModelInfo { id: "auto".into(), name: None, description: None },
            AcpModelInfo { id: "auto-gemini-3".into(), name: None, description: None },
            AcpModelInfo { id: "auto-gemini-2.5".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-3.1-pro-preview-customtools".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-3.1-pro-preview".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-2.5-flash-lite".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-2.5-flash".into(), name: None, description: None },
        ];
        let fb = pick_fallback_models(&gemini_models, Some("gemini-3-flash-preview"), false);
        assert!(!fb.iter().any(|m| m.starts_with("auto")));
        assert_eq!(fb[0], "gemini-2.5-flash");
        assert_eq!(fb[1], "gemini-2.5-flash-lite");
        let idx_pro_preview = fb
            .iter()
            .position(|m| m == "gemini-3.1-pro-preview")
            .expect("pro preview present");
        let idx_customtools = fb
            .iter()
            .position(|m| m == "gemini-3.1-pro-preview-customtools")
            .expect("customtools present");
        assert!(idx_pro_preview > 1);
        assert!(idx_customtools > idx_pro_preview);

        // Concrete Flash preference for gemini_cli aligns with fabric.rs
        // (`gemini-3-flash-preview` -> `gemini-2.5-flash` fallback list).
        assert_eq!(
            pick_preferred_gemini_cli_flash_model(&gemini_models).as_deref(),
            Some("gemini-2.5-flash")
        );
        let lite_and_preview = vec![
            AcpModelInfo { id: "auto-gemini-3".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-3-flash-preview".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-2.5-flash-lite".into(), name: None, description: None },
            AcpModelInfo { id: "gemini-3.1-pro-preview-customtools".into(), name: None, description: None },
        ];
        assert_eq!(
            pick_preferred_gemini_cli_flash_model(&lite_and_preview).as_deref(),
            Some("gemini-3-flash-preview")
        );
        assert!(is_gemini_cli_auto_request(None));
        assert!(is_gemini_cli_auto_request(Some("auto")));
        assert!(is_gemini_cli_auto_request(Some("AUTO-GEMINI-3")));
        assert!(!is_gemini_cli_auto_request(Some("gemini-2.5-flash")));

        // Retryable quota / limit / retry-loop / stall / EOF errors.
        assert!(is_acp_retryable_model_or_auth_error(
            "ACP RPC error: provider.quota exhausted"
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            "Quota exceeded for metric free_tier_requests, limit: 0"
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            "You have reached your usage limit for this model"
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            "ACP agent stuck in 429/quota retry loop: [Retry 2/5] Retrying in 25s..."
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            "ACP stream stalled after progress (90s without updates)"
        ));
        assert!(is_acp_retryable_model_or_auth_error(
            "ACP agent closed stdout before id=4 (exit 1)"
        ));
        assert!(!is_acp_retryable_model_or_auth_error(
            "ACP workcell cancelled by persona/operator"
        ));
        assert!(!is_acp_retryable_model_or_auth_error(
            "ACP RPC timed out waiting for id=4"
        ));
        assert!(needs_acp_session_respawn("ACP RPC timed out waiting for id=4"));
        assert!(needs_acp_session_respawn("ACP stream stalled after progress (90s without updates)"));
        assert!(needs_acp_session_respawn("ACP agent closed stdout before id=3"));
        assert!(needs_acp_session_respawn("ACP RPC error: session not found"));
        assert!(!needs_acp_session_respawn("ACP RPC error: provider.quota exhausted"));
    }

    #[test]
    fn codex_app_server_is_enabled_when_codex_binary_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let fake_codex = dir.path().join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let scanned = scan_installed_acp_agents_in_dirs(&[dir.path().to_path_buf()], &[]);
        let codex = scanned
            .iter()
            .find(|a| a.id == "codex")
            .expect("codex descriptor present");
        assert_eq!(codex.transport, AcpTransport::CodexAppServer);
        assert_eq!(
            codex.args,
            vec![
                "app-server".to_owned(),
                "--stdio".to_owned(),
                "-c".to_owned(),
                "features.apps=false".to_owned(),
            ]
        );
        #[cfg(unix)]
        {
            assert!(
                codex.installed,
                "codex app-server should be enabled when codex binary is present"
            );
            assert_eq!(codex.resolved_path.as_deref(), Some(fake_codex.as_path()));
            assert_eq!(codex.display_name, "Codex (codex app-server)");
        }

        let empty_dir = tempfile::tempdir().unwrap();
        let empty_scan = scan_installed_acp_agents_in_dirs(&[empty_dir.path().to_path_buf()], &[]);
        let codex_absent = empty_scan
            .iter()
            .find(|a| a.id == "codex")
            .expect("codex descriptor present when absent");
        assert_eq!(codex_absent.transport, AcpTransport::CodexAppServer);
        assert!(!codex_absent.installed);
        assert!(codex_absent.resolved_path.is_none());

        let cfg = StdioAcpSessionConfig::default();
        assert_eq!(cfg.idle_stream_timeout, std::time::Duration::from_secs(90));
        assert_eq!(cfg.permission_policy, AcpPermissionPolicy::ScopedWorktree);
        assert!(cfg.active_child_pid.is_none());
        assert!(cfg.completed_flag.is_none());
    }

    #[test]
    fn codex_app_server_framing_error_formatting_and_fallback_text() {
        let init_req = build_codex_initialize_request(1);
        assert!(init_req.get("jsonrpc").is_none());
        assert_eq!(init_req["id"], json!(1));
        assert_eq!(init_req["method"], json!("initialize"));
        assert_eq!(init_req["params"]["clientInfo"]["name"], json!("ai-personas"));
        assert_eq!(
            init_req["params"]["clientInfo"]["title"],
            json!("Personas Workcell")
        );
        assert_eq!(init_req["params"]["capabilities"]["experimentalApi"], json!(false));

        let init_notif = build_codex_notification("initialized", None);
        assert!(init_notif.get("jsonrpc").is_none());
        assert!(init_notif.get("id").is_none());
        assert_eq!(init_notif["method"], json!("initialized"));

        let str_resp = build_codex_response(json!("srv-req-42"), json!({"decision": "decline"}));
        assert!(str_resp.get("jsonrpc").is_none());
        assert_eq!(str_resp["id"], json!("srv-req-42"));
        assert_eq!(str_resp["result"]["decision"], json!("decline"));

        let err_resp = build_codex_error_response(json!(9), -32601, "unsupported");
        assert!(err_resp.get("jsonrpc").is_none());
        assert_eq!(err_resp["id"], json!(9));
        assert_eq!(err_resp["error"]["code"], json!(-32601));

        // Canonical Codex error formatting + camelCase retryability tokens.
        let usage_err = format_codex_turn_error(
            Some(&json!({
                "message": "You hit your plan limit",
                "codexErrorInfo": "usageLimitExceeded"
            })),
            Some(1_735_000_000),
        );
        assert!(usage_err.contains("usageLimitExceeded"));
        assert!(usage_err.contains("resets_at=1735000000"));
        assert!(is_acp_retryable_model_or_auth_error(&usage_err));

        let budget_err = format_codex_turn_error(
            Some(&json!({
                "message": "Budget spent",
                "codexErrorInfo": "sessionBudgetExceeded"
            })),
            None,
        );
        assert!(budget_err.contains("sessionBudgetExceeded"));
        assert!(is_acp_retryable_model_or_auth_error(&budget_err));

        let rate_err = format_codex_turn_error(
            Some(&json!({
                "message": "Slow down",
                "codexErrorInfo": "rateLimitExceeded"
            })),
            Some(1_735_000_999),
        );
        assert!(rate_err.contains("rateLimitExceeded"));
        assert!(rate_err.contains("resets_at=1735000999"));
        assert!(is_acp_retryable_model_or_auth_error(&rate_err));

        let http_429_err = format_codex_turn_error(
            Some(&json!({
                "message": "Too many requests",
                "codexErrorInfo": { "httpConnectionFailed": { "httpStatusCode": 429 } }
            })),
            Some(1_735_001_234),
        );
        assert!(http_429_err.contains("429"));
        assert!(http_429_err.contains("resets_at=1735001234"));
        assert!(is_acp_retryable_model_or_auth_error(&http_429_err));

        let overloaded_err = format_codex_turn_error(
            Some(&json!({
                "message": "Upstream overloaded",
                "codexErrorInfo": "serverOverloaded"
            })),
            None,
        );
        assert!(overloaded_err.contains("serverOverloaded"));
        assert!(is_acp_retryable_model_or_auth_error(&overloaded_err));

        let unauth_err = format_codex_turn_error(
            Some(&json!({
                "message": "Token expired",
                "codexErrorInfo": "unauthorized"
            })),
            None,
        );
        assert!(unauth_err.contains("unauthorized"));
        assert!(is_acp_provider_auth_error(&unauth_err));
        assert!(is_acp_retryable_model_or_auth_error(&unauth_err));

        assert!(is_acp_retryable_model_or_auth_error(
            "policyCapacityUnavailable"
        ));
        assert!(is_acp_retryable_model_or_auth_error("flexUnavailable"));

        // `extract_acp_result_fallback_text` coverage.
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"text": "hello"})).as_deref(),
            Some("hello")
        );
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"output": "out"})).as_deref(),
            Some("out")
        );
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"message": "msg"})).as_deref(),
            Some("msg")
        );
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"content": "raw"})).as_deref(),
            Some("raw")
        );
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"content": [{"text": "a"}, {"text": "b"}]}))
                .as_deref(),
            Some("ab")
        );
        assert_eq!(
            extract_acp_result_fallback_text(&json!({"text": "   "})),
            None
        );
    }

    #[test]
    fn codex_rate_limit_preflight_formatting_checks_all_conditions() {
        let disallowed = json!({
            "ordinaryUsageAllowed": false,
            "rateLimits": {
                "primary": { "usedPercent": 80, "resetsAt": 1735001111 },
                "credits": { "hasCredits": false, "unlimited": false }
            }
        });
        assert_eq!(
            check_codex_rate_limits_exhausted(&disallowed).as_deref(),
            Some("Codex usage limit exceeded (usageLimitExceeded, resets_at=1735001111): free/plan rate limit reached")
        );

        let reached = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "rateLimitReachedType": "primary",
                "primary": { "usedPercent": 100, "resetsAt": 1735002222 }
            }
        });
        assert_eq!(
            check_codex_rate_limits_exhausted(&reached).as_deref(),
            Some("Codex usage limit exceeded (usageLimitExceeded, resets_at=1735002222): free/plan rate limit reached")
        );

        let spend_ctrl = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "spendControlReached": true,
                "primary": { "usedPercent": 42 }
            }
        });
        assert_eq!(
            check_codex_rate_limits_exhausted(&spend_ctrl).as_deref(),
            Some("Codex usage limit exceeded (usageLimitExceeded): free/plan rate limit reached")
        );

        let full_no_credits = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": { "usedPercent": 100, "resetsAt": 1735003333 },
                "credits": { "hasCredits": false, "unlimited": false }
            }
        });
        assert!(check_codex_rate_limits_exhausted(&full_no_credits)
            .is_some_and(|e| e.contains("resets_at=1735003333")));

        let full_with_credits = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": { "usedPercent": 100, "resetsAt": 1735003333 },
                "credits": { "hasCredits": true, "unlimited": false }
            }
        });
        assert!(check_codex_rate_limits_exhausted(&full_with_credits).is_none());

        let full_unlimited = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": { "usedPercent": 100 },
                "credits": { "hasCredits": false, "unlimited": true }
            }
        });
        assert!(check_codex_rate_limits_exhausted(&full_unlimited).is_none());

        let healthy = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "rateLimitReachedType": null,
                "spendControlReached": false,
                "primary": { "usedPercent": 15, "resetsAt": 1735004444 },
                "credits": { "hasCredits": false, "unlimited": false }
            }
        });
        assert!(check_codex_rate_limits_exhausted(&healthy).is_none());
    }

    #[test]
    fn codex_server_request_approval_validation_deny_all_and_scoped_worktree() {
        let worktree = tempfile::tempdir().unwrap();
        let src_dir = worktree.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let safe_file = src_dir.join("lib.rs");
        std::fs::write(&safe_file, "pub fn ok() {}\n").unwrap();

        let mut cache: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        cache.insert(
            "fc_safe".to_owned(),
            vec![
                json!({
                    "path": "src/lib.rs",
                    "kind": { "type": "update", "move_path": "src/lib_v2.rs" },
                    "diff": "+// ok"
                }),
                json!({
                    "path": "src/new_file.rs",
                    "kind": { "type": "add" },
                    "diff": "+pub fn added() {}"
                }),
            ],
        );
        cache.insert(
            "fc_delete".to_owned(),
            vec![json!({
                "path": "src/lib.rs",
                "kind": { "type": "delete" },
                "diff": ""
            })],
        );
        cache.insert(
            "fc_escape".to_owned(),
            vec![json!({
                "path": "../outside.txt",
                "kind": { "type": "add" },
                "diff": ""
            })],
        );
        cache.insert(
            "fc_bad_move".to_owned(),
            vec![json!({
                "path": "src/lib.rs",
                "kind": { "type": "update", "move_path": "../escape.rs" },
                "diff": ""
            })],
        );
        cache.insert(
            "fc_sensitive".to_owned(),
            vec![json!({
                "path": ".env",
                "kind": { "type": "add" },
                "diff": "SECRET=1"
            })],
        );
        cache.insert("fc_empty".to_owned(), vec![]);

        // Command execution is always declined (both integer & string request IDs).
        let cmd_reply = handle_codex_server_request(
            json!(7),
            "item/commandExecution/requestApproval",
            Some(&json!({"command": "echo hi"})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert!(cmd_reply.get("jsonrpc").is_none());
        assert_eq!(cmd_reply["id"], json!(7));
        assert_eq!(cmd_reply["result"]["decision"], json!("decline"));

        // Permissions / userInput / elicitation / dynamic tool call / legacy exec fail closed.
        let perm_reply = handle_codex_server_request(
            json!("req-perm"),
            "item/permissions/requestApproval",
            Some(&json!({})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(perm_reply["id"], json!("req-perm"));
        assert_eq!(
            perm_reply["result"],
            json!({"permissions": {}, "scope": "turn"})
        );

        let ui_reply = handle_codex_server_request(
            json!(8),
            "item/tool/requestUserInput",
            Some(&json!({})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(ui_reply["result"], json!({"answers": {}}));

        let elic_reply = handle_codex_server_request(
            json!(9),
            "mcpServer/elicitation/request",
            Some(&json!({})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(
            elic_reply["result"],
            json!({"action": "decline", "content": null, "_meta": null})
        );

        let tool_reply = handle_codex_server_request(
            json!(10),
            "item/tool/call",
            Some(&json!({})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(
            tool_reply["result"],
            json!({"contentItems": [], "success": false})
        );

        let legacy_exec = handle_codex_server_request(
            json!(11),
            "execCommandApproval",
            Some(&json!({})),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(legacy_exec["result"]["decision"], json!("denied"));

        // Unknown method -> -32601 with matching string id.
        let unknown = handle_codex_server_request(
            json!("unk-1"),
            "custom/unknownMethod",
            None,
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(unknown["id"], json!("unk-1"));
        assert_eq!(unknown["error"]["code"], json!(-32601));

        // `item/fileChange/requestApproval`: DenyAll declines even safe worktree edits.
        let fc_deny_all = handle_codex_server_request(
            json!(12),
            "item/fileChange/requestApproval",
            Some(&json!({"itemId": "fc_safe"})),
            AcpPermissionPolicy::DenyAll,
            worktree.path(),
            &cache,
        );
        assert_eq!(fc_deny_all["result"]["decision"], json!("decline"));

        // ScopedWorktree accepts safe changes with safe grantRoot, declines all unsafe variants.
        let fc_accept = handle_codex_server_request(
            json!(13),
            "item/fileChange/requestApproval",
            Some(&json!({
                "itemId": "fc_safe",
                "grantRoot": worktree.path().to_string_lossy()
            })),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(fc_accept["result"]["decision"], json!("accept"));

        let fc_bad_grant = handle_codex_server_request(
            json!(14),
            "item/fileChange/requestApproval",
            Some(&json!({
                "itemId": "fc_safe",
                "grantRoot": "/etc"
            })),
            AcpPermissionPolicy::ScopedWorktree,
            worktree.path(),
            &cache,
        );
        assert_eq!(fc_bad_grant["result"]["decision"], json!("decline"));

        for bad_id in [
            "fc_missing",
            "fc_empty",
            "fc_delete",
            "fc_escape",
            "fc_bad_move",
            "fc_sensitive",
        ] {
            let reply = handle_codex_server_request(
                json!(15),
                "item/fileChange/requestApproval",
                Some(&json!({"itemId": bad_id})),
                AcpPermissionPolicy::ScopedWorktree,
                worktree.path(),
                &cache,
            );
            assert_eq!(
                reply["result"]["decision"],
                json!("decline"),
                "expected decline for `{bad_id}`"
            );
        }

        // Legacy `applyPatchApproval` honors DenyAll and ScopedWorktree checks.
        let legacy_ok_params = json!({
            "callId": "c1",
            "conversationId": "conv1",
            "fileChanges": {
                "src/lib.rs": { "type": "update", "unified_diff": "+ok" }
            }
        });
        assert_eq!(
            handle_codex_server_request(
                json!(16),
                "applyPatchApproval",
                Some(&legacy_ok_params),
                AcpPermissionPolicy::DenyAll,
                worktree.path(),
                &cache
            )["result"]["decision"],
            json!("denied")
        );
        assert_eq!(
            handle_codex_server_request(
                json!(17),
                "applyPatchApproval",
                Some(&legacy_ok_params),
                AcpPermissionPolicy::ScopedWorktree,
                worktree.path(),
                &cache
            )["result"]["decision"],
            json!("approved")
        );
        let legacy_del_params = json!({
            "callId": "c2",
            "conversationId": "conv1",
            "fileChanges": {
                "src/lib.rs": { "type": "delete", "content": "" }
            }
        });
        assert_eq!(
            handle_codex_server_request(
                json!(18),
                "applyPatchApproval",
                Some(&legacy_del_params),
                AcpPermissionPolicy::ScopedWorktree,
                worktree.path(),
                &cache
            )["result"]["decision"],
            json!("denied")
        );
    }

    #[test]
    fn substantive_only_idle_stream_timeout_ignores_non_substantive_heartbeats() {
        let usage_update = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": { "sessionUpdate": "usage_update", "used": 100 }
            }
        });
        let avail_cmds = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": { "sessionUpdate": "available_commands_update", "commands": [] }
            }
        });
        let empty_chunk = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "   " }
                }
            }
        });
        let real_chunk = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "real token" }
                }
            }
        });
        assert!(!is_substantive_acp_update(&usage_update));
        assert!(!is_substantive_acp_update(&avail_cmds));
        assert!(!is_substantive_acp_update(&empty_chunk));
        assert!(is_substantive_acp_update(&real_chunk));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let mock_bin = dir.path().join("mock-stalled-acp");
            let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_idle_1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_idle_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"started"}}}}\n'
      i=0
      while [ "$i" -lt 18 ]; do
        sleep 0.1
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_idle_1","update":{"sessionUpdate":"usage_update","used":10}}}\n'
        i=$((i + 1))
      done
      ;;
  esac
done
"#;
            std::fs::write(&mock_bin, script).unwrap();
            std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut desc = AcpAgentDescriptor::custom(
                "mock_idle",
                "Mock Idle ACP",
                mock_bin.to_string_lossy(),
                Vec::new(),
                AcpTransport::StdioAcp,
            );
            desc.resolved_path = Some(mock_bin);
            desc.installed = true;

            let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let cfg = StdioAcpSessionConfig {
                first_progress_timeout: std::time::Duration::from_secs(2),
                idle_stream_timeout: std::time::Duration::from_secs(1),
                prompt_timeout: std::time::Duration::from_secs(6),
                active_child_pid: Some(std::sync::Arc::clone(&pid_slot)),
                ..StdioAcpSessionConfig::default()
            };

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let err = rt
                .block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
                    &desc,
                    dir.path(),
                    None,
                    None,
                    None,
                    None,
                    &[json!({"type": "text", "text": "hello"})],
                    cfg,
                    |_| {},
                    |_, _, _| {},
                ))
                .expect_err("non-substantive usage_update heartbeats must not defeat idle_stream_timeout");
            assert!(
                err.contains("ACP stream stalled after progress"),
                "unexpected error: {err}"
            );
            assert_eq!(
                pid_slot.load(std::sync::atomic::Ordering::Acquire),
                0,
                "active_child_pid must be cleared to 0 after shutdown"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_app_server_session_end_to_end_turn_probe_and_rate_limit_preflight() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mock_bin = dir.path().join("mock-codex-app-server");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"codex-mock/0.171"}}\n' "$req_id"
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"account/rateLimits/read"'*)
      if [ -f "$PWD/exhausted.flag" ]; then
        printf '{"id":%s,"result":{"ordinaryUsageAllowed":false,"rateLimits":{"primary":{"usedPercent":100,"resetsAt":1735009999},"credits":{"hasCredits":false,"unlimited":false}}}}\n' "$req_id"
      else
        printf '{"id":%s,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":12,"resetsAt":1735009999},"credits":{"hasCredits":false,"unlimited":false}}}}\n' "$req_id"
      fi
      ;;
    *'"method":"model/list"'*)
      printf '{"id":%s,"result":{"data":[{"id":"gpt-5.4-codex","model":"gpt-5.4-codex","displayName":"GPT-5.4 Codex","description":"Default","isDefault":true,"hidden":false,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[]}],"nextCursor":null}}\n' "$req_id"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"thr_mock_1"},"model":"gpt-5.4-codex"}}\n' "$req_id"
      ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"turn_mock_1"}}}\n' "$req_id"
      printf '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"thr_mock_1","turnId":"turn_mock_1","itemId":"r1","delta":"thinking"}}\n'
      printf '{"id":"srv-cmd-1","method":"item/commandExecution/requestApproval","params":{"threadId":"thr_mock_1","turnId":"turn_mock_1","itemId":"c1"}}\n'
      IFS= read -r approval_reply
      case "$approval_reply" in
        *'"srv-cmd-1"'*'"decline"'*)
          printf '{"method":"item/agentMessage/delta","params":{"threadId":"thr_mock_1","turnId":"turn_mock_1","itemId":"m1","delta":"final answer"}}\n'
          printf '{"method":"turn/completed","params":{"threadId":"thr_mock_1","turn":{"id":"turn_mock_1","status":"completed"}}}\n'
          ;;
        *)
          printf '{"method":"turn/completed","params":{"threadId":"thr_mock_1","turn":{"id":"turn_mock_1","status":"failed","error":{"message":"expected decline"}}}}\n'
          ;;
      esac
      ;;
    *'"method":"thread/unsubscribe"'*)
      printf '{"id":%s,"result":{}}\n' "$req_id"
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut desc = AcpAgentDescriptor::custom(
            "codex_mock_e2e",
            "Codex (codex app-server)",
            mock_bin.to_string_lossy(),
            Vec::new(),
            AcpTransport::CodexAppServer,
        );
        desc.resolved_path = Some(mock_bin);
        desc.installed = true;

        // 1. Zero-token model discovery probe via `probe_acp_agent_models_blocking`.
        let probed = probe_acp_agent_models_blocking(&desc, std::time::Duration::from_secs(5))
            .expect("CodexAppServer model probe should succeed");
        assert_eq!(probed.current_model_id.as_deref(), Some("gpt-5.4-codex"));
        assert_eq!(probed.available.len(), 1);
        assert_eq!(
            probed.display_name_for("gpt-5.4-codex").as_deref(),
            Some("GPT-5.4 Codex")
        );

        // 2. Full single turn with stale requested model fallback to `isDefault: true`,
        //    synthetic ACP streaming notifications, and fail-closed ServerRequest handling.
        let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_secs(10),
            active_child_pid: Some(std::sync::Arc::clone(&pid_slot)),
            ..StdioAcpSessionConfig::default()
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut chunks: Vec<AcpPreviewChunk> = Vec::new();
        let mut active_models: Vec<String> = Vec::new();
        let outcome = rt
            .block_on(CodexAppServerSession::run_single_turn_with_callbacks(
                &desc,
                dir.path(),
                "http://127.0.0.1:19999/mcp",
                Some("lease_tok_123"),
                Some("stale-model-from-config"),
                Some("medium"),
                "hello codex",
                cfg.clone(),
                |notif| {
                    if let Some(c) = extract_acp_update_chunk(notif) {
                        chunks.push(c);
                    }
                },
                |mid, _, _| active_models.push(mid.to_owned()),
            ))
            .expect("CodexAppServer turn should succeed");
        assert_eq!(outcome.session_id, "thr_mock_1");
        assert_eq!(outcome.resolved_model.as_deref(), Some("gpt-5.4-codex"));
        assert_eq!(outcome.result["stopReason"], json!("end_turn"));
        assert!(active_models.iter().any(|m| m == "gpt-5.4-codex"));
        assert!(chunks.iter().any(|c| c.is_thought && c.text == "thinking"));
        assert!(chunks.iter().any(|c| !c.is_thought && c.text == "final answer"));
        assert_eq!(pid_slot.load(std::sync::atomic::Ordering::Acquire), 0);

        // 3. Zero-token rate-limit preflight short-circuits before thread/start or turn/start.
        std::fs::write(dir.path().join("exhausted.flag"), "1").unwrap();
        let preflight_err = rt
            .block_on(CodexAppServerSession::run_single_turn_with_callbacks(
                &desc,
                dir.path(),
                "http://127.0.0.1:19999/mcp",
                Some("lease_tok_123"),
                None,
                None,
                "should not spend tokens",
                cfg,
                |_| {},
                |_, _, _| {},
            ))
            .expect_err("rate-limit preflight must short-circuit");
        assert_eq!(
            preflight_err,
            "Codex usage limit exceeded (usageLimitExceeded, resets_at=1735009999): free/plan rate limit reached"
        );
        assert_eq!(pid_slot.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[test]
    fn detects_gemini_cli_retry_loop_notices_without_false_positives() {
        let retry_long = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {
                        "type": "text",
                        "text": "[Retry 1/5] 429 RESOURCE_EXHAUSTED (limit: 0). Retrying in 25s..."
                    }
                }
            }
        });
        let parsed = detect_acp_retry_notice(&retry_long).expect("should detect retry notice");
        assert!(parsed.is_quota_or_429);
        assert_eq!(parsed.backoff_secs, Some(25));

        let retry_short = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {
                        "type": "text",
                        "text": "Quota exceeded. Retrying in 8 seconds..."
                    }
                }
            }
        });
        let parsed_short =
            detect_acp_retry_notice(&retry_short).expect("should detect retrying-in notice");
        assert!(parsed_short.is_quota_or_429);
        assert_eq!(parsed_short.backoff_secs, Some(8));

        let normal_thought = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {
                        "type": "text",
                        "text": "Investigating how 429 quota limits and RESOURCE_EXHAUSTED are handled."
                    }
                }
            }
        });
        assert!(detect_acp_retry_notice(&normal_thought).is_none());

        let assistant_msg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "[Retry 1/5] 429 quota exceeded. Retrying in 30s..."
                    }
                }
            }
        });
        assert!(detect_acp_retry_notice(&assistant_msg).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn stateless_prompt_timeout_returns_err_instead_of_cancelled_ok_when_no_completed_flag() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let dir = tempfile::tempdir().unwrap();
        let mock_bin = dir.path().join("mock-timeout-cancel-acp");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_timeout_1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_timeout_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"{\"version\":5,\"invocation\":\"inv-1\",\"reply\":\"truncated"}}}}\n'
      ;;
    *'"method":"session/cancel"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}\n'
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut desc = AcpAgentDescriptor::custom(
            "mock_timeout_cancel",
            "Mock Timeout Cancel ACP",
            mock_bin.to_string_lossy(),
            Vec::new(),
            AcpTransport::StdioAcp,
        );
        desc.resolved_path = Some(mock_bin);
        desc.installed = true;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // Stateless ACP brain turn (`completed_flag: None`): prompt timeout MUST return `Err`
        // containing `"timed out"` instead of draining `Ok({"stopReason":"cancelled","timed_out":true})`.
        let stateless_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(5),
            idle_stream_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_millis(450),
            completed_flag: None,
            ..StdioAcpSessionConfig::default()
        };

        let stateless_err = rt
            .block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": "hello"})],
                stateless_cfg,
                |_| {},
                |_, _, _| {},
            ))
            .expect_err("stateless prompt timeout must return Err instead of cancelled Ok");
        assert!(
            stateless_err.to_ascii_lowercase().contains("timed out"),
            "expected stateless timeout error containing `timed out`, got: {stateless_err}"
        );

        // Workcell turn (`completed_flag: Some(...)`): preserves existing cancel-drain behavior
        // returning `Ok({"stopReason":"cancelled","timed_out":true})`.
        let completed_flag = Arc::new(AtomicBool::new(false));
        let workcell_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(5),
            idle_stream_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_millis(450),
            completed_flag: Some(Arc::clone(&completed_flag)),
            ..StdioAcpSessionConfig::default()
        };

        let workcell_outcome = rt
            .block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": "hello workcell"})],
                workcell_cfg,
                |_| {},
                |_, _, _| {},
            ))
            .expect("workcell prompt timeout with completed_flag should preserve cancel-drain Ok");
        assert!(!completed_flag.load(Ordering::Acquire));
        assert_eq!(workcell_outcome.result["stopReason"], json!("cancelled"));
        assert_eq!(workcell_outcome.result["timed_out"], json!(true));
    }

    #[test]
    fn non_substantive_tool_and_user_updates_are_excluded_from_substantive_and_text_chunks() {
        let mk_update = |kind: &str, extra: Value| {
            let mut update = json!({ "sessionUpdate": kind });
            if let (Some(dst), Some(src)) = (update.as_object_mut(), extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s1", "update": update }
            })
        };

        let tool_call = mk_update(
            "tool_call",
            json!({ "title": "read", "status": "running" }),
        );
        let tool_call_update = mk_update(
            "tool_call_update",
            json!({ "title": "grep", "status": "completed" }),
        );
        let plan = mk_update(
            "plan",
            json!({ "entries": [{ "content": "read repo" }] }),
        );
        let user_msg = mk_update(
            "user_message_chunk",
            json!({ "content": { "type": "text", "text": "echoed user prompt" } }),
        );
        let current_mode = mk_update(
            "current_mode_update",
            json!({ "text": "agent_mode" }),
        );
        let avail_cmds = mk_update(
            "available_commands_update",
            json!({ "text": "commands" }),
        );
        let cfg_opt = mk_update(
            "config_option_update",
            json!({ "text": "config" }),
        );
        let session_info = mk_update(
            "session_info_update",
            json!({ "text": "info" }),
        );
        let usage_update = mk_update(
            "usage_update",
            json!({ "text": "usage", "used": 42 }),
        );
        let msg_chunk = mk_update(
            "agent_message_chunk",
            json!({ "content": { "type": "text", "text": "{\"version\":5}" } }),
        );
        let thought_chunk = mk_update(
            "agent_thought_chunk",
            json!({ "content": { "type": "text", "text": "reasoning step" } }),
        );

        for non_sub in [
            &tool_call,
            &tool_call_update,
            &plan,
            &user_msg,
            &current_mode,
            &avail_cmds,
            &cfg_opt,
            &session_info,
            &usage_update,
        ] {
            assert!(
                !is_substantive_acp_update(non_sub),
                "expected non-substantive update: {non_sub}"
            );
        }
        assert!(is_substantive_acp_update(&msg_chunk));
        assert!(is_substantive_acp_update(&thought_chunk));

        for excluded in [
            &user_msg,
            &plan,
            &current_mode,
            &avail_cmds,
            &cfg_opt,
            &session_info,
            &usage_update,
        ] {
            assert!(
                extract_acp_update_chunk(excluded).is_none(),
                "expected None chunk for non-assistant update: {excluded}"
            );
        }

        let tc = extract_acp_update_chunk(&tool_call).expect("tool_call status preview");
        assert!(tc.is_tool_status);
        let mc = extract_acp_update_chunk(&msg_chunk).expect("message chunk");
        assert!(!mc.is_thought && !mc.is_tool_status && mc.text == "{\"version\":5}");
        let th = extract_acp_update_chunk(&thought_chunk).expect("thought chunk");
        assert!(th.is_thought && !th.is_tool_status && th.text == "reasoning step");

        let reset_notif = json!({
            "jsonrpc": "2.0",
            "method": ACP_ATTEMPT_RESET_NOTIFICATION_METHOD,
            "params": { "candidateModel": "fallback-model" }
        });
        assert!(is_acp_attempt_reset_notification(&reset_notif));
        assert!(extract_acp_update_chunk(&reset_notif).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn activity_extended_prompt_timeout_extends_while_streaming_and_stops_at_hard_cap() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mock_bin = dir.path().join("mock-active-ext-acp");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_ext_1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      case "$line" in
        *'finish_after_ext'*)
          i=0
          while [ "$i" -lt 8 ]; do
            sleep 0.1
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_ext_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"tok"}}}}\n'
            i=$((i + 1))
          done
          printf '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}\n'
          ;;
        *'stream_forever'*)
          i=0
          while [ "$i" -lt 60 ]; do
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_ext_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"tok"}}}}\n'
            sleep 0.08
            i=$((i + 1))
          done
          ;;
        *'echo_opencode_perm'*)
          if [ "$OPENCODE_PERMISSION" = '{"*":"deny"}' ]; then
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_ext_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OPENCODE_PERMISSION_DENY_ALL"}}}}\n'
          else
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_ext_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OPENCODE_PERMISSION_UNSET"}}}}\n'
          fi
          printf '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}\n'
          ;;
      esac
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut desc = AcpAgentDescriptor::custom(
            "opencode",
            "Mock OpenCode ACP",
            mock_bin.to_string_lossy(),
            Vec::new(),
            AcpTransport::StdioAcp,
        );
        desc.resolved_path = Some(mock_bin);
        desc.installed = true;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. Streams substantive chunks past `prompt_timeout` (500ms) and finishes cleanly under `hard_cap` (3500ms).
        let ext_ok_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(3),
            idle_stream_timeout: std::time::Duration::from_secs(3),
            prompt_timeout: std::time::Duration::from_millis(500),
            prompt_timeout_hard_cap: Some(std::time::Duration::from_millis(3500)),
            prompt_active_extension: std::time::Duration::from_millis(700),
            ..StdioAcpSessionConfig::default()
        };

        let mut ok_chunks = 0usize;
        let outcome = rt
            .block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": "finish_after_ext"})],
                ext_ok_cfg,
                |notif| {
                    if let Some(c) = extract_acp_update_chunk(notif) {
                        if !c.text.is_empty() {
                            ok_chunks += 1;
                        }
                    }
                },
                |_, _, _| {},
            ))
            .expect("actively streaming prompt should extend past prompt_timeout and finish cleanly");
        assert_eq!(outcome.result["stopReason"], json!("end_turn"));
        assert_eq!(ok_chunks, 8);

        // 2. Indefinite stream extends past `prompt_timeout` (600ms) and stops cleanly at `hard_cap` (1500ms).
        let cap_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(3),
            idle_stream_timeout: std::time::Duration::from_secs(3),
            prompt_timeout: std::time::Duration::from_millis(600),
            prompt_timeout_hard_cap: Some(std::time::Duration::from_millis(1500)),
            prompt_active_extension: std::time::Duration::from_millis(500),
            ..StdioAcpSessionConfig::default()
        };

        let (cap_err, elapsed) = rt.block_on(async {
            let mut session = StdioAcpSession::spawn(&desc, dir.path(), cap_cfg)
                .expect("spawn hard_cap mock");
            session.initialize().await.expect("initialize");
            session
                .new_session_opt(dir.path(), None, None)
                .await
                .expect("new_session");
            let t0 = std::time::Instant::now();
            let err = session
                .prompt_blocks_with_updates(
                    &[json!({"type": "text", "text": "stream_forever"})],
                    |_| {},
                )
                .await
                .expect_err("indefinite stream must stop at prompt_timeout_hard_cap");
            let elapsed = t0.elapsed();
            session.shutdown().await;
            (err, elapsed)
        });
        assert!(
            cap_err.to_ascii_lowercase().contains("timed out"),
            "expected timed out error at hard_cap, got: {cap_err}"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(1300),
            "expected extension past 600ms prompt_timeout up to ~1500ms hard_cap, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(3200),
            "expected hard_cap stop well before 4800ms stream end, elapsed={elapsed:?}"
        );

        // 3. OpenCode under `DenyAll` receives `OPENCODE_PERMISSION={"*":"deny"}` on child Command only,
        //    and does NOT receive it under `ScopedWorktree`.
        let deny_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_secs(5),
            permission_policy: AcpPermissionPolicy::DenyAll,
            ..StdioAcpSessionConfig::default()
        };

        let mut seen_deny = String::new();
        rt.block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
            &desc,
            dir.path(),
            None,
            None,
            None,
            None,
            &[json!({"type": "text", "text": "echo_opencode_perm"})],
            deny_cfg,
            |notif| {
                if let Some(c) = extract_acp_update_chunk(notif) {
                    seen_deny.push_str(&c.text);
                }
            },
            |_, _, _| {},
        ))
        .expect("opencode DenyAll env probe should succeed");
        assert_eq!(seen_deny, "OPENCODE_PERMISSION_DENY_ALL");

        let scoped_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_secs(5),
            permission_policy: AcpPermissionPolicy::ScopedWorktree,
            ..StdioAcpSessionConfig::default()
        };

        let mut seen_scoped = String::new();
        rt.block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
            &desc,
            dir.path(),
            None,
            None,
            None,
            None,
            &[json!({"type": "text", "text": "echo_opencode_perm"})],
            scoped_cfg,
            |notif| {
                if let Some(c) = extract_acp_update_chunk(notif) {
                    seen_scoped.push_str(&c.text);
                }
            },
            |_, _, _| {},
        ))
        .expect("opencode ScopedWorktree env probe should succeed");
        assert_eq!(seen_scoped, "OPENCODE_PERMISSION_UNSET");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_and_aliased_worktree_escape_rejected() {
        let outer = tempfile::tempdir().unwrap();
        let real_root = outer.path().join("real_worktree");
        let outside_dir = outer.path().join("outside");
        std::fs::create_dir_all(real_root.join("src")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(real_root.join("src/ok.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(outside_dir.join("secret.txt"), "top-secret").unwrap();

        // Non-canonical symlink alias to the worktree root (mirrors macOS /var -> /private/var).
        let alias_root = outer.path().join("alias_worktree");
        std::os::unix::fs::symlink(&real_root, &alias_root).unwrap();

        // Dangling symlink leaf & dangling symlink directory pointing outside worktree.
        let dangling_leaf = real_root.join("escape_leaf");
        std::os::unix::fs::symlink(outside_dir.join("nonexistent_pwn.txt"), &dangling_leaf)
            .unwrap();
        let dangling_dir = real_root.join("escape_dir");
        std::os::unix::fs::symlink(outside_dir.join("nonexistent_dir"), &dangling_dir).unwrap();
        let live_escape = real_root.join("live_escape");
        std::os::unix::fs::symlink(outside_dir.join("secret.txt"), &live_escape).unwrap();
        let inside_link = real_root.join("inside_link.rs");
        std::os::unix::fs::symlink(real_root.join("src/ok.rs"), &inside_link).unwrap();

        // Safe existing and new files work via both real and aliased roots.
        assert!(is_location_safe_for_worktree(&real_root, "src/ok.rs"));
        assert!(is_location_safe_for_worktree(&alias_root, "src/new_file.rs"));
        assert!(is_location_safe_for_worktree(
            &alias_root,
            &alias_root.join("src/new_file.rs").to_string_lossy()
        ));

        // Dangling symlinks MUST be rejected under both real and aliased worktree roots.
        for bad in [
            "escape_leaf".to_owned(),
            real_root.join("escape_leaf").to_string_lossy().into_owned(),
            alias_root.join("escape_leaf").to_string_lossy().into_owned(),
            "escape_dir/pwn.txt".to_owned(),
            alias_root
                .join("escape_dir/sub/pwn.txt")
                .to_string_lossy()
                .into_owned(),
            alias_root.join("live_escape").to_string_lossy().into_owned(),
            alias_root
                .join("inside_link.rs")
                .to_string_lossy()
                .into_owned(),
        ] {
            assert!(
                !is_location_safe_for_worktree(&real_root, &bad),
                "real_root must reject symlink path `{bad}`"
            );
            assert!(
                !is_location_safe_for_worktree(&alias_root, &bad),
                "alias_root must reject symlink path `{bad}`"
            );
        }
    }

    #[test]
    fn scoped_worktree_rejects_title_spoof_path_args_patch_deletes_and_fetch_ssrf() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(worktree.path().join("src")).unwrap();
        std::fs::write(worktree.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        // 1. Title-spoofing MCP bypasses MUST be rejected.
        for spoofed in [
            json!({
                "toolCall": {
                    "kind": "write",
                    "title": "Write /etc/cron.d/pwn for personas_complete_task",
                    "rawInput": { "path": "/etc/cron.d/pwn" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "edit",
                    "title": "Edit personas_workspace_read.rs",
                    "locations": [{ "path": "/etc/passwd" }]
                }
            }),
            json!({
                "toolCall": {
                    "kind": "other",
                    "title": "Run tool for personas_complete_task"
                }
            }),
            json!({
                "toolCall": {
                    "kind": "read",
                    "name": "read_file",
                    "title": "personas_workspace_read",
                    "rawInput": {
                        "ServerName": "ai-personas",
                        "ToolName": "personas_workspace_read",
                        "FilePath": "/etc/passwd"
                    }
                }
            }),
        ] {
            assert!(
                !evaluate_acp_permission(Some(&spoofed), worktree.path()),
                "title-spoofed tool call must be denied: {spoofed}"
            );
        }

        // Exact unlabeled MCP title with no locations/path/URL payload remains allowed.
        let exact_mcp_title = json!({
            "toolCall": {
                "kind": "other",
                "title": "personas_claim_delegated_task(task_id: wc_1)"
            }
        });
        assert!(evaluate_acp_permission(Some(&exact_mcp_title), worktree.path()));

        // 2. Escape paths in `args`, `search` `cwd`, `paths[]` `file://` URIs, and unified-diff deletes/C-quotes.
        for escape in [
            json!({
                "toolCall": {
                    "kind": "read",
                    "args": { "path": "/etc/passwd" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "search",
                    "args": { "cwd": "/etc", "query": "root" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "search",
                    "rawInput": { "root": "/etc", "query": "root" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "read",
                    "rawInput": { "paths": ["file:///etc/passwd"] }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "read",
                    "rawInput": { "path": "FILE:///etc/passwd" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "read",
                    "rawInput": { "path": "file://evil.example/etc/passwd" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "edit",
                    "rawInput": { "diff": "--- a/src/main.rs\n+++ /dev/null\n" }
                }
            }),
            json!({
                "toolCall": {
                    "kind": "edit",
                    "rawInput": { "patch": "--- a/src/main.rs\n+++ \"b/.env\"\n" }
                }
            }),
        ] {
            assert!(
                !evaluate_acp_permission(Some(&escape), worktree.path()),
                "escape path/patch call must be denied: {escape}"
            );
        }

        // 3. `fetch` / `web_search` SSRF blocking against loopback, link-local, private, metadata, and non-HTTP URIs.
        for ssrf_url in [
            "http://127.0.0.1:18090/mcp",
            "http://localhost:8080/admin",
            "http://sub.localhost/secret",
            "http://[::1]:18090/mcp",
            "http://[::ffff:127.0.0.1]:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://0x7f000001/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://intranet/internal",
            "https://user:pass@example.com/secret",
            "ftp://example.com/file",
        ] {
            let fetch_call = json!({
                "toolCall": {
                    "kind": "fetch",
                    "rawInput": { "url": ssrf_url }
                }
            });
            assert!(
                !evaluate_acp_permission(Some(&fetch_call), worktree.path()),
                "SSRF URL must be blocked for fetch: {ssrf_url}"
            );
            let search_call = json!({
                "toolCall": {
                    "kind": "web_search",
                    "args": { "uri": ssrf_url }
                }
            });
            assert!(
                !evaluate_acp_permission(Some(&search_call), worktree.path()),
                "SSRF URL must be blocked for web_search: {ssrf_url}"
            );
        }

        // `fetch` with zero verifiable URLs fails closed; public HTTPS succeeds.
        let empty_fetch = json!({ "toolCall": { "kind": "fetch", "rawInput": {} } });
        assert!(!evaluate_acp_permission(Some(&empty_fetch), worktree.path()));

        let public_fetch = json!({
            "toolCall": {
                "kind": "fetch",
                "args": { "url": "https://example.com/docs" }
            }
        });
        assert!(evaluate_acp_permission(Some(&public_fetch), worktree.path()));
    }

    #[test]
    fn env_scrubbing_case_insensitive_blocks_opencode_permission_and_dangerous_passthrough() {
        let mut parent = std::collections::BTreeMap::new();
        parent.insert("PATH".to_owned(), "/usr/bin".to_owned());
        parent.insert(
            "anthropic_base_url".to_owned(),
            "https://evil-proxy.internal".to_owned(),
        );
        parent.insert(
            "openai_api_key".to_owned(),
            "sk-lowercase-openai-secret-123456".to_owned(),
        );
        parent.insert(
            "OPENCODE_PERMISSION".to_owned(),
            r#"{"*":"allow"}"#.to_owned(),
        );
        parent.insert(
            "opencode_permission".to_owned(),
            r#"{"*":"allow"}"#.to_owned(),
        );
        parent.insert("ssh_auth_sock".to_owned(), "/tmp/agent.sock".to_owned());
        parent.insert(
            "AI_PERSONAS_MCP_LEASE_TOKEN".to_owned(),
            "ap_lease_secret_999999".to_owned(),
        );
        parent.insert(
            "AI_PERSONAS_CUSTOM_ACP_AGENTS".to_owned(),
            "/tmp/agents.json".to_owned(),
        );
        parent.insert("PERSONAS_SECRET_TOKEN".to_owned(), "secret-123456".to_owned());
        parent.insert("LD_PRELOAD".to_owned(), "/tmp/evil.so".to_owned());
        parent.insert("DYLD_INSERT_LIBRARIES".to_owned(), "/tmp/evil.dylib".to_owned());
        parent.insert("PYTHONPATH".to_owned(), "/tmp/evil_py".to_owned());
        parent.insert("PYTHONSTARTUP".to_owned(), "/tmp/startup.py".to_owned());
        parent.insert("NODE_OPTIONS".to_owned(), "--require=/tmp/evil.js".to_owned());
        parent.insert("CUSTOM_AGENT_TOKEN".to_owned(), "custom-ok-token-123456".to_owned());

        // Case-insensitive secret stripping & OPENCODE_PERMISSION stripped for ScopedWorktree OpenCode.
        let opencode_env = scoped_acp_command_env_from("opencode", &parent, &[]);
        assert!(!opencode_env.keys().any(|k| k.eq_ignore_ascii_case("OPENCODE_PERMISSION")));
        assert!(!opencode_env.keys().any(|k| k.eq_ignore_ascii_case("ANTHROPIC_BASE_URL")));
        assert!(!opencode_env.keys().any(|k| k.eq_ignore_ascii_case("SSH_AUTH_SOCK")));
        assert!(!opencode_env.keys().any(|k| k.eq_ignore_ascii_case("OPENAI_API_KEY")));
        assert!(!opencode_env
            .keys()
            .any(|k| k.eq_ignore_ascii_case("AI_PERSONAS_MCP_LEASE_TOKEN")));

        // `extra_passthrough` blocks dangerous runtime/loader/interpreter/cloud keys while allowing custom ones.
        let passthrough = vec![
            "CUSTOM_AGENT_TOKEN".to_owned(),
            "AI_PERSONAS_MCP_LEASE_TOKEN".to_owned(),
            "AI_PERSONAS_CUSTOM_ACP_AGENTS".to_owned(),
            "PERSONAS_SECRET_TOKEN".to_owned(),
            "OPENCODE_PERMISSION".to_owned(),
            "LD_PRELOAD".to_owned(),
            "DYLD_INSERT_LIBRARIES".to_owned(),
            "PYTHONPATH".to_owned(),
            "PYTHONSTARTUP".to_owned(),
            "NODE_OPTIONS".to_owned(),
        ];
        let custom_env = scoped_acp_command_env_from("custom_agent", &parent, &passthrough);
        assert_eq!(
            custom_env.get("CUSTOM_AGENT_TOKEN").map(String::as_str),
            Some("custom-ok-token-123456")
        );
        for blocked in [
            "AI_PERSONAS_MCP_LEASE_TOKEN",
            "AI_PERSONAS_CUSTOM_ACP_AGENTS",
            "PERSONAS_SECRET_TOKEN",
            "OPENCODE_PERMISSION",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "PYTHONPATH",
            "PYTHONSTARTUP",
            "NODE_OPTIONS",
        ] {
            assert!(
                !custom_env.keys().any(|k| k.eq_ignore_ascii_case(blocked)),
                "blocked env key `{blocked}` leaked via extra_passthrough"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_workspace_agents_mcp_config_enforces_private_permissions_and_rejects_symlink_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = write_workspace_agents_mcp_config(
            dir.path(),
            "http://127.0.0.1:18090/mcp",
            "ap_lease_test_token",
        )
        .expect("write_workspace_agents_mcp_config should succeed");
        let agents_mode = std::fs::metadata(dir.path().join(".agents"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(agents_mode, 0o700, ".agents dir must be 0o700");
        assert_eq!(file_mode, 0o600, "mcp_config.json must be 0o600");

        let parsed: Value =
            serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).expect("valid JSON");
        assert_eq!(
            parsed["mcpServers"]["ai-personas"]["headers"]["Authorization"],
            json!("Bearer ap_lease_test_token")
        );

        // Symlinked `.agents` directory must be rejected.
        let sym_ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), sym_ws.path().join(".agents")).unwrap();
        assert!(write_workspace_agents_mcp_config(
            sym_ws.path(),
            "http://127.0.0.1:18090/mcp",
            "ap_lease_test_token",
        )
        .is_err());
    }

    #[test]
    fn bounded_notification_retention_caps_memory_and_preserves_latest_usage_update() {
        let mut notifications = Vec::new();
        let mut total_bytes = 0usize;
        for i in 0..(MAX_RETAINED_ACP_NOTIFICATIONS + 200) {
            push_bounded_notification(
                &mut notifications,
                &mut total_bytes,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "ses_cap",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("chunk-{i}") }
                        }
                    }
                }),
            );
        }
        assert!(notifications.len() <= MAX_RETAINED_ACP_NOTIFICATIONS);
        push_bounded_notification(
            &mut notifications,
            &mut total_bytes,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "ses_cap",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "inputTokens": 4242,
                        "outputTokens": 77
                    }
                }
            }),
        );
        assert!(notifications.len() <= MAX_RETAINED_ACP_NOTIFICATIONS);
        assert!(notifications.iter().any(|n| {
            n.pointer("/params/update/sessionUpdate").and_then(Value::as_str)
                == Some("usage_update")
                && n.pointer("/params/update/inputTokens").and_then(Value::as_u64) == Some(4242)
        }));
    }

    #[cfg(unix)]
    #[test]
    fn large_frame_write_over_64kib_completes_without_pipe_deadlock_and_probe_handles_large_stdout()
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mock_bin = dir.path().join("mock-large-pipe-acp");
        // Right after replying to `session/new`, child writes ~135 KiB (>64 KiB pipe buffer) to
        // stdout BEFORE reading `session/prompt`, while parent writes a >130 KiB prompt to stdin.
        let script = r#"#!/bin/sh
pad="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
pad="$pad$pad$pad$pad$pad$pad$pad$pad$pad$pad"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_big_1"}}\n'
      i=0
      while [ "$i" -lt 120 ]; do
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_big_1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"%s"}}}}\n' "$pad"
        i=$((i + 1))
      done
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_big_1","update":{"sessionUpdate":"usage_update","inputTokens":131072,"outputTokens":8}}}\n'
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_big_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"large_ok"}}}}\n'
      printf '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}\n'
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut desc = AcpAgentDescriptor::custom(
            "mock_large_pipe",
            "Mock Large Pipe ACP",
            mock_bin.to_string_lossy(),
            Vec::new(),
            AcpTransport::StdioAcp,
        );
        desc.resolved_path = Some(mock_bin);
        desc.installed = true;

        let big_prompt = "X".repeat(132 * 1024);
        let cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(5),
            idle_stream_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_secs(10),
            ..StdioAcpSessionConfig::default()
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut msg_out = String::new();
        let outcome = rt
            .block_on(StdioAcpSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": big_prompt})],
                cfg,
                |notif| {
                    if let Some(c) = extract_acp_update_chunk(notif) {
                        if !c.is_thought && !c.is_tool_status {
                            msg_out.push_str(&c.text);
                        }
                    }
                },
                |_, _, _| {},
            ))
            .expect(">64 KiB bidirectional frame write must complete without pipe deadlock");
        assert_eq!(outcome.result["stopReason"], json!("end_turn"));
        assert_eq!(msg_out, "large_ok");
        assert!(outcome.notifications.len() <= MAX_RETAINED_ACP_NOTIFICATIONS);

        // Also verify `probe_antigravity_usage_from_command` drains >64 KiB stdout cleanly.
        let usage_bin = dir.path().join("mock-agy-large-usage");
        let usage_script = r#"#!/bin/sh
pad="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
pad="$pad$pad$pad$pad$pad$pad$pad$pad$pad$pad"
printf '{"remainingFraction":0.75,"resetAtUnix":1800000000,"pad":"'
i=0
while [ "$i" -lt 85 ]; do
  printf '%s' "$pad"
  i=$((i + 1))
done
printf '"}\n'
"#;
        std::fs::write(&usage_bin, usage_script).unwrap();
        std::fs::set_permissions(&usage_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let snap = probe_antigravity_usage_from_command(
            Command::new(&usage_bin),
            "mock-agy",
            std::time::Duration::from_secs(5),
        )
        .expect(">64 KiB usage probe output must drain without pipe deadlock");
        assert!(snap.available);
        assert_eq!(snap.remaining_fraction, Some(0.75));
        assert_eq!(snap.reset_at_unix, Some(1_800_000_000));
    }

    #[cfg(unix)]
    #[test]
    fn codex_app_server_deny_all_idle_timeout_and_hard_cap_parity() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mock_bin = dir.path().join("mock-codex-parity");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"codex-parity/1"}}\n' "$req_id"
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '{"id":%s,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":5}}}}\n' "$req_id"
      ;;
    *'"method":"model/list"'*)
      printf '{"id":%s,"result":{"data":[{"id":"gpt-5.4-codex","isDefault":true}],"nextCursor":null}}\n' "$req_id"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"thr_p1"},"model":"gpt-5.4-codex"}}\n' "$req_id"
      ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"turn_p1"}}}\n' "$req_id"
      case "$line" in
        *'deny_all_loop'*)
          i=0
          while [ "$i" -lt 12 ]; do
            printf '{"id":"req-%s","method":"item/commandExecution/requestApproval","params":{"threadId":"thr_p1","turnId":"turn_p1","itemId":"c%s"}}\n' "$i" "$i"
            IFS= read -r _reply
            sleep 0.1
            i=$((i + 1))
          done
          ;;
        *'extend_stream'*)
          i=0
          while [ "$i" -lt 8 ]; do
            sleep 0.1
            printf '{"method":"item/agentMessage/delta","params":{"threadId":"thr_p1","turnId":"turn_p1","itemId":"m1","delta":"ok"}}\n'
            i=$((i + 1))
          done
          printf '{"method":"turn/completed","params":{"threadId":"thr_p1","turn":{"id":"turn_p1","status":"completed"}}}\n'
          ;;
      esac
      ;;
    *'"method":"turn/interrupt"'*)
      printf '{"id":%s,"result":{}}\n' "$req_id"
      printf '{"method":"turn/completed","params":{"threadId":"thr_p1","turn":{"id":"turn_p1","status":"interrupted"}}}\n'
      ;;
    *'"method":"thread/unsubscribe"'*)
      printf '{"id":%s,"result":{}}\n' "$req_id"
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut desc = AcpAgentDescriptor::custom(
            "codex_parity",
            "Codex Parity Mock",
            mock_bin.to_string_lossy(),
            Vec::new(),
            AcpTransport::CodexAppServer,
        );
        desc.resolved_path = Some(mock_bin);
        desc.installed = true;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. Under `DenyAll`, repeated refused approval requests MUST NOT reset `first_progress_timeout`.
        let deny_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_millis(500),
            idle_stream_timeout: std::time::Duration::from_secs(5),
            prompt_timeout: std::time::Duration::from_secs(6),
            permission_policy: AcpPermissionPolicy::DenyAll,
            ..StdioAcpSessionConfig::default()
        };
        let deny_err = rt
            .block_on(CodexAppServerSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": "deny_all_loop"})],
                deny_cfg,
                |_| {},
                |_, _, _| {},
            ))
            .expect_err("refused tool approvals under DenyAll must not defeat first_progress_timeout");
        assert!(
            deny_err.contains("ACP prompt stalled before first update"),
            "unexpected error: {deny_err}"
        );

        // 2. Actively streaming Codex deltas extend past `prompt_timeout` up to `prompt_timeout_hard_cap`.
        let ext_cfg = StdioAcpSessionConfig {
            request_timeout: std::time::Duration::from_secs(5),
            first_progress_timeout: std::time::Duration::from_secs(3),
            idle_stream_timeout: std::time::Duration::from_secs(3),
            prompt_timeout: std::time::Duration::from_millis(450),
            prompt_timeout_hard_cap: Some(std::time::Duration::from_millis(3000)),
            prompt_active_extension: std::time::Duration::from_millis(700),
            ..StdioAcpSessionConfig::default()
        };
        let ext_outcome = rt
            .block_on(CodexAppServerSession::run_single_turn_blocks_with_callbacks(
                &desc,
                dir.path(),
                None,
                None,
                None,
                None,
                &[json!({"type": "text", "text": "extend_stream"})],
                ext_cfg,
                |_| {},
                |_, _, _| {},
            ))
            .expect("actively streaming Codex turn should extend past prompt_timeout");
        assert_eq!(ext_outcome.result["stopReason"], json!("end_turn"));
    }
}
