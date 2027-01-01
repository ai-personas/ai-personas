//! ToS-clean warm OS browser handoff and atomic `@AI-Personas` ticket seeding.

use crate::platform::{configure_no_window, executable_candidates, is_executable_file};
use super::{
    failure,
    store::Store,
    workcell::{self, DispatchedTaskReceipt, TaskCompletionReceipt, WorkcellDispatchInput},
    Result as NeuralResult,
};
use crate::protocol::mcp::ApEnvelopeV1;
use serde_json::json;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use url::Url;

pub const GEMINI_TASKS_URL: &str = "https://gemini.google.com/app";
pub const GEMINI_NOTEBOOKLM_URL: &str = "https://notebooklm.google.com/";
pub const CLAUDE_WEB_URL: &str = "https://claude.ai/new";
pub const CHATGPT_WEB_URL: &str = "https://chatgpt.com/";

pub const ENVELOPE_DIRECTION_OUTBOUND: &str = "host_to_workcell";
pub const ENVELOPE_DIRECTION_INBOUND: &str = "workcell_to_host";

/// Supported authenticated web surfaces for ToS-clean warm-browser handoff & Browser-ACP bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceTarget {
    GeminiTasks,
    GeminiChat,
    GeminiNotebook,
    GeminiAgent,
    ClaudeWeb,
    ChatGptWeb,
}

impl SurfaceTarget {
    pub const fn url(self) -> &'static str {
        match self {
            Self::GeminiTasks
            | Self::GeminiChat
            | Self::GeminiNotebook
            | Self::GeminiAgent => GEMINI_TASKS_URL,
            Self::ClaudeWeb => CLAUDE_WEB_URL,
            Self::ChatGptWeb => CHATGPT_WEB_URL,
        }
    }

    pub const fn surface_key(self) -> &'static str {
        match self {
            Self::GeminiTasks => "gemini_web_tasks",
            Self::GeminiChat => "gemini_web_chat",
            Self::GeminiNotebook => "gemini_web_notebook",
            Self::GeminiAgent => "gemini_web_agent",
            Self::ClaudeWeb => "claude_web",
            Self::ChatGptWeb => "chatgpt_web",
        }
    }

    pub const fn default_mode(self) -> &'static str {
        match self {
            Self::GeminiChat => "chat",
            Self::GeminiNotebook => "notebook",
            Self::GeminiAgent => "agent",
            Self::GeminiTasks | Self::ClaudeWeb | Self::ChatGptWeb => "task",
        }
    }

    pub const fn is_gemini(self) -> bool {
        matches!(
            self,
            Self::GeminiTasks | Self::GeminiChat | Self::GeminiNotebook | Self::GeminiAgent
        )
    }

    pub fn from_surface_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "gemini_web_tasks" | "gemini_tasks" | "gemini" => Some(Self::GeminiTasks),
            "gemini_web_chat" | "gemini_chat" => Some(Self::GeminiChat),
            "gemini_web_notebook" | "gemini_notebook" | "notebook" | "notebooklm" => {
                Some(Self::GeminiNotebook)
            }
            "gemini_web_agent" | "gemini_agent" => Some(Self::GeminiAgent),
            "claude_web" | "claude" => Some(Self::ClaudeWeb),
            "chatgpt_web" | "chatgpt" => Some(Self::ChatGptWeb),
            _ => None,
        }
    }

    /// Build a launch URL with a non-secret `#ap_*` hash bootstrap for the Browser-ACP extension.
    /// Never embeds lease tokens or secrets in the URL.
    pub fn build_acp_launch_url(
        self,
        task_id: Option<&str>,
        mode: Option<&str>,
        gateway_port: Option<u16>,
        model: Option<&str>,
    ) -> String {
        let base = self.url();
        let eff_mode = mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.default_mode());
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        if let Some(tid) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
            params.append_pair("ap_task", tid);
        }
        params.append_pair("ap_mode", eff_mode);
        params.append_pair("ap_surface", self.surface_key());
        if let Some(port) = gateway_port {
            params.append_pair("ap_port", &port.to_string());
        }
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            params.append_pair("ap_model", m);
        }
        let frag = params.finish();
        if frag.is_empty() {
            base.to_owned()
        } else {
            format!("{base}#{frag}")
        }
    }
}

impl fmt::Display for SurfaceTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.surface_key())
    }
}

/// Concise atomic ticket prompt paired with an `ApEnvelopeV1` tunnel-free fallback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtomicTicketSeed {
    pub task_id: String,
    pub actor: String,
    pub surface: SurfaceTarget,
    pub target_url: String,
    pub prompt: String,
    pub envelope: ApEnvelopeV1,
}

impl AtomicTicketSeed {
    pub fn build(
        task_id: &str,
        actor: &str,
        surface: SurfaceTarget,
        fallback_brief: &str,
    ) -> Result<Self, String> {
        Self::build_with_options(
            task_id,
            actor,
            surface,
            fallback_brief,
            Some(surface.default_mode()),
            None,
        )
    }

    pub fn build_with_options(
        task_id: &str,
        actor: &str,
        surface: SurfaceTarget,
        fallback_brief: &str,
        mode: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, String> {
        let task_id = task_id.trim();
        let actor = actor.trim();
        if task_id.is_empty() {
            return Err("task_id must not be empty".to_owned());
        }
        if task_id.chars().any(char::is_whitespace) || task_id.chars().any(char::is_control) {
            return Err("task_id must not contain whitespace or control characters".to_owned());
        }
        if actor.is_empty() {
            return Err("actor must not be empty".to_owned());
        }
        if actor.chars().any(|c| c == '\n' || c == '\r' || c.is_control()) {
            return Err("actor must not contain control characters".to_owned());
        }

        let effective_mode = mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| surface.default_mode());
        let prompt = format_atomic_prompt_with_mode(task_id, effective_mode, model);
        let body = if fallback_brief.trim().is_empty() {
            prompt.clone()
        } else {
            format!("{prompt}\n\nBrief:\n{}", fallback_brief.trim())
        };
        let envelope = ApEnvelopeV1::issue(task_id, actor, ENVELOPE_DIRECTION_OUTBOUND, &body);

        Ok(Self {
            task_id: task_id.to_owned(),
            actor: actor.to_owned(),
            surface,
            target_url: surface.url().to_owned(),
            prompt,
            envelope,
        })
    }

    pub fn envelope_json(&self) -> Result<String, String> {
        serde_json::to_string(&self.envelope)
            .map_err(|e| format!("failed to serialize ApEnvelopeV1: {e}"))
    }

    pub fn parse_and_verify_envelope(raw_json: &str) -> Result<ApEnvelopeV1, String> {
        let envelope: ApEnvelopeV1 = serde_json::from_str(raw_json)
            .map_err(|e| format!("invalid ApEnvelopeV1 JSON: {e}"))?;
        if !envelope.verify() {
            return Err("ApEnvelopeV1 integrity verification failed (schema or sha256 mismatch)".to_owned());
        }
        Ok(envelope)
    }
}

pub fn format_atomic_prompt(task_id: &str) -> String {
    format_atomic_prompt_with_mode(task_id, "task", None)
}

pub fn format_atomic_prompt_with_mode(
    task_id: &str,
    mode: &str,
    model: Option<&str>,
) -> String {
    let model_hint = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!(" using model {m}"))
        .unwrap_or_default();
    match mode.trim().to_ascii_lowercase().as_str() {
        "chat" | "planning" => format!(
            "@AI-Personas Claim delegated task {task_id} in Chat planning mode{model_hint}, outline the plan and trade-offs, consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
        ),
        "notebook" | "notebooklm" => format!(
            "@AI-Personas Claim delegated task {task_id} in Notebook synthesis mode{model_hint}, organize grounded sources and structured analysis, consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
        ),
        "agent" => format!(
            "@AI-Personas Claim delegated task {task_id} in Gemini Agent mode{model_hint}, perform live interactive web navigation, inspection, and browser actions directly in the authenticated browser (reporting login walls, CAPTCHAs, or human-approval gates cleanly rather than bypassing them), consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
        ),
        _ => format!(
            "@AI-Personas Claim delegated task {task_id}, switch to Task mode{model_hint}, execute all steps, consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
        ),
    }
}

/// Build the structured ACP-over-Browser prompt injected into Gemini Browser Chat/Task/Notebook/Agent.
/// Agents inside the browser communicate back with Persona Studio via `<acp_call>...</acp_call>` blocks
/// executed live over loopback JSON-RPC `/mcp` by the Browser-ACP Bridge (and streamed live to Studio).
#[allow(clippy::too_many_arguments)]
pub fn format_browser_acp_bootstrap_prompt(
    task_id: &str,
    actor: &str,
    surface: &str,
    mode: &str,
    model: Option<&str>,
    workspace_files: &[String],
    brief: &str,
    expected_output: Option<&str>,
) -> String {
    format_browser_acp_bootstrap_prompt_with_stance(
        task_id,
        actor,
        surface,
        mode,
        model,
        workspace_files,
        brief,
        expected_output,
        None,
    )
}

