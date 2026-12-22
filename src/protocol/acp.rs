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

/// Probe `agy usage --json` without invoking the LLM prompt runner (`agy -p`).
pub fn probe_antigravity_usage_zero_token() -> Result<AntigravityUsageSnapshot, String> {
    let mut cmd = Command::new("agy");
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `agy usage --json`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`agy usage --json` exited with status {}",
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
    let mut cmd = Command::new("agy");
    cmd.arg("acp")
        .current_dir(worktree_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

/// Build an isolated `Command` for `claude -p --output-format stream-json --verbose --mcp-config <file>`.
pub fn build_claude_workcell_command(
    worktree_dir: &Path,
    mcp_config_path: &Path,
    prompt: &str,
) -> Command {
    let mut cmd = Command::new("claude");
    cmd.args([
        "-p",
        prompt,
        "--output-format",
        "stream-json",
        "--verbose",
        "--mcp-config",
    ])
    .arg(mcp_config_path)
    .current_dir(worktree_dir)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}
