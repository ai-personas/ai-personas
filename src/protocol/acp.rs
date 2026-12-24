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
        .envs(crate::host_command::command_environment())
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

fn scoped_acp_command_env_from_base(
    agent_id: &str,
    mut base_env: std::collections::BTreeMap<String, String>,
    extra_passthrough: &[String],
    parent_lookup: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    for &key in ALL_SCOPED_ACP_BYOK_KEYS {
        base_env.remove(key);
    }
    for &key in builtin_acp_byok_env_keys(agent_id) {
        if let Some(val) = parent_lookup(key) {
            if !val.trim().is_empty() {
                base_env.insert(key.to_owned(), val);
            }
        }
    }
    for raw_key in extra_passthrough {
        let key = raw_key.trim();
        if key.is_empty()
            || key.contains('\0')
            || key.contains('=')
            || key.eq_ignore_ascii_case("SSH_AUTH_SOCK")
            || key.eq_ignore_ascii_case("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
        {
            continue;
        }
        if let Some(val) = parent_lookup(key) {
            if !val.trim().is_empty() {
                base_env.insert(key.to_owned(), val);
            }
        }
    }
    base_env.remove("SSH_AUTH_SOCK");
    base_env.remove("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN");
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
        results.push(AcpAgentDescriptor {
            id: "codex".to_owned(),
            display_name: "OpenAI Codex (codex app-server)".to_owned(),
            transport: AcpTransport::CodexAppServer,
            bin: codex_bin,
            args: vec!["app-server".to_owned()],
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
    /// Maximum duration to wait for the first progress update from `session/prompt`
    /// before cancelling the turn as stalled (default: 40s).
    pub first_progress_timeout: std::time::Duration,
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
            request_timeout: std::time::Duration::from_secs(45),
            prompt_timeout: std::time::Duration::from_secs(900),
            first_progress_timeout: std::time::Duration::from_secs(40),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_models: Vec<AcpModelInfo>,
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
    // Reject any symlink component inside `worktree_root` (including dangling symlinks).
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    if let Ok(rel_pre) = joined.strip_prefix(&canonical_root) {
        let mut walk = canonical_root.clone();
        for comp in rel_pre.components() {
            walk.push(comp.as_os_str());
            if let Ok(meta) = std::fs::symlink_metadata(&walk) {
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
        }
    }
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

fn is_exact_ai_personas_mcp_call(tool_call: &Value, kind_low: &str, title_low: &str) -> bool {
    let name_low = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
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
            return srv == "ai-personas" && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&t.as_str());
        }
    }
    for payload_key in ["rawInput", "raw_input", "args"] {
        let Some(payload) = tool_call.get(payload_key) else {
            continue;
        };
        // Never allow any payload carrying shell command arguments.
        if payload.get("CommandLine").is_some()
            || payload.get("command").is_some()
            || payload.get("cmd").is_some()
            || payload.get("script").is_some()
        {
            return false;
        }
        let server = payload
            .get("ServerName")
            .or_else(|| payload.get("server_name"))
            .or_else(|| payload.get("serverName"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        let tool = payload
            .get("ToolName")
            .or_else(|| payload.get("tool_name"))
            .or_else(|| payload.get("toolName"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        if let Some(ref t) = tool {
            let server_ok = if name_low == "call_mcp_tool" {
                server.as_deref() == Some("ai-personas")
            } else {
                server.as_deref().is_none_or(|s| s == "ai-personas")
            };
            if server_ok && ALLOWLISTED_AI_PERSONAS_MCP_TOOLS.contains(&t.as_str()) {
                return true;
            }
        }
    }
    for &allowed in ALLOWLISTED_AI_PERSONAS_MCP_TOOLS {
        if name_low == allowed
            || name_low == format!("mcp__ai-personas__{allowed}")
            || name_low == format!("ai-personas/{allowed}")
        {
            return true;
        }
        if kind_low != "execute"
            && (title_low == allowed
                || title_low.contains(&format!("mcp__ai-personas__{allowed}"))
                || title_low.contains(&format!("ai-personas/{allowed}"))
                || title_low
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|tok| tok == allowed))
        {
            return true;
        }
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
            if !p.is_empty() {
                paths.push(p.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("+++ ").or_else(|| trimmed.strip_prefix("--- ")) {
            let p = rest.split('\t').next().unwrap_or("").trim();
            let clean = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
            if !clean.is_empty() && clean != "/dev/null" {
                paths.push(clean.to_owned());
            }
        }
    }
    Some(paths)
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

    // 3. Deny any remaining `execute` kind (shell/unknown execution).
    if kind == "execute" {
        return false;
    }

    // 3. Collect & verify every declared file path strictly inside `worktree_root` and out of sensitive dirs.
    let mut extracted_paths: Vec<String> = Vec::new();
    if let Some(locs) = tool_call.get("locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(p) = loc.get("path").and_then(Value::as_str) {
                extracted_paths.push(p.to_owned());
            }
        }
    }
    if let Some(raw_input) = tool_call.get("rawInput").or_else(|| tool_call.get("raw_input")) {
        for key in [
            "path",
            "file_path",
            "filePath",
            "filepath",
            "target_file",
            "TargetFile",
            "Path",
            "dir_path",
            "directory",
            "DirectoryPath",
            "SearchDirectory",
            "SearchPath",
            "absolute_path",
            "AbsolutePath",
            "CodeFilePath",
            "notebook_path",
            "uri",
            "Uri",
        ] {
            if let Some(p) = raw_input.get(key).and_then(Value::as_str) {
                let clean = p.strip_prefix("file://").unwrap_or(p);
                if !clean.trim().is_empty() {
                    extracted_paths.push(clean.to_owned());
                }
            }
        }
        if let Some(arr) = raw_input.get("paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item.as_str() {
                    extracted_paths.push(p.to_owned());
                }
            }
        }
        if let Some(patch) = raw_input
            .get("patchText")
            .or_else(|| raw_input.get("patch_text"))
            .and_then(Value::as_str)
        {
            match extract_patch_text_paths(patch) {
                Some(ps) if !ps.is_empty() => extracted_paths.extend(ps),
                _ => return false,
            }
        }
    }

    for p in &extracted_paths {
        if !is_location_safe_for_worktree(worktree_root, p) {
            return false;
        }
    }

    // Fail closed for file read/edit/write calls that declare zero verifiable paths.
    if matches!(kind.as_str(), "read" | "edit" | "write") && extracted_paths.is_empty() {
        return false;
    }

    matches!(
        kind.as_str(),
        "read" | "search" | "fetch" | "web_search" | "edit" | "write" | "think" | "switch_mode"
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
    agent_version: Option<String>,
    models: AcpSessionModels,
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
            .envs(scoped_acp_command_env_for_descriptor(descriptor))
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
            agent_version: None,
            models: AcpSessionModels::default(),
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
        self.read_response_with_updates(expected_id, limit, None, |_| {})
            .await
    }

    async fn read_response_with_updates<F>(
        &mut self,
        expected_id: u64,
        limit: std::time::Duration,
        first_progress_timeout: Option<std::time::Duration>,
        mut on_update: F,
    ) -> Result<(Value, Vec<Value>), String>
    where
        F: FnMut(&Value),
    {
        use tokio::io::AsyncBufReadExt;
        let max_bytes = self.config.max_line_bytes.max(1024);
        let mut notifications = Vec::new();
        let mut raw = Vec::new();
        let started_at = tokio::time::Instant::now();
        let mut saw_progress = false;
        let res = tokio::time::timeout(limit, async {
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
                        if let Some(ref sid) = self.session_id {
                            let _ = self.write_frame(&build_session_cancel_notification(sid)).await;
                        }
                        return Err("ACP workcell cancelled by persona/operator".to_owned());
                    }
                    if !saw_progress
                        && first_progress_timeout.is_some_and(|t| started_at.elapsed() >= t)
                    {
                        if let Some(ref sid) = self.session_id {
                            let _ = self.write_frame(&build_session_cancel_notification(sid)).await;
                        }
                        return Err(format!(
                            "ACP prompt stalled before first update ({}s)",
                            first_progress_timeout.unwrap().as_secs()
                        ));
                    }
                    let fill_res = tokio::select! {
                        r = self.stdout.fill_buf() => Some(r),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => None,
                    };
                    let Some(fill_res) = fill_res else {
                        continue;
                    };
                    let chunk = fill_res.map_err(|e| format!("ACP read failed: {e}"))?;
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
                    saw_progress = true;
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
                                            matches!(
                                                o.get("kind").and_then(Value::as_str),
                                                Some("allow_once" | "allow")
                                            )
                                        })
                                        .or_else(|| {
                                            arr.iter().find(|o| {
                                                o.get("kind").and_then(Value::as_str)
                                                    == Some("allow_always")
                                            })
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
                                                Some("reject_once" | "reject_always" | "reject")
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
                    self.write_frame(&reply).await?;
                    continue;
                }
                if !saw_progress {
                    let su = msg
                        .pointer("/params/update/sessionUpdate")
                        .or_else(|| msg.pointer("/params/update/session_update"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !matches!(
                        su,
                        "" | "available_commands_update" | "session_info_update" | "usage_update"
                    ) {
                        saw_progress = true;
                    }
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
        let req = build_initialize_request_with_caps(
            id,
            &self.config.client_name,
            &self.config.client_version,
            self.config.allow_fs_read,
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
        let sid = self.session_id.clone().ok_or_else(|| "no active ACP session".to_owned())?;
        let id = self.alloc_id();
        let req = build_session_prompt_request(id, &sid, prompt);
        self.write_frame(&req).await?;
        let first_timeout = (!self.config.first_progress_timeout.is_zero())
            .then_some(self.config.first_progress_timeout);
        let (result, notifications) = self
            .read_response_with_updates(
                id,
                self.config.prompt_timeout,
                first_timeout,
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
        mut on_update: F,
        mut on_model_active: M,
    ) -> Result<AcpPromptOutcome, String>
    where
        F: FnMut(&Value),
        M: FnMut(&str, Option<&str>, &AcpSessionModels),
    {
        let mut session = Self::spawn(descriptor, worktree_dir, config.clone())?;
        let outcome = async {
            session.initialize().await?;
            session.new_session(worktree_dir, local_mcp_url, lease_token).await?;
            // Model and effort overrides are best-effort hints: never abort the entire ACP
            // turn when an agent uses different model IDs or omits `session/set_config_option`.
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                let _ = session.set_model(m).await;
            } else if descriptor.id == "gemini_cli"
                && session
                    .models
                    .current_model_id
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("auto"))
            {
                // Avoid Gemini CLI's `"auto"` router stalling on free-tier Pro 429 retries;
                // default to an explicit concrete Flash model when no override was requested.
                if let Some(preferred_flash) = session
                    .models
                    .available
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case("gemini-3-flash-preview"))
                    .or_else(|| {
                        session.models.available.iter().find(|m| {
                            let low = m.id.to_ascii_lowercase();
                            low.contains("flash") && !low.contains("lite")
                        })
                    })
                    .map(|m| m.id.clone())
                {
                    let _ = session.set_model(&preferred_flash).await;
                }
            }
            if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
                let _ = session.set_effort_or_speed("effort", e).await;
            }
            if let Some(cur) = session.models.current_model_id.clone() {
                let name = session.models.display_name_for(&cur);
                on_model_active(&cur, name.as_deref(), &session.models);
            }
            match session.prompt_with_updates(prompt, &mut on_update).await {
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
                        if last_err.to_ascii_lowercase().contains("stalled before first update") {
                            session.shutdown().await;
                            session = Self::spawn(descriptor, worktree_dir, config.clone())?;
                            session.initialize().await?;
                            session
                                .new_session(worktree_dir, local_mcp_url, lease_token)
                                .await?;
                        }
                        if session.set_model(&candidate).await.is_err() {
                            continue;
                        }
                        if let Some(cur) = session.models.current_model_id.clone() {
                            let name = session.models.display_name_for(&cur);
                            on_model_active(&cur, name.as_deref(), &session.models);
                        }
                        match session.prompt_with_updates(prompt, &mut on_update).await {
                            Ok(ok) => {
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

fn is_acp_retryable_model_or_auth_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    if low.contains("cancelled") || low.contains("timed out") {
        return false;
    }
    is_acp_provider_auth_error(err)
        || low.contains("model_not_found")
        || low.contains("is not supported when using")
        || low.contains("provider.invalid-request")
        || low.contains("model not found")
        || low.contains("no longer available")
        || low.contains("stalled before first update")
        || low.contains("\"code\":429")
        || low.contains("\"code\":503")
        || low.contains("high demand")
        || low.contains("service unavailable")
        || low.contains("temporarily unavailable")
        || low.contains("overloaded")
        || low.contains("quota exceeded")
        || low.contains("exhausted your daily quota")
        || low.contains("rate limit")
        || low.contains("rate-limits")
        || low.contains("resource_exhausted")
        || low.contains("too many requests")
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
            if current.is_some_and(|c| c.eq_ignore_ascii_case(&info.id)) {
                continue;
            }
            let Some((prov, model_name)) = info.id.split_once('/') else {
                continue;
            };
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
                !current.is_some_and(|c| c.eq_ignore_ascii_case(&m.id))
                    && !m.id.eq_ignore_ascii_case("auto")
                    && !(has_gemini_3 && m.id.eq_ignore_ascii_case("gemini-2.5-pro"))
            })
            .map(|m| m.id.clone())
            .collect();
        candidates.sort_by_key(|id| {
            let low = id.to_ascii_lowercase();
            if low.contains("gemini-3") && low.contains("flash") && !low.contains("lite") {
                0
            } else if low.contains("flash") && !low.contains("lite") {
                1
            } else if low.contains("flash-lite") {
                2
            } else if low.contains("gemini-2.5") {
                4
            } else {
                3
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

/// Zero-token ACP model discovery probe (`initialize` -> `session/new(mcpServers: [])` -> `shutdown`).
pub fn probe_acp_agent_models_blocking(
    desc: &AcpAgentDescriptor,
    timeout: std::time::Duration,
) -> Result<AcpSessionModels, String> {
    if !desc.installed {
        return Err(format!("ACP agent `{}` is not installed", desc.id));
    }
    if desc.transport != AcpTransport::StdioAcp {
        return Err(format!(
            "ACP model probe only supports StdioAcp transport (got {:?})",
            desc.transport
        ));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime for ACP probe: {e}"))?;
    let cwd = std::env::temp_dir();
    let mut cfg = StdioAcpSessionConfig::default();
    cfg.request_timeout = timeout;
    cfg.prompt_timeout = timeout;
    let res = rt.block_on(async {
        let mut session = StdioAcpSession::spawn(desc, &cwd, cfg)?;
        let out = async {
            session.initialize().await?;
            session.new_session_opt(&cwd, None, None).await?;
            Ok::<AcpSessionModels, String>(session.session_models().clone())
        }
        .await;
        session.shutdown().await;
        out
    });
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
    if !desc.installed || desc.transport != AcpTransport::StdioAcp {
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
    if let Ok(mut map) = acp_model_cache().lock() {
        map.insert(
            desc.id.clone(),
            CachedAcpModelEntry {
                fingerprint: fp,
                probed_unix: now_unix,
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
                "title": "Run rm -rf /home/dev/.local/share/ai-personas/workspaces/demo"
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
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
        );
        parent.insert(
            "GITHUB_TOKEN".to_owned(),
            "ghp_1234567890abcdef1234567890abcdef1234".to_owned(),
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
}