/// Build the Browser-ACP bootstrap prompt with an optional read-only `owner_persona_stance`
/// summary (label, epoch, dominant/restrained poles, active situational shifts).
#[allow(clippy::too_many_arguments)]
pub fn format_browser_acp_bootstrap_prompt_with_stance(
    task_id: &str,
    actor: &str,
    surface: &str,
    mode: &str,
    model: Option<&str>,
    workspace_files: &[String],
    brief: &str,
    expected_output: Option<&str>,
    owner_persona_stance: Option<&str>,
) -> String {
    let model_note = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!(" · preferred model: `{m}`"))
        .unwrap_or_default();
    let stance_note = owner_persona_stance
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\nOwner Persona Stance (read-only):\n{s}\n"))
        .unwrap_or_default();
    let files_note = if workspace_files.is_empty() {
        String::new()
    } else {
        format!(
            "\nWorkspace files snapshot: {}\n",
            workspace_files
                .iter()
                .take(30)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let expected_note = expected_output
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|e| format!("\nExpected deliverable: {e}\n"))
        .unwrap_or_default();
    let is_agent_mode = mode.trim().eq_ignore_ascii_case("agent")
        || matches!(
            surface.trim().to_ascii_lowercase().as_str(),
            "gemini_web_agent" | "gemini_agent"
        );
    let execution_guidance = if is_agent_mode {
        "Interactive Browser Agent mode: perform live web navigation, page inspection, clicking, scrolling, and requested interactive actions directly in the authenticated browser using as many steps as needed for thorough execution (do not artificially cap yourself to 2–4 turns). Respect login walls, CAPTCHAs, 2FA, and human-approval gates — never attempt to bypass them; report the exact URL, observed state, and required human step cleanly via `personas_consult_persona` or `personas_complete_task`. Prefer `personas_workspace_list` at most once if workspace context is needed, and submit verified findings and actions taken via `personas_complete_task`."
    } else {
        "Efficiency rule: minimize round-trips — prefer `personas_workspace_list` at most once (skip it if the snapshot below is already sufficient), read only the essential files, and finalize promptly via `personas_complete_task` within 2–4 turns."
    };
    format!(
        "[AI-Personas Browser ACP Session]\n\
         task_id: {task_id} · owner_persona: {actor} · surface: {surface} · mode: {mode}{model_note}\n\
         You are running inside Google Gemini as an ACP-connected Delegated Workcell for Persona Studio.\n\
         Your output streams live in real time to Persona Studio. You have live bidirectional ACP/MCP tools bridged locally.\n\
         {execution_guidance}\n\
         To invoke an AI-Personas MCP tool, wrap the JSON call inside a fenced `acp_call` code block (PREFERRED — never stripped by Angular HTML sanitization) OR an `<acp_call>{{...}}</acp_call>` tag, and STOP your turn so the ACP bridge executes it and replies with `<acp_result>`:\n\
         ```acp_call\n\
         {{\"tool\":\"<tool_name>\",\"arguments\":{{...}}}}\n\
         ```\n\
         Available tools:\n\
         - Report progress:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_report_progress\",\"arguments\":{{\"task_id\":\"{task_id}\",\"milestone\":\"...\"}}}}\n\
         ```\n\
         - List workspace files:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_workspace_list\",\"arguments\":{{\"task_id\":\"{task_id}\",\"path\":\"\"}}}}\n\
         ```\n\
         - Search workspace:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_workspace_search\",\"arguments\":{{\"task_id\":\"{task_id}\",\"query\":\"...\"}}}}\n\
         ```\n\
         - Read a workspace file:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_workspace_read\",\"arguments\":{{\"task_id\":\"{task_id}\",\"path\":\"...\"}}}}\n\
         ```\n\
         - Consult owning persona live:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_consult_persona\",\"arguments\":{{\"task_id\":\"{task_id}\",\"target_persona\":\"{actor}\",\"question\":\"...\"}}}}\n\
         ```\n\
         - Complete task when finished:\n\
         ```acp_call\n\
         {{\"tool\":\"personas_complete_task\",\"arguments\":{{\"task_id\":\"{task_id}\",\"summary\":\"<full grounded result>\",\"artifacts\":[]}}}}\n\
         ```\n\
         (Single-line `<acp_call>{{\"tool\":\"...\",\"arguments\":{{...}}}}</acp_call>` is also accepted if code fences are unavailable.)\n\
         {stance_note}{files_note}{expected_note}\n\
         Task Brief:\n{brief}"
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BrowserLaunchOutcome {
    SystemBrowserLaunched { url: String, launcher: String },
    ContainerBrowserLaunched { url: String, launcher: String },
    HeadlessManualUrl { url: String, reason: String },
}

fn has_forbidden_handoff_url_char(raw: &str) -> bool {
    raw.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '|' | '^' | '`' | '"' | '<' | '>' | '\\')
    })
}

fn validate_handoff_url(url: &str) -> Result<Url, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("handoff URL must not be empty".to_owned());
    }
    if has_forbidden_handoff_url_char(trimmed) {
        return Err(format!(
            "handoff URL contains forbidden control, whitespace, or shell metacharacters: '{trimmed}'"
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid handoff URL '{trimmed}': {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported handoff URL scheme '{}'; only http and https are allowed",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("handoff URL must not contain embedded userinfo credentials".to_owned());
    }
    if parsed.host_str().is_none() {
        return Err(format!("handoff URL '{trimmed}' is missing a host"));
    }
    crate::http_fetch::validate_url_host(&parsed).map_err(|reason| {
        format!("handoff URL host is not permitted ({reason}): '{}'", parsed.host_str().unwrap_or(""))
    })?;
    Ok(parsed)
}

fn percent_encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn percent_encode_cdp_new_tab_url(url: &str) -> Result<String, String> {
    let parsed = validate_handoff_url(url)?;
    Ok(percent_encode_uri_component(parsed.as_str()))
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_url_launch_args(url: &str) -> (&'static str, [String; 2]) {
    (
        "rundll32",
        ["url.dll,FileProtocolHandler".to_owned(), url.to_owned()],
    )
}

fn has_active_display(display: Option<&str>, wayland_display: Option<&str>) -> bool {
    display.is_some_and(|v| !v.trim().is_empty())
        || wayland_display.is_some_and(|v| !v.trim().is_empty())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_x11_display_live(display: &str) -> bool {
    let trimmed = display.trim();
    if trimmed.is_empty() {
        return false;
    }
    let spec = trimmed.strip_prefix("unix/").unwrap_or(trimmed);
    if let Some(rest) = spec.strip_prefix(':') {
        let num = rest.split('.').next().unwrap_or("");
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            return std::path::Path::new("/tmp/.X11-unix")
                .join(format!("X{num}"))
                .exists();
        }
        return false;
    }
    spec.contains(':')
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_wayland_display_live(wayland_display: &str, xdg_runtime_dir: Option<&str>) -> bool {
    let trimmed = wayland_display.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return path.exists();
    }
    xdg_runtime_dir
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .is_some_and(|dir| std::path::Path::new(dir).join(trimmed).exists())
}

#[cfg(target_os = "linux")]
fn is_running_in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || crate::platform::effective_uid() == 0
}

#[cfg(not(target_os = "linux"))]
fn is_running_in_container() -> bool {
    false
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn browser_launch_args_multi(
    bin: &std::path::Path,
    urls: &[String],
    in_container: bool,
) -> Vec<String> {
    let name = bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_chromium = name.contains("chrom") || name.contains("brave") || name.contains("edge");
    let mut args = Vec::new();
    if is_chromium {
        args.push("--no-first-run".to_owned());
        args.push("--no-default-browser-check".to_owned());
        if in_container {
            args.push("--no-sandbox".to_owned());
            args.push("--disable-dev-shm-usage".to_owned());
            args.push("--disable-gpu".to_owned());
        }
    }
    for u in urls {
        args.push(u.clone());
    }
    args
}

#[cfg(target_os = "linux")]
fn sync_linux_custom_cas_to_nssdb() {
    static SYNC_ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    SYNC_ONCE.get_or_init(|| {
        let Some(certutil) = find_in_path(&["certutil"]) else {
            return;
        };
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let nssdb = home.join(".pki").join("nssdb");
        let _ = std::fs::create_dir_all(&nssdb);
        let db_arg = format!("sql:{}", nssdb.display());
        if !nssdb.join("cert9.db").exists() {
            let _ = Command::new(&certutil)
                .args(["-d", &db_arg, "-N", "--empty-password"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        for dir in [
            PathBuf::from("/usr/local/share/ca-certificates"),
            PathBuf::from("/etc/pki/ca-trust/source/anchors"),
        ] {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                let is_cert = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| matches!(e, "crt" | "pem" | "cer"));
                if is_cert && p.is_file() {
                    let nick = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("custom-ca")
                        .to_owned();
                    let _ = Command::new(&certutil)
                        .args([
                            "-d",
                            &db_arg,
                            "-A",
                            "-t",
                            "C,,",
                            "-n",
                            &nick,
                            "-i",
                            &p.to_string_lossy(),
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    });
}

fn chromium_policy_blocks_ipv4_loopback() -> bool {
    for dir in [
        "/etc/chromium/policies/managed",
        "/etc/opt/chrome/policies/managed",
    ] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                if text.contains("URLBlocklist") && text.contains("\"127.0.0.1\"") && !text.contains("\"::1\"") && !text.contains("\"[::1]\"") {
                    return true;
                }
            }
        }
    }
    false
}

fn validate_loopback_companion_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_forbidden_handoff_url_char(trimmed) {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if host != "127.0.0.1" && host != "[::1]" && host != "::1" {
        return None;
    }
    let path = parsed.path();
    if path != "/workcell" && !path.starts_with("/workcell/") {
        return None;
    }
    if host == "127.0.0.1" && chromium_policy_blocks_ipv4_loopback() {
        if let Some(port) = parsed.port() {
            if std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
                std::time::Duration::from_millis(80),
            )
            .is_ok()
            {
                let _ = parsed.set_host(Some("[::1]"));
            }
        }
    }
    Some(parsed.to_string())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum LinuxLaunchPlan {
    XdgOpen,
    DirectBrowser(PathBuf),
    HeadlessManual { reason: String },
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn plan_linux_launch(
    display: Option<&str>,
    wayland_display: Option<&str>,
    has_live_socket: bool,
    has_xdg_open: bool,
    browser_bin: Option<PathBuf>,
) -> LinuxLaunchPlan {
    if !has_active_display(display, wayland_display) {
        return LinuxLaunchPlan::HeadlessManual {
            reason: "no active DISPLAY or WAYLAND_DISPLAY environment variable".to_owned(),
        };
    }
    if !has_live_socket {
        return LinuxLaunchPlan::HeadlessManual {
            reason: "DISPLAY/WAYLAND_DISPLAY is set, but no live X11 or Wayland socket exists".to_owned(),
        };
    }
    if has_xdg_open {
        LinuxLaunchPlan::XdgOpen
    } else if let Some(bin) = browser_bin {
        LinuxLaunchPlan::DirectBrowser(bin)
    } else {
        LinuxLaunchPlan::HeadlessManual {
            reason: "display is active, but neither xdg-open nor chromium/google-chrome/firefox was found in PATH".to_owned(),
        }
    }
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            for candidate in executable_candidates(&dir, name) {
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Resolve the bundled Chrome MV3 `gemini-acp-bridge` unpacked extension directory.
pub fn resolve_browser_acp_extension_dir(
    workspace_root: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let is_valid_ext_dir = |p: &std::path::Path| p.is_dir() && p.join("manifest.json").is_file();
    if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_ACP_EXTENSION") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if is_valid_ext_dir(&p) {
                return Some(std::fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(root) = workspace_root {
        candidates.push(root.join("extensions").join("gemini-acp-bridge"));
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(6) {
            candidates.push(anc.join("extensions").join("gemini-acp-bridge"));
        }
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        candidates.push(
            PathBuf::from(manifest_dir)
                .join("extensions")
                .join("gemini-acp-bridge"),
        );
    }
    candidates
        .into_iter()
        .find(|p| is_valid_ext_dir(p))
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
}

fn find_chromium_browser_binary() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        for mac_path in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            let p = PathBuf::from(mac_path);
            if is_executable_file(&p) {
                return Some(p);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for env_key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
                let base_dir = PathBuf::from(base);
                for rel in [
                    r"Google\Chrome\Application\chrome.exe",
                    r"Chromium\Application\chrome.exe",
                    r"BraveSoftware\Brave-Browser\Application\brave.exe",
                ] {
                    let p = base_dir.join(rel);
                    if is_executable_file(&p) {
                        return Some(p);
                    }
                }
            }
        }
    }
    if let Some(found) = find_in_path(&[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        #[cfg(target_os = "windows")]
        "chrome",
    ]) {
        return Some(found);
    }
    #[cfg(target_os = "linux")]
    {
        for fallback in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
        ] {
            let p = PathBuf::from(fallback);
            if is_executable_file(&p) {
                return Some(p);
            }
        }
    }
    None
}

fn expand_tilde_path(raw: &Path) -> PathBuf {
    if let Some(s) = raw.to_str() {
        if s == "~" {
            if let Some(home) = crate::platform::home_dir() {
                return home;
            }
        } else if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
            if let Some(home) = crate::platform::home_dir() {
                return home.join(rest);
            }
        }
    }
    raw.to_path_buf()
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn resolve_path_best_effort(path: &Path) -> PathBuf {
    let expanded = expand_tilde_path(path);
    let anchored = if expanded.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    } else {
        expanded
    };
    let mut current = normalize_path_lexically(&anchored);
    for _ in 0..8 {
        if let Ok(canon) = crate::platform::canonicalize(&current) {
            return normalize_path_lexically(&canon);
        }
        if let Ok(target) = std::fs::read_link(&current) {
            let next = if target.is_absolute() {
                target
            } else if let Some(parent) = current.parent() {
                parent.join(target)
            } else {
                target
            };
            current = normalize_path_lexically(&next);
            continue;
        }
        break;
    }

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = current.as_path();
    while let Some(name) = cursor.file_name() {
        if let Ok(canon) = crate::platform::canonicalize(cursor) {
            let mut rebuilt = normalize_path_lexically(&canon);
            for part in tail.into_iter().rev() {
                rebuilt.push(part);
            }
            return normalize_path_lexically(&rebuilt);
        }
        tail.push(name.to_os_string());
        match cursor.parent() {
            Some(parent) if parent != cursor => cursor = parent,
            _ => break,
        }
    }
    if let Ok(canon) = crate::platform::canonicalize(cursor) {
        let mut rebuilt = normalize_path_lexically(&canon);
        for part in tail.into_iter().rev() {
            rebuilt.push(part);
        }
        return normalize_path_lexically(&rebuilt);
    }
    current
}

fn paths_match_os(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        if let (Some(sa), Some(sb)) = (a.to_str(), b.to_str()) {
            return sa.eq_ignore_ascii_case(sb);
        }
    }
    false
}

/// Default isolated ACP Chrome/Chromium `--user-data-dir` (always distinct from OS default
/// Chrome profile directories so Chrome 136–159 accepts `--remote-debugging-port`).
pub fn default_acp_chrome_profile_dir() -> PathBuf {
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg_data);
        if p.is_absolute() {
            return p.join("ai-personas").join("chrome-acp-profile");
        }
    }
    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(local_app_data);
        if p.is_absolute() {
            return p.join("ai-personas").join("chrome-acp-profile");
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        return home
            .join(".local")
            .join("share")
            .join("ai-personas")
            .join("chrome-acp-profile");
    }
    std::env::temp_dir()
        .join("ai-personas")
        .join("chrome-acp-profile")
}

fn os_default_chrome_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let linux_names = [
        "google-chrome",
        "google-chrome-beta",
        "google-chrome-unstable",
        "chromium",
        "chromium-browser",
    ];
    if let Some(xdg_cfg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(xdg_cfg);
        if base.is_absolute() {
            for name in linux_names {
                dirs.push(base.join(name));
            }
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        let dot_config = home.join(".config");
        for name in linux_names {
            dirs.push(dot_config.join(name));
        }
        let mac_base = home.join("Library").join("Application Support");
        dirs.push(mac_base.join("Google").join("Chrome"));
        dirs.push(mac_base.join("Google").join("Chrome Beta"));
        dirs.push(mac_base.join("Google").join("Chrome Dev"));
        dirs.push(mac_base.join("Google").join("Chrome Canary"));
        dirs.push(mac_base.join("Chromium"));
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(local_app_data);
        dirs.push(base.join("Google").join("Chrome").join("User Data"));
        dirs.push(base.join("Google").join("Chrome Beta").join("User Data"));
        dirs.push(base.join("Google").join("Chrome Dev").join("User Data"));
        dirs.push(base.join("Google").join("Chrome SxS").join("User Data"));
        dirs.push(base.join("Chromium").join("User Data"));
    }
    dirs
}

/// Returns `true` if `candidate` resolves (lexically or after symlink/canonicalization) to
/// an OS default Chrome/Chromium user-data directory that Chrome 136–159 rejects for
/// `--remote-debugging-port`.
pub fn is_default_chrome_user_data_dir(candidate: &Path) -> bool {
    if candidate.as_os_str().is_empty() {
        return false;
    }
    let expanded = expand_tilde_path(candidate);
    let cand_lex = normalize_path_lexically(&expanded);
    let cand_resolved = resolve_path_best_effort(&expanded);
    for default_dir in os_default_chrome_user_data_dirs() {
        let def_lex = normalize_path_lexically(&default_dir);
        let def_resolved = resolve_path_best_effort(&default_dir);
        if paths_match_os(&cand_lex, &def_lex)
            || paths_match_os(&cand_resolved, &def_resolved)
            || paths_match_os(&cand_resolved, &def_lex)
            || paths_match_os(&cand_lex, &def_resolved)
        {
            return true;
        }
    }
    false
}

fn acp_chrome_profile_dir_checked_from(env_raw: Option<&str>) -> (PathBuf, Option<PathBuf>) {
    if let Some(trimmed) = env_raw.map(str::trim).filter(|s| !s.is_empty()) {
        let env_dir = expand_tilde_path(Path::new(trimmed));
        if is_default_chrome_user_data_dir(&env_dir) {
            return (default_acp_chrome_profile_dir(), Some(env_dir));
        }
        return (env_dir, None);
    }
    (default_acp_chrome_profile_dir(), None)
}

/// Resolve the ACP Chrome `--user-data-dir`, guarding against OS default Chrome profile
/// directories rejected by Chrome 136–159. When `AI_PERSONAS_CHROME_USER_DATA_DIR` points
/// to a default profile directory, falls back to `default_acp_chrome_profile_dir()` and
/// returns `Some(redirected_default_dir)` as the second tuple element.
pub fn acp_chrome_profile_dir_checked() -> (PathBuf, Option<PathBuf>) {
    acp_chrome_profile_dir_checked_from(
        std::env::var("AI_PERSONAS_CHROME_USER_DATA_DIR")
            .ok()
            .as_deref(),
    )
}

pub fn acp_chrome_profile_dir() -> PathBuf {
    acp_chrome_profile_dir_checked().0
}

fn extract_loopback_cdp_port(raw_url: &str) -> Option<u16> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed)
        .or_else(|_| Url::parse(&format!("http://{trimmed}")))
        .ok()?;
    let host = parsed.host_str()?;
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare == "127.0.0.1" || bare == "::1" || bare.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    parsed.port().filter(|&p| p > 0)
}

fn resolve_cdp_port_from(raw_url: Option<&str>) -> u16 {
    raw_url.and_then(extract_loopback_cdp_port).unwrap_or(9222)
}

/// Resolve the loopback CDP port from `AI_PERSONAS_CHROME_CDP_URL` when configured,
/// defaulting to `9222`.
pub fn resolve_cdp_port() -> u16 {
    resolve_cdp_port_from(std::env::var("AI_PERSONAS_CHROME_CDP_URL").ok().as_deref())
}

fn spawn_cdp_load_unpacked_extension_helper(
    ext_dir: &std::path::Path,
    cdp_http_url: &str,
    ws_fallback_url: Option<&str>,
) {
    let python_bin = std::env::var("AI_PERSONAS_PYTHON_BIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| find_in_path(&["python3", "python"]));
    let Some(python_bin) = python_bin else {
        return;
    };
    const HELPER_PY: &str = r#"import base64, json, os, socket, struct, sys, time, urllib.parse, urllib.request
ext_dir = sys.argv[1]
cdp_http_url = (sys.argv[2] if len(sys.argv) > 2 and sys.argv[2].strip() else "http://127.0.0.1:9222").rstrip("/")
ws_fallback_url = sys.argv[3].strip() if len(sys.argv) > 3 and sys.argv[3].strip() else None
default_cdp_port = urllib.parse.urlparse(cdp_http_url).port or 9222
expected_name = ""
try:
    with open(os.path.join(ext_dir, "manifest.json"), "r", encoding="utf-8") as mf:
        expected_name = str(json.load(mf).get("name") or "").strip().lower()
except Exception:
    expected_name = ""

deadline = time.time() + 15.0
ws_url = None
no_proxy_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
while time.time() < deadline:
    try:
        with no_proxy_opener.open(f"{cdp_http_url}/json/version", timeout=0.6) as resp:
            if resp.status == 200:
                data = json.loads(resp.read(262144).decode("utf-8", errors="replace"))
                ws_url = data.get("webSocketDebuggerUrl")
                if ws_url:
                    break
    except Exception:
        pass
    if ws_fallback_url:
        ws_url = ws_fallback_url
        break
    time.sleep(0.25)
if not ws_url:
    sys.exit(0)

MAX_WS_FRAME_BYTES = 2 * 1024 * 1024

class RawCdpWs:
    def __init__(self, url):
        u = urllib.parse.urlparse(url)
        if u.scheme != "ws":
            raise RuntimeError("non-ws CDP URL rejected")
        host = (u.hostname or "").strip().lower()
        if host not in ("127.0.0.1", "::1", "localhost"):
            raise RuntimeError("non-loopback CDP WebSocket host rejected")
        port = u.port or default_cdp_port
        req_path = u.path or "/"
        if u.query:
            req_path += "?" + u.query
        self.sock = socket.create_connection((host, port), timeout=3.0)
        self.sock.settimeout(3.0)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        host_hdr = f"[::1]:{port}" if host == "::1" else f"{host}:{port}"
        req = (
            f"GET {req_path} HTTP/1.1\r\n"
            f"Host: {host_hdr}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode("ascii")
        self.sock.sendall(req)
        buf = b""
        while b"\r\n\r\n" not in buf:
            if len(buf) >= 16384:
                raise RuntimeError("WS handshake header too large")
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("EOF during WS handshake")
            buf += chunk
        hdr, rest = buf.split(b"\r\n\r\n", 1)
        if b"101" not in hdr.split(b"\r\n", 1)[0]:
            raise RuntimeError("WS upgrade rejected")
        self.buf = bytearray(rest)
        self.next_id = 0

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                raise RuntimeError("EOF reading WS frame")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _send_frame(self, opcode, payload):
        mask = os.urandom(4)
        n = len(payload)
        first = 0x80 | (opcode & 0x0F)
        if n < 126:
            hdr = bytes([first, 0x80 | n])
        elif n < 65536:
            hdr = struct.pack("!BBH", first, 0x80 | 126, n)
        else:
            hdr = struct.pack("!BBQ", first, 0x80 | 127, n)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(hdr + mask + masked)

    def _recv_message(self):
        chunks = []
        total = 0
        while True:
            b0, b1 = self._read_exact(2)
            fin = (b0 & 0x80) != 0
            opcode = b0 & 0x0F
            masked = (b1 & 0x80) != 0
            length = b1 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._read_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._read_exact(8))[0]
            if length > MAX_WS_FRAME_BYTES or total + length > MAX_WS_FRAME_BYTES:
                raise RuntimeError("WS frame exceeded size cap")
            mask_key = self._read_exact(4) if masked else None
            payload = self._read_exact(length) if length else b""
            if mask_key is not None:
                payload = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
            if opcode == 0x8:
                return None
            if opcode == 0x9:
                self._send_frame(0xA, payload)
                continue
            if opcode == 0xA:
                continue
            chunks.append(payload)
            total += len(payload)
            if fin:
                return b"".join(chunks).decode("utf-8", errors="replace")

    def call(self, method, params=None, session_id=None, timeout=3.0):
        self.next_id += 1
        cmd_id = self.next_id
        msg = {"id": cmd_id, "method": method}
        if params is not None:
            msg["params"] = params
        if session_id:
            msg["sessionId"] = session_id
        self.sock.settimeout(max(0.1, timeout))
        try:
            self._send_frame(0x1, json.dumps(msg).encode("utf-8"))
        except (socket.timeout, TimeoutError):
            return {"error": {"message": "cdp call timeout"}}
        end = time.time() + timeout
        while time.time() < end:
            remaining = end - time.time()
            if remaining <= 0:
                break
            self.sock.settimeout(max(0.05, remaining))
            try:
                raw = self._recv_message()
            except (socket.timeout, TimeoutError):
                break
            if raw is None:
                return {"error": {"message": "websocket closed"}}
            try:
                data = json.loads(raw)
            except Exception:
                continue
            if data.get("id") == cmd_id:
                return data
        return {"error": {"message": "cdp call timeout"}}

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass

def reload_existing_bridge_sw(cdp):
    targets_resp = cdp.call("Target.getTargets")
    if targets_resp.get("error"):
        return False
    infos = (targets_resp.get("result") or {}).get("targetInfos") or []
    for info in infos:
        ttype = str(info.get("type") or "")
        url = str(info.get("url") or "")
        title = str(info.get("title") or "").lower()
        target_id = info.get("targetId")
        if not target_id or ttype not in ("service_worker", "background_page"):
            continue
        if not url.startswith("chrome-extension://"):
            continue
        if "background.js" not in url and "gemini" not in title and "ai-personas" not in title:
            continue
        attach = cdp.call("Target.attachToTarget", {"targetId": target_id, "flatten": True})
        if attach.get("error"):
            continue
        session_id = (attach.get("result") or {}).get("sessionId")
        if not session_id:
            continue
        try:
            ident = cdp.call(
                "Runtime.evaluate",
                {
                    "expression": (
                        "(() => { try {"
                        " const m = chrome && chrome.runtime && chrome.runtime.getManifest ? chrome.runtime.getManifest() : null;"
                        " return JSON.stringify({ name: (m && m.name) || '', version: (m && m.version) || '', bridge: (typeof BRIDGE_HEADER_VALUE !== 'undefined' ? BRIDGE_HEADER_VALUE : '') });"
                        "} catch (e) { return ''; } })()"
                    ),
                    "returnByValue": True,
                },
                session_id=session_id,
            )
            if ident.get("error"):
                continue
            val = (((ident.get("result") or {}).get("result") or {}).get("value")) or ""
            meta = {}
            try:
                meta = json.loads(val) if isinstance(val, str) and val else {}
            except Exception:
                meta = {}
            ext_name = str(meta.get("name") or "").strip().lower()
            bridge_val = str(meta.get("bridge") or "").strip().lower()
            is_match = (
                (expected_name and ext_name == expected_name)
                or ("gemini acp bridge" in ext_name)
                or (bridge_val == "gemini-acp-v1")
            )
            if not is_match:
                continue
            rel = cdp.call(
                "Runtime.evaluate",
                {
                    "expression": "(() => { setTimeout(() => { try { chrome.runtime.reload(); } catch (_) {} }, 25); return 'reloading'; })()",
                    "returnByValue": True,
                },
                session_id=session_id,
            )
            if not rel.get("error"):
                return True
        finally:
            try:
                cdp.call("Target.detachFromTarget", {"sessionId": session_id}, timeout=1.0)
            except Exception:
                pass
    return False

def load_or_reload_via_raw_ws(url, path_to_ext):
    cdp = RawCdpWs(url)
    try:
        if reload_existing_bridge_sw(cdp):
            return True
        resp = cdp.call("Extensions.loadUnpacked", {"path": path_to_ext}, timeout=5.0)
        return not resp.get("error")
    finally:
        cdp.close()

ok = False
try:
    ok = load_or_reload_via_raw_ws(ws_url, ext_dir)
except Exception:
    ok = False
if not ok:
    try:
        from playwright.sync_api import sync_playwright
        with sync_playwright() as pw:
            browser = pw.chromium.connect_over_cdp(ws_fallback_url or cdp_http_url)
            cdp = browser.new_browser_cdp_session()
            cdp.send("Extensions.loadUnpacked", {"path": ext_dir})
    except Exception:
        pass
"#;
    let mut cmd = Command::new(&python_bin);
    cmd.arg("-E").arg("-c").arg(HELPER_PY).arg(ext_dir).arg(cdp_http_url);
    for proxy_key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env_remove(proxy_key);
    }
    if let Some(ws_url) = ws_fallback_url.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg(ws_url);
    }
    let _ = spawn_detached(&mut cmd);
}

fn decode_http_chunked_body(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let crlf = raw[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[pos..pos + crlf]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        pos += crlf + 2;
        if chunk_len == 0 {
            return Some(out);
        }
        let end = pos.checked_add(chunk_len)?;
        if end > raw.len() {
            return None;
        }
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        let next_pos = pos.checked_add(2)?;
        if raw.get(pos..next_pos) != Some(b"\r\n".as_slice()) {
            return None;
        }
        pos = next_pos;
    }
    Some(out)
}

fn cdp_loopback_http_request(
    cdp_port: u16,
    method: &str,
    path_and_query: &str,
    timeout: std::time::Duration,
) -> Option<(u16, String)> {
    use std::io::{Read as _, Write as _};
    const MAX_HDR_BYTES: usize = 64 * 1024;
    const MAX_BODY_BYTES: usize = 512 * 1024;

    let addr = std::net::SocketAddr::from(([127u8, 0, 0, 1], cdp_port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let extra_hdr = if method == "PUT" {
        "Content-Length: 0\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{cdp_port}\r\nConnection: close\r\n{extra_hdr}\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    stream.flush().ok()?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let hdr_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() >= MAX_HDR_BYTES {
            return None;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let hdr_str = std::str::from_utf8(&raw[..hdr_end]).ok()?;
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let mut body = raw.split_off(hdr_end + 4);
    let target_len = content_length.map(|n| n.min(MAX_BODY_BYTES));
    while body.len() < MAX_BODY_BYTES {
        if target_len.is_some_and(|want| body.len() >= want) {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_BODY_BYTES - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
            Err(_) => break,
        }
    }
    if let Some(want) = target_len {
        body.truncate(want);
    }
    if is_chunked {
        if let Some(decoded) = decode_http_chunked_body(&body) {
            body = decoded;
        }
    }
    Some((status, String::from_utf8_lossy(&body).into_owned()))
}

fn has_matching_gemini_tab(targets: &[serde_json::Value], gateway_port: u16) -> bool {
    let default_pool = (18090..=18099).contains(&gateway_port);
    let port_marker = format!("ap_port={gateway_port}");
    targets.iter().any(|info| {
        let is_page = info
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| t == "page");
        if !is_page {
            return false;
        }
        let Some(tab_url) = info.get("url").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let Ok(parsed) = Url::parse(tab_url) else {
            return false;
        };
        let is_gemini = parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("gemini.google.com"));
        if !is_gemini {
            return false;
        }
        if default_pool {
            true
        } else {
            parsed
                .fragment()
                .is_some_and(|frag| frag.split('&').any(|kv| kv == port_marker.as_str()))
        }
    })
}

fn cdp_ws_send_frame(
    stream: &mut std::net::TcpStream,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut mask = [0u8; 4];
    getrandom::fill(&mut mask).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0F));
    let n = payload.len();
    if n < 126 {
        frame.push(0x80 | (n as u8));
    } else if n < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(n as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    stream.write_all(&frame)?;
    stream.flush()
}

fn cdp_ws_read_exact(
    stream: &mut std::net::TcpStream,
    buf: &mut Vec<u8>,
    n: usize,
) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut tmp = [0u8; 4096];
    while buf.len() < n {
        let read = stream.read(&mut tmp).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..read]);
    }
    Some(buf.drain(..n).collect())
}

fn cdp_ws_recv_text_message(
    stream: &mut std::net::TcpStream,
    buf: &mut Vec<u8>,
) -> Option<String> {
    const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
    let mut chunks = Vec::new();
    loop {
        let hdr = cdp_ws_read_exact(stream, buf, 2)?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7F;
        let length = match len_code {
            126 => {
                let ext = cdp_ws_read_exact(stream, buf, 2)?;
                u16::from_be_bytes([ext[0], ext[1]]) as usize
            }
            127 => {
                let ext = cdp_ws_read_exact(stream, buf, 8)?;
                let raw_len = u64::from_be_bytes([
                    ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                ]);
                usize::try_from(raw_len).ok()?
            }
            n => n as usize,
        };
        if length > MAX_FRAME_BYTES || chunks.len().saturating_add(length) > MAX_FRAME_BYTES {
            return None;
        }
        let mask_key = if masked {
            Some(cdp_ws_read_exact(stream, buf, 4)?)
        } else {
            None
        };
        let mut payload = if length > 0 {
            cdp_ws_read_exact(stream, buf, length)?
        } else {
            Vec::new()
        };
        if let Some(mk) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mk[i & 3];
            }
        }
        match opcode {
            0x8 => return None,
            0x9 => {
                let _ = cdp_ws_send_frame(stream, 0xA, &payload);
                continue;
            }
            0xA => continue,
            _ => {
                chunks.extend_from_slice(&payload);
                if fin {
                    return Some(String::from_utf8_lossy(&chunks).into_owned());
                }
            }
        }
    }
}

fn cdp_ws_create_target_background(
    ws_url: &str,
    target_url: &str,
    timeout: std::time::Duration,
) -> bool {
    use base64::Engine as _;
    use std::io::{Read as _, Write as _};

    let Ok(parsed) = Url::parse(ws_url) else {
        return false;
    };
    if parsed.scheme() != "ws" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare_host == "127.0.0.1"
        || bare_host == "::1"
        || bare_host.eq_ignore_ascii_case("localhost"))
    {
        return false;
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or_else(resolve_cdp_port);
    let addr = if bare_host == "::1" {
        std::net::SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 1], port))
    } else {
        std::net::SocketAddr::from(([127u8, 0, 0, 1], port))
    };
    let host_hdr = if bare_host == "::1" {
        format!("[::1]:{port}")
    } else {
        format!("{bare_host}:{port}")
    };
    let mut req_path = parsed.path().to_owned();
    if req_path.is_empty() {
        req_path.push('/');
    }
    if let Some(q) = parsed.query() {
        req_path.push('?');
        req_path.push_str(q);
    }

    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut key_bytes = [0u8; 16];
    if getrandom::fill(&mut key_bytes).is_err() {
        return false;
    }
    let key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
    let req = format!(
        "GET {req_path} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() >= 16 * 1024 {
            return false;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return false,
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
        }
    };
    let Ok(hdr_str) = std::str::from_utf8(&raw[..hdr_end]) else {
        return false;
    };
    let Some(status_line) = hdr_str.split("\r\n").next() else {
        return false;
    };
    if !status_line.contains(" 101") {
        return false;
    }

    let mut buf = raw.split_off(hdr_end + 4);
    let payload = json!({
        "id": 1,
        "method": "Target.createTarget",
        "params": {
            "url": target_url,
            "background": true,
        }
    })
    .to_string();
    if cdp_ws_send_frame(&mut stream, 0x1, payload.as_bytes()).is_err() {
        return false;
    }

    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let Some(msg) = cdp_ws_recv_text_message(&mut stream, &mut buf) else {
            return false;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&msg) else {
            continue;
        };
        if val.get("id").and_then(serde_json::Value::as_u64) == Some(1) {
            return val.get("error").is_none();
        }
    }
    false
}

fn ensure_cdp_gemini_tab_open_at(cdp_port: u16, url: &str, gateway_port: u16) -> bool {
    let Ok(parsed_url) = validate_handoff_url(url) else {
        return false;
    };
    let validated_url = parsed_url.as_str();
    let timeout = std::time::Duration::from_millis(400);
    if let Some((200, body)) = cdp_loopback_http_request(cdp_port, "GET", "/json/list", timeout) {
        if let Ok(targets) = serde_json::from_str::<Vec<serde_json::Value>>(&body) {
            if has_matching_gemini_tab(&targets, gateway_port) {
                return false;
            }
        }
    }
    if let Some((200, body)) = cdp_loopback_http_request(cdp_port, "GET", "/json/version", timeout)
    {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(ws_url) = val
                .get("webSocketDebuggerUrl")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if cdp_ws_create_target_background(ws_url, validated_url, timeout) {
                    return true;
                }
            }
        }
    }
    let Ok(safe_query) = percent_encode_cdp_new_tab_url(validated_url) else {
        return false;
    };
    matches!(
        cdp_loopback_http_request(cdp_port, "PUT", &format!("/json/new?{safe_query}"), timeout),
        Some((200..=299, _))
    )
}

fn ensure_cdp_gemini_tab_open(cdp_port: Option<u16>, url: &str, gateway_port: u16) -> bool {
    ensure_cdp_gemini_tab_open_at(cdp_port.unwrap_or_else(resolve_cdp_port), url, gateway_port)
}

fn read_bounded_stderr(path: &Path, max_bytes: usize) -> String {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file.take(max_bytes as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Launch a dedicated, sanctioned ACP-ready Chrome/Chromium window using an isolated
/// non-default `--user-data-dir` (defaulting to `<XDG_DATA_HOME|~/.local/share>/ai-personas/chrome-acp-profile`,
/// never touching OS default Chrome profile directories rejected by Chrome 136–159),
/// enabling CDP on the resolved loopback port (`resolve_cdp_port()`) and auto-loading the
/// MV3 `gemini-acp-bridge` extension via CDP `Extensions.loadUnpacked` when available.
pub fn launch_acp_ready_chrome(
    workspace_root: Option<&std::path::Path>,
    gateway_port: u16,
) -> Result<BrowserLaunchOutcome, String> {
    let url = format!(
        "{GEMINI_TASKS_URL}#ap_mode=task&ap_surface=gemini_web_tasks&ap_port={gateway_port}"
    );
    if let Some(live_cdp_url) = super::workcell::detect_live_chrome_cdp_url() {
        let browser = super::mcp_gateway::probe_chrome_cdp_version(&live_cdp_url)
            .unwrap_or_else(|| "Chrome DevTools".to_owned());
        let live_port = extract_loopback_cdp_port(&live_cdp_url).unwrap_or_else(resolve_cdp_port);
        let cdp_http_url = format!("http://127.0.0.1:{live_port}");
        let ws_fallback = live_cdp_url
            .starts_with("ws://")
            .then_some(live_cdp_url.as_str());
        if let Some(ext_dir) = resolve_browser_acp_extension_dir(workspace_root) {
            spawn_cdp_load_unpacked_extension_helper(&ext_dir, &cdp_http_url, ws_fallback);
        }
        if !ensure_cdp_gemini_tab_open(Some(live_port), &url, gateway_port) {
            if let Some(ws_url) = ws_fallback {
                let _ = cdp_ws_create_target_background(
                    ws_url,
                    &url,
                    std::time::Duration::from_millis(400),
                );
            }
        }
        let launcher = format!("cdp-reuse ({browser} @ {live_cdp_url})");
        return if is_running_in_container() {
            Ok(BrowserLaunchOutcome::ContainerBrowserLaunched { url, launcher })
        } else {
            Ok(BrowserLaunchOutcome::SystemBrowserLaunched { url, launcher })
        };
    }
    #[cfg(target_os = "linux")]
    {
        sync_linux_custom_cas_to_nssdb();
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
        if !has_active_display(display.as_deref(), wayland.as_deref()) {
            return Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                url,
                reason: "no active DISPLAY or WAYLAND_DISPLAY environment variable".to_owned(),
            });
        }
        let has_live_socket = display.as_deref().is_some_and(is_x11_display_live)
            || wayland
                .as_deref()
                .is_some_and(|w| is_wayland_display_live(w, xdg_runtime.as_deref()));
        if !has_live_socket {
            return Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                url,
                reason: "DISPLAY/WAYLAND_DISPLAY is set, but no live X11 or Wayland socket exists"
                    .to_owned(),
            });
        }
    }

    let bin = find_chromium_browser_binary().ok_or_else(|| {
        "no Chrome or Chromium binary found in PATH or standard installation paths".to_owned()
    })?;
    let (profile_dir, redirected_from_default) = acp_chrome_profile_dir_checked();
    crate::platform::create_private_dir_all(&profile_dir).map_err(|e| {
        format!(
            "failed to create dedicated ACP Chrome profile directory '{}': {e}",
            profile_dir.display()
        )
    })?;

    let cdp_port = resolve_cdp_port();
    let cdp_http_url = format!("http://127.0.0.1:{cdp_port}");
    let in_container = is_running_in_container();
    let mut args = vec![
        format!("--user-data-dir={}", profile_dir.display()),
        "--remote-debugging-address=127.0.0.1".to_owned(),
        format!("--remote-debugging-port={cdp_port}"),
        "--enable-unsafe-extension-debugging".to_owned(),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
    ];
    if in_container {
        args.push("--no-sandbox".to_owned());
        args.push("--disable-dev-shm-usage".to_owned());
        args.push("--disable-gpu".to_owned());
    }
    args.push(url.clone());

    let bin_name = bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chrome")
        .to_owned();
    let stderr_file = tempfile::Builder::new()
        .prefix("ai-personas-chrome-stderr-")
        .suffix(".log")
        .tempfile()
        .ok();
    let stderr_stdio = stderr_file
        .as_ref()
        .and_then(|f| f.as_file().try_clone().ok())
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    let mut cmd = Command::new(&bin);
    configure_no_window(&mut cmd);
    crate::platform::configure_process_group(&mut cmd);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ACP Chrome launcher '{bin_name}': {e}"))?;

    let ready_deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
    let mut cdp_ready = false;
    let mut exited_status: Option<std::process::ExitStatus> = None;
    while std::time::Instant::now() < ready_deadline {
        if matches!(
            cdp_loopback_http_request(
                cdp_port,
                "GET",
                "/json/version",
                std::time::Duration::from_millis(200),
            ),
            Some((200, _))
        ) {
            cdp_ready = true;
            break;
        }
        if let Ok(Some(st)) = child.try_wait() {
            exited_status = Some(st);
            if matches!(
                cdp_loopback_http_request(
                    cdp_port,
                    "GET",
                    "/json/version",
                    std::time::Duration::from_millis(200),
                ),
                Some((200, _))
            ) {
                cdp_ready = true;
            }
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    if !cdp_ready {
        if exited_status.is_none() {
            crate::platform::kill_process_tree(&mut child);
            let _ = child.wait();
        }
        let stderr_text = stderr_file
            .as_ref()
            .map(|f| read_bounded_stderr(f.path(), 8192))
            .unwrap_or_default();
        let stderr_low = stderr_text.to_ascii_lowercase();
        let redirect_note = redirected_from_default
            .as_ref()
            .map(|orig| {
                format!(
                    " (redirected from OS default Chrome directory '{}' to '{}')",
                    orig.display(),
                    profile_dir.display()
                )
            })
            .unwrap_or_default();
        if stderr_low.contains("non-default data directory")
            || stderr_low.contains("requires a non-default")
        {
            return Err(format!(
                "{bin_name} rejected --remote-debugging-port={cdp_port} because Chrome 136+ requires a non-default --user-data-dir (attempted '{}'{redirect_note}). Unset AI_PERSONAS_CHROME_USER_DATA_DIR or point it to an isolated directory such as '{}'.",
                profile_dir.display(),
                default_acp_chrome_profile_dir().display()
            ));
        }
        if stderr_low.contains("existing browser session")
            || stderr_low.contains("opening in existing")
            || stderr_low.contains("created new window in existing")
        {
            return Err(format!(
                "{bin_name} handed off to an already-running browser window using profile '{}' without CDP enabled on {cdp_http_url}{redirect_note}. Close that Chrome window first, set AI_PERSONAS_CHROME_USER_DATA_DIR to a fresh directory, or connect the Chrome MV3 ACP extension.",
                profile_dir.display()
            ));
        }
        let exit_note = exited_status
            .map(|st| format!(" (process exited with {st})"))
            .unwrap_or_default();
        let excerpt = if stderr_text.is_empty() {
            String::new()
        } else {
            let clipped: String = stderr_text.chars().take(400).collect();
            format!(" Stderr: {clipped}")
        };
        return Err(format!(
            "{bin_name} did not bind Chrome DevTools CDP at {cdp_http_url}/json/version within 2.5s using profile '{}'{exit_note}{redirect_note}.{excerpt}",
            profile_dir.display(),
        ));
    }

    if exited_status.is_none() {
        reap_child_in_background(child);
    }

    if let Some(ext_dir) = resolve_browser_acp_extension_dir(workspace_root) {
        spawn_cdp_load_unpacked_extension_helper(&ext_dir, &cdp_http_url, None);
    }

    let mut launcher = format!(
        "{bin_name} (cdp:{cdp_port}, profile:{})",
        profile_dir.display()
    );
    if let Some(ref orig_default) = redirected_from_default {
        launcher.push_str(&format!(
            "; redirected from default profile {}",
            orig_default.display()
        ));
    }

    if in_container {
        Ok(BrowserLaunchOutcome::ContainerBrowserLaunched { url, launcher })
    } else {
        Ok(BrowserLaunchOutcome::SystemBrowserLaunched { url, launcher })
    }
}

/// Open `chrome://extensions` directly in the detected Chrome/Chromium binary
/// (bypassing `validate_handoff_url` and `xdg-open`, which reject `chrome://` URLs).
pub fn open_chrome_extensions_page() -> Result<BrowserLaunchOutcome, String> {
    const EXTENSIONS_URL: &str = "chrome://extensions";
    #[cfg(target_os = "linux")]
    {
        sync_linux_custom_cas_to_nssdb();
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
        if !has_active_display(display.as_deref(), wayland.as_deref()) {
            return Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                url: EXTENSIONS_URL.to_owned(),
                reason: "no active DISPLAY or WAYLAND_DISPLAY environment variable".to_owned(),
            });
        }
        let has_live_socket = display.as_deref().is_some_and(is_x11_display_live)
            || wayland
                .as_deref()
                .is_some_and(|w| is_wayland_display_live(w, xdg_runtime.as_deref()));
        if !has_live_socket {
            return Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                url: EXTENSIONS_URL.to_owned(),
                reason: "DISPLAY/WAYLAND_DISPLAY is set, but no live X11 or Wayland socket exists"
                    .to_owned(),
            });
        }
    }

    let bin = find_chromium_browser_binary().ok_or_else(|| {
        "no Chrome or Chromium binary found in PATH or standard installation paths".to_owned()
    })?;
    let in_container = is_running_in_container();
    let mut args = vec![
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
    ];
    if in_container {
        args.push("--no-sandbox".to_owned());
        args.push("--disable-dev-shm-usage".to_owned());
        args.push("--disable-gpu".to_owned());
    }
    args.push(EXTENSIONS_URL.to_owned());

    let launcher = bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chrome")
        .to_owned();
    let mut cmd = Command::new(&bin);
    cmd.args(&args);
    spawn_detached(&mut cmd)?;

    if in_container {
        Ok(BrowserLaunchOutcome::ContainerBrowserLaunched {
            url: EXTENSIONS_URL.to_owned(),
            launcher,
        })
    } else {
        Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
            url: EXTENSIONS_URL.to_owned(),
            launcher,
        })
    }
}

fn reap_child_in_background(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name("browser-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn spawn_detached(cmd: &mut Command) -> Result<(), String> {
    configure_no_window(cmd);
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn browser launcher: {e}"))?;
    reap_child_in_background(child);
    Ok(())
}

pub fn warm_or_launch_system_browser(url: &str) -> Result<BrowserLaunchOutcome, String> {
    warm_or_launch_system_browser_with_companion(url, None)
}

pub fn warm_or_launch_system_browser_with_companion(
    url: &str,
    companion_url: Option<&str>,
) -> Result<BrowserLaunchOutcome, String> {
    let validated = validate_handoff_url(url)?.to_string();
    let companion_validated = companion_url.and_then(validate_loopback_companion_url);
    let mut all_urls = vec![validated.clone()];
    if let Some(ref comp) = companion_validated {
        all_urls.push(comp.clone());
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(&validated);
        spawn_detached(&mut cmd)?;
        if let Some(ref comp) = companion_validated {
            let mut comp_cmd = Command::new("open");
            comp_cmd.arg(comp);
            let _ = spawn_detached(&mut comp_cmd);
        }
        return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
            url: validated,
            launcher: "open".to_owned(),
        });
    }

    #[cfg(target_os = "windows")]
    {
        let (prog, args) = windows_url_launch_args(&validated);
        let mut cmd = Command::new(prog);
        cmd.args(&args);
        if spawn_detached(&mut cmd).is_ok() {
            if let Some(ref comp) = companion_validated {
                let (c_prog, c_args) = windows_url_launch_args(comp);
                let mut comp_cmd = Command::new(c_prog);
                comp_cmd.args(&c_args);
                let _ = spawn_detached(&mut comp_cmd);
            }
            return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
                url: validated,
                launcher: "rundll32 url.dll,FileProtocolHandler".to_owned(),
            });
        }
        if let Some(bin) = find_chromium_browser_binary() {
            let launcher = bin
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("chrome")
                .to_owned();
            let mut direct = Command::new(&bin);
            direct
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .args(&all_urls);
            spawn_detached(&mut direct)?;
            return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
                url: validated,
                launcher,
            });
        }
        return Err("failed to spawn Windows browser launcher via rundll32 or Chromium".to_owned());
    }

    #[cfg(target_os = "linux")]
    {
        sync_linux_custom_cas_to_nssdb();
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
        let has_live_socket = display.as_deref().is_some_and(is_x11_display_live)
            || wayland
                .as_deref()
                .is_some_and(|w| is_wayland_display_live(w, xdg_runtime.as_deref()));
        let in_container = is_running_in_container();
        let xdg_open = find_in_path(&["xdg-open"]);
        let browser_bin = find_in_path(&[
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "firefox",
        ]);

        match plan_linux_launch(
            display.as_deref(),
            wayland.as_deref(),
            has_live_socket,
            xdg_open.is_some(),
            browser_bin.clone(),
        ) {
            LinuxLaunchPlan::XdgOpen => {
                if all_urls.len() > 1 {
                    if let Some(ref bin) = browser_bin {
                        let launcher = bin
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("browser")
                            .to_owned();
                        let args = browser_launch_args_multi(bin, &all_urls, in_container);
                        let mut direct = Command::new(bin);
                        direct.args(&args);
                        if spawn_detached(&mut direct).is_ok() {
                            return Ok(BrowserLaunchOutcome::ContainerBrowserLaunched {
                                url: validated,
                                launcher,
                            });
                        }
                    }
                }
                let xdg_bin = xdg_open.unwrap_or_else(|| PathBuf::from("xdg-open"));
                let mut cmd = Command::new(&xdg_bin);
                cmd.arg(&validated);
                if spawn_detached(&mut cmd).is_ok() {
                    if let Some(ref comp) = companion_validated {
                        let mut comp_cmd = Command::new(&xdg_bin);
                        comp_cmd.arg(comp);
                        let _ = spawn_detached(&mut comp_cmd);
                    }
                    return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
                        url: validated,
                        launcher: "xdg-open".to_owned(),
                    });
                }
                if let Some(bin) = browser_bin {
                    let launcher = bin
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("browser")
                        .to_owned();
                    let args = browser_launch_args_multi(&bin, &all_urls, in_container);
                    let mut fallback = Command::new(&bin);
                    fallback.args(&args);
                    if spawn_detached(&mut fallback).is_ok() {
                        return Ok(BrowserLaunchOutcome::ContainerBrowserLaunched {
                            url: validated,
                            launcher,
                        });
                    }
                }
                Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                    url: validated,
                    reason: "xdg-open failed and no working browser fallback could be launched".to_owned(),
                })
            }
            LinuxLaunchPlan::DirectBrowser(bin) => {
                let launcher = bin
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("browser")
                    .to_owned();
                let args = browser_launch_args_multi(&bin, &all_urls, in_container);
                let mut cmd = Command::new(&bin);
                cmd.args(&args);
                match spawn_detached(&mut cmd) {
                    Ok(()) => Ok(BrowserLaunchOutcome::ContainerBrowserLaunched {
                        url: validated,
                        launcher,
                    }),
                    Err(err) => Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                        url: validated,
                        reason: err,
                    }),
                }
            }
            LinuxLaunchPlan::HeadlessManual { reason } => {
                Ok(BrowserLaunchOutcome::HeadlessManualUrl {
                    url: validated,
                    reason,
                })
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Ok(BrowserLaunchOutcome::HeadlessManualUrl {
            url: validated,
            reason: "unsupported OS for automatic browser launch; open URL manually".to_owned(),
        })
    }
}

pub fn warm_or_launch_surface(surface: SurfaceTarget) -> Result<BrowserLaunchOutcome, String> {
    let url = if surface.is_gemini() {
        surface.build_acp_launch_url(None, Some(surface.default_mode()), None, None)
    } else {
        surface.url().to_owned()
    };
    warm_or_launch_system_browser(&url)
}

pub fn warm_or_launch_surface_with_companion(
    surface: SurfaceTarget,
    companion_url: Option<&str>,
) -> Result<BrowserLaunchOutcome, String> {
    let url = if surface.is_gemini() {
        surface.build_acp_launch_url(None, Some(surface.default_mode()), None, None)
    } else {
        surface.url().to_owned()
    };
    warm_or_launch_system_browser_with_companion(&url, companion_url)
}

pub fn warm_or_launch_surface_for_task(
    surface: SurfaceTarget,
    task_id: &str,
    mode: &str,
    gateway_port: Option<u16>,
    model: Option<&str>,
    companion_url: Option<&str>,
) -> Result<BrowserLaunchOutcome, String> {
    let launch_url = surface.build_acp_launch_url(
        Some(task_id),
        Some(mode),
        gateway_port,
        model,
    );
    warm_or_launch_system_browser_with_companion(&launch_url, companion_url)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StagedWebTaskReceipt {
    pub dispatch: DispatchedTaskReceipt,
    pub seed: AtomicTicketSeed,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserLaunchOutcome>,
}

#[allow(clippy::too_many_arguments)]
pub fn stage_web_surface_task(
    store: &mut Store,
    work: &str,
    actor: &str,
    invocation: &str,
    surface: SurfaceTarget,
    brief: &str,
    expected_output: Option<String>,
    open_browser: bool,
) -> NeuralResult<StagedWebTaskReceipt> {
    let brief_trimmed = brief.trim();
    if brief_trimmed.is_empty() {
        return Err(failure("delegated web task brief must not be empty"));
    }
    let input = WorkcellDispatchInput {
        surface: surface.surface_key().to_owned(),
        title: None,
        brief: brief_trimmed.to_owned(),
        expected_output,
        lease_ttl_secs: None,
        confidential_workspace: false,
        mode: Some(surface.default_mode().to_owned()),
        model: None,
        parent_task_id: None,
    };
    let (dispatch, seed) = store.transaction(|tx| {
        let dispatch = workcell::dispatch_task(tx, work, actor, invocation, None, &input)?;
        let seed = AtomicTicketSeed::build(&dispatch.task_id, actor, surface, brief_trimmed)
            .map_err(failure)?;
        Ok((dispatch, seed))
    })?;
    let browser = if open_browser {
        Some(warm_or_launch_surface(surface).map_err(failure)?)
    } else {
        None
    };
    Ok(StagedWebTaskReceipt {
        dispatch,
        seed,
        browser,
    })
}

pub fn ingest_inbound_envelope(
    store: &mut Store,
    raw_envelope_json: &str,
    lease_token: &str,
) -> NeuralResult<TaskCompletionReceipt> {
    let envelope = AtomicTicketSeed::parse_and_verify_envelope(raw_envelope_json).map_err(failure)?;
    if envelope.task_id.trim().is_empty() || envelope.actor.trim().is_empty() {
        return Err(failure("inbound ApEnvelopeV1 task_id and actor must not be empty"));
    }
    if envelope.direction != ENVELOPE_DIRECTION_INBOUND {
        return Err(failure(format!(
            "expected inbound ApEnvelopeV1 direction '{}', got '{}'",
            ENVELOPE_DIRECTION_INBOUND, envelope.direction
        )));
    }
    let summary = envelope.body.trim();
    if summary.is_empty() {
        return Err(failure("inbound ApEnvelopeV1 body must not be empty"));
    }
    let artifact = json!({
        "kind": "ap_envelope_v1",
        "schema": envelope.schema,
        "direction": envelope.direction,
        "actor": envelope.actor,
        "sha256": envelope.sha256,
    });
    let artifacts = [artifact];
    store.transaction(|tx| {
        let row: Option<(String, String)> = rusqlite::OptionalExtension::optional(
            tx.query_row(
                "SELECT actor, status FROM delegated_tasks WHERE task_id=?1",
                rusqlite::params![envelope.task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ),
        )?;
        let Some((expected_actor, status)) = row else {
            return Err(failure(format!("unknown delegated task '{}'", envelope.task_id)));
        };
        if envelope.actor != expected_actor {
            return Err(failure(format!(
                "inbound ApEnvelopeV1 actor '{}' does not match task owner '{}'",
                envelope.actor, expected_actor
            )));
        }
        if matches!(
            status.as_str(),
            "completed" | "failed" | "cancelled" | "uncertain"
        ) {
            return Err(failure(format!(
                "replayed or late ApEnvelopeV1 rejected for task '{}' in terminal state '{}'",
                envelope.task_id, status
            )));
        }
        workcell::complete_task_via_mcp(tx, &envelope.task_id, lease_token, summary, &artifacts)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_default_chrome_user_data_dir_detects_default_trailing_slash_symlink_and_allows_non_default()
    {
        let Some(home) = crate::platform::home_dir() else {
            return;
        };
        let default_linux = home.join(".config").join("google-chrome");
        assert!(is_default_chrome_user_data_dir(&default_linux));
        assert!(is_default_chrome_user_data_dir(&home.join(".config").join("chromium")));
        assert!(is_default_chrome_user_data_dir(
            &home.join("Library").join("Application Support").join("Google").join("Chrome")
        ));

        // Trailing slash and lexical `..` traversal resolving to default profile dir.
        let with_trailing = PathBuf::from(format!("{}/", default_linux.display()));
        assert!(is_default_chrome_user_data_dir(&with_trailing));
        let with_parent_hop = home
            .join(".config")
            .join("other-dir")
            .join("..")
            .join("google-chrome");
        assert!(is_default_chrome_user_data_dir(&with_parent_hop));

        // Non-default profile paths must be allowed.
        let acp_default = default_acp_chrome_profile_dir();
        assert!(!is_default_chrome_user_data_dir(&acp_default));
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom_dir = tmp.path().join("custom-acp-chrome");
        std::fs::create_dir_all(&custom_dir).expect("create custom_dir");
        assert!(!is_default_chrome_user_data_dir(&custom_dir));

        // Symlink pointing to the OS default Chrome user-data-dir must be detected.
        #[cfg(unix)]
        {
            let link_path = tmp.path().join("chrome-default-link");
            std::os::unix::fs::symlink(&default_linux, &link_path).expect("symlink");
            assert!(is_default_chrome_user_data_dir(&link_path));
        }
    }

    #[test]
    fn acp_chrome_profile_dir_checked_redirects_default_and_preserves_custom_paths() {
        let fallback = default_acp_chrome_profile_dir();

        // Unset env var uses the isolated default profile without redirection.
        let (dir, redirected) = acp_chrome_profile_dir_checked_from(None);
        assert_eq!(dir, fallback);
        assert!(redirected.is_none());

        // Custom non-default path is accepted as-is (with `~/` expansion).
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom = tmp.path().join("my-acp-profile");
        let (dir, redirected) =
            acp_chrome_profile_dir_checked_from(Some(&custom.to_string_lossy()));
        assert_eq!(dir, custom);
        assert!(redirected.is_none());

        if let Some(home) = crate::platform::home_dir() {
            let (expanded, redirected) =
                acp_chrome_profile_dir_checked_from(Some("~/custom-acp-browser-profile"));
            assert_eq!(expanded, home.join("custom-acp-browser-profile"));
            assert!(redirected.is_none());

            // Default Chrome profile directory via `~/` or absolute path is redirected safely.
            let default_linux = home.join(".config").join("google-chrome");
            let (dir, redirected) =
                acp_chrome_profile_dir_checked_from(Some("~/.config/google-chrome/"));
            assert_eq!(dir, fallback);
            assert_eq!(redirected, Some(home.join(".config").join("google-chrome")));

            let (dir_abs, redirected_abs) =
                acp_chrome_profile_dir_checked_from(Some(&default_linux.to_string_lossy()));
            assert_eq!(dir_abs, fallback);
            assert_eq!(redirected_abs, Some(default_linux.clone()));

            #[cfg(unix)]
            {
                let link_path = tmp.path().join("default-chrome-symlink");
                std::os::unix::fs::symlink(&default_linux, &link_path).expect("symlink");
                let (dir_link, redirected_link) =
                    acp_chrome_profile_dir_checked_from(Some(&link_path.to_string_lossy()));
                assert_eq!(dir_link, fallback);
                assert_eq!(redirected_link, Some(link_path));
            }
        }
    }

    #[test]
    fn resolve_cdp_port_from_parses_loopback_urls_and_defaults_to_9222() {
        assert_eq!(resolve_cdp_port_from(None), 9222);
        assert_eq!(resolve_cdp_port_from(Some("")), 9222);
        assert_eq!(resolve_cdp_port_from(Some("http://127.0.0.1:9333")), 9333);
        assert_eq!(
            resolve_cdp_port_from(Some("ws://localhost:9444/devtools/browser/abc")),
            9444
        );
        assert_eq!(resolve_cdp_port_from(Some("http://[::1]:9555")), 9555);
        assert_eq!(resolve_cdp_port_from(Some("http://127.0.0.1")), 9222);
        assert_eq!(resolve_cdp_port_from(Some("http://example.com:9666")), 9222);
    }

    #[test]
    fn validate_handoff_url_rejects_userinfo_private_ips_and_metacharacters() {
        // Valid public URLs including standard &/% query and ACP hash parameters are accepted.
        let acp_url = SurfaceTarget::GeminiTasks.build_acp_launch_url(
            Some("task-123"),
            Some("task"),
            Some(18090),
            Some("gemini-2.5-pro"),
        );
        let parsed = validate_handoff_url(&acp_url).expect("ACP launch URL must be accepted");
        assert_eq!(parsed.scheme(), "https");
        assert!(validate_handoff_url("https://example.com/path?a=1&b=hello%20world#frag&x=2").is_ok());

        // Userinfo credentials must be rejected.
        for bad in [
            "https://user:pass@example.com/app",
            "https://token@example.com/app",
            "http://admin:@example.com/",
        ] {
            let err = validate_handoff_url(bad).expect_err(&format!("expected userinfo reject: {bad}"));
            assert!(err.contains("userinfo"), "unexpected error for {bad}: {err}");
        }

        // Loopback, private, and cloud metadata addresses must be rejected.
        for bad in [
            "http://127.0.0.1:9222/json/version",
            "http://localhost:18090/mcp",
            "http://sub.localhost/test",
            "http://[::1]:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/admin",
            "http://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(
                validate_handoff_url(bad).is_err(),
                "expected private/loopback host rejection for {bad}"
            );
        }

        // Control characters, whitespace, and dangerous shell metacharacters must be rejected.
        for bad in [
            "https://example.com/a|calc",
            "https://example.com/a^b",
            "https://example.com/`id`",
            "https://example.com/\"quoted\"",
            "https://example.com/<tag>",
            "https://example.com/foo\\bar",
            "https://example.com/a\r\nb",
            "https://example.com/a\tb",
            "https://example.com/a\0b",
            "https://example.com/has space",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            assert!(
                validate_handoff_url(bad).is_err(),
                "expected rejection for unsafe URL {bad:?}"
            );
        }
    }

    #[test]
    fn windows_url_launch_args_avoids_cmd_and_preserves_ampersands() {
        let url = "https://gemini.google.com/app#ap_task=t1&ap_mode=task&ap_surface=gemini_web_tasks&x=%25TEMP%25";
        let (prog, args) = windows_url_launch_args(url);
        assert_eq!(prog, "rundll32");
        assert_ne!(prog, "cmd");
        assert_eq!(args[0], "url.dll,FileProtocolHandler");
        assert_eq!(args[1], url);
    }

    #[test]
    fn validate_loopback_companion_url_enforces_path_boundary_and_no_userinfo() {
        assert!(validate_loopback_companion_url("http://127.0.0.1:18090/workcell").is_some());
        assert!(validate_loopback_companion_url("http://127.0.0.1:18090/workcell/panel?x=1").is_some());
        assert!(validate_loopback_companion_url("http://[::1]:18090/workcell").is_some());
        assert!(validate_loopback_companion_url("http://127.0.0.1:18090/workcell_evil").is_none());
        assert!(validate_loopback_companion_url("http://user:pass@127.0.0.1:18090/workcell").is_none());
        assert!(validate_loopback_companion_url("http://example.com/workcell").is_none());
        assert!(validate_loopback_companion_url("https://127.0.0.1:18090/workcell").is_none());
        assert!(validate_loopback_companion_url("http://127.0.0.1:18090/workcell\r\nX-Test: 1").is_none());
    }

    #[test]
    fn percent_encode_cdp_new_tab_url_encodes_fragment_and_delimiters() {
        let encoded = percent_encode_cdp_new_tab_url(
            "https://gemini.google.com/app#ap_mode=task&ap_port=18090",
        )
        .expect("valid URL encodes");
        assert_eq!(
            encoded,
            "https%3A%2F%2Fgemini.google.com%2Fapp%23ap_mode%3Dtask%26ap_port%3D18090"
        );
        assert!(!encoded.contains('#'));
        assert!(!encoded.contains('&'));
        assert!(!encoded.contains(' '));
        assert!(percent_encode_cdp_new_tab_url("http://127.0.0.1:9222/").is_err());
        assert!(percent_encode_cdp_new_tab_url("https://u:p@example.com/").is_err());
    }

    #[test]
    fn browser_acp_bootstrap_prompt_with_stance_injects_readonly_owner_stance() {
        let base = format_browser_acp_bootstrap_prompt(
            "wc_12345678",
            "kai",
            "gemini_web_tasks",
            "task",
            None,
            &[],
            "Audit parser edge cases.",
            Some("reports/audit.md"),
        );
        assert!(!base.contains("Owner Persona Stance (read-only):"));

        let with_stance = format_browser_acp_bootstrap_prompt_with_stance(
            "wc_12345678",
            "kai",
            "gemini_web_tasks",
            "task",
            None,
            &[],
            "Audit parser edge cases.",
            Some("reports/audit.md"),
            Some("Kai (epoch 2); dominant_poles: rigor (+0.85); restrained_poles: warmth (-0.40)"),
        );
        assert!(with_stance.contains("Owner Persona Stance (read-only):"));
        assert!(with_stance.contains("Kai (epoch 2)"));
        assert!(with_stance.contains("dominant_poles: rigor (+0.85)"));
        assert!(with_stance.contains("within 2–4 turns"));
    }

    #[test]
    fn gemini_web_agent_prompts_instruct_live_browser_actions_without_turn_cap() {
        let atomic = format_atomic_prompt_with_mode("wc_agent_1", "agent", None);
        assert!(
            atomic.contains("live interactive web navigation"),
            "agent atomic prompt should instruct interactive browser actions: {atomic}"
        );
        assert!(
            atomic.contains("login walls, CAPTCHAs"),
            "agent atomic prompt should instruct clean wall reporting: {atomic}"
        );
        assert!(
            !atomic.contains("research and reasoning"),
            "agent atomic prompt must not frame agent mode as text-only research and reasoning: {atomic}"
        );

        let bootstrap = format_browser_acp_bootstrap_prompt_with_stance(
            "wc_agent_1",
            "kai",
            "gemini_web_agent",
            "agent",
            None,
            &[],
            "Visit the research forum and inspect the live thread.",
            Some("Verified thread observations"),
            None,
        );
        assert!(
            bootstrap.contains("Interactive Browser Agent mode"),
            "agent bootstrap prompt should use interactive browser agent guidance: {bootstrap}"
        );
        assert!(
            bootstrap.contains("Respect login walls, CAPTCHAs"),
            "agent bootstrap prompt should respect login/CAPTCHA walls: {bootstrap}"
        );
        assert!(
            !bootstrap.contains("finalize promptly via `personas_complete_task` within 2–4 turns"),
            "agent bootstrap prompt must not cap agent mode to 2-4 turns: {bootstrap}"
        );

        // Surface `gemini_web_agent` triggers interactive guidance even if mode defaults or varies.
        let by_surface = format_browser_acp_bootstrap_prompt(
            "wc_agent_2",
            "kai",
            "gemini_web_agent",
            "task",
            None,
            &[],
            "Navigate the app.",
            None,
        );
        assert!(by_surface.contains("Interactive Browser Agent mode"));

        // Non-agent modes (`task`, `chat`, `notebook`) keep original prompts intact.
        let chat_atomic = format_atomic_prompt_with_mode("wc_chat_1", "chat", None);
        assert!(chat_atomic.contains("Chat planning mode"));
        let notebook_atomic = format_atomic_prompt_with_mode("wc_nb_1", "notebook", None);
        assert!(notebook_atomic.contains("Notebook synthesis mode"));
        let task_atomic = format_atomic_prompt_with_mode("wc_task_1", "task", None);
        assert!(task_atomic.contains("switch to Task mode"));
    }
}
