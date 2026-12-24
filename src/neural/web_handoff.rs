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
use std::path::PathBuf;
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
            "@AI-Personas Claim delegated task {task_id} in Gemini Agent mode{model_hint}, execute multi-step autonomous research and reasoning, consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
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
    let model_note = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!(" · preferred model: `{m}`"))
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
    format!(
        "[AI-Personas Browser ACP Session]\n\
         task_id: {task_id} · owner_persona: {actor} · surface: {surface} · mode: {mode}{model_note}\n\
         You are running inside Google Gemini as an ACP-connected Delegated Workcell for Persona Studio.\n\
         Your output streams live in real time to Persona Studio. You have live bidirectional ACP/MCP tools bridged locally.\n\
         Efficiency rule: minimize round-trips — prefer `personas_workspace_list` at most once (skip it if the snapshot below is already sufficient), read only the essential files, and finalize promptly via `personas_complete_task` within 2–4 turns.\n\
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
         {files_note}{expected_note}\n\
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

fn validate_handoff_url(url: &str) -> Result<Url, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("handoff URL must not be empty".to_owned());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid handoff URL '{trimmed}': {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported handoff URL scheme '{}'; only http and https are allowed",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err(format!("handoff URL '{trimmed}' is missing a host"));
    }
    Ok(parsed)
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
    let mut parsed = reqwest::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?;
    if host != "127.0.0.1" && host != "[::1]" && host != "::1" {
        return None;
    }
    if !parsed.path().starts_with("/workcell") {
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

fn acp_chrome_profile_dir() -> PathBuf {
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

fn spawn_cdp_load_unpacked_extension_helper(ext_dir: &std::path::Path) {
    let Some(python_bin) = find_in_path(&["python3", "python"]) else {
        return;
    };
    const HELPER_PY: &str = r#"import base64, json, os, socket, struct, sys, time, urllib.parse, urllib.request
ext_dir = sys.argv[1]
deadline = time.time() + 6.0
ws_url = None
while time.time() < deadline:
    try:
        with urllib.request.urlopen("http://127.0.0.1:9222/json/version", timeout=0.6) as resp:
            if resp.status == 200:
                data = json.loads(resp.read().decode("utf-8", errors="replace"))
                ws_url = data.get("webSocketDebuggerUrl")
                if ws_url:
                    break
    except Exception:
        pass
    time.sleep(0.25)
if not ws_url:
    sys.exit(0)
def load_via_raw_ws(url, path_to_ext):
    u = urllib.parse.urlparse(url)
    host = u.hostname or "127.0.0.1"
    port = u.port or 9222
    req_path = u.path or "/"
    if u.query:
        req_path += "?" + u.query
    s = socket.create_connection((host, port), timeout=2.0)
    try:
        s.settimeout(2.0)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {req_path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode("ascii")
        s.sendall(req)
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = s.recv(4096)
            if not chunk:
                return False
            buf += chunk
        if b"101" not in buf.split(b"\r\n", 1)[0]:
            return False
        payload = json.dumps({
            "id": 1,
            "method": "Extensions.loadUnpacked",
            "params": {"path": path_to_ext},
        }).encode("utf-8")
        mask = os.urandom(4)
        n = len(payload)
        if n < 126:
            hdr = bytes([0x81, 0x80 | n])
        elif n < 65536:
            hdr = struct.pack("!BBH", 0x81, 0x80 | 126, n)
        else:
            hdr = struct.pack("!BBQ", 0x81, 0x80 | 127, n)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        s.sendall(hdr + mask + masked)
        try:
            s.recv(4096)
        except Exception:
            pass
        return True
    finally:
        s.close()
ok = False
try:
    ok = load_via_raw_ws(ws_url, ext_dir)
except Exception:
    ok = False
if not ok:
    try:
        from playwright.sync_api import sync_playwright
        with sync_playwright() as pw:
            browser = pw.chromium.connect_over_cdp("http://127.0.0.1:9222")
            cdp = browser.new_browser_cdp_session()
            cdp.send("Extensions.loadUnpacked", {"path": ext_dir})
    except Exception:
        pass
"#;
    let mut cmd = Command::new(&python_bin);
    cmd.arg("-c").arg(HELPER_PY).arg(ext_dir);
    let _ = spawn_detached(&mut cmd);
}

/// Launch a dedicated, sanctioned ACP-ready Chrome/Chromium window using an isolated
/// `<state_or_home>/.local/share/ai-personas/chrome-acp-profile` directory (never touching
/// `~/.config/google-chrome`), enabling CDP on `127.0.0.1:9222` and auto-loading the MV3
/// `gemini-acp-bridge` extension via CDP `Extensions.loadUnpacked` when available.
pub fn launch_acp_ready_chrome(
    workspace_root: Option<&std::path::Path>,
    gateway_port: u16,
) -> Result<BrowserLaunchOutcome, String> {
    let url = format!(
        "{GEMINI_TASKS_URL}#ap_mode=task&ap_surface=gemini_web_tasks&ap_port={gateway_port}"
    );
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
    let profile_dir = acp_chrome_profile_dir();
    crate::platform::create_private_dir_all(&profile_dir).map_err(|e| {
        format!(
            "failed to create dedicated ACP Chrome profile directory '{}': {e}",
            profile_dir.display()
        )
    })?;

    let in_container = is_running_in_container();
    let mut args = vec![
        format!("--user-data-dir={}", profile_dir.display()),
        "--remote-debugging-port=9222".to_owned(),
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

    let launcher = bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chrome")
        .to_owned();
    let mut cmd = Command::new(&bin);
    cmd.args(&args);
    spawn_detached(&mut cmd)?;

    if let Some(ext_dir) = resolve_browser_acp_extension_dir(workspace_root) {
        spawn_cdp_load_unpacked_extension_helper(&ext_dir);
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

fn spawn_detached(cmd: &mut Command) -> Result<(), String> {
    configure_no_window(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to spawn browser launcher: {e}"))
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
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", &validated]);
        spawn_detached(&mut cmd)?;
        if let Some(ref comp) = companion_validated {
            let mut comp_cmd = Command::new("cmd");
            comp_cmd.args(["/C", "start", "", comp]);
            let _ = spawn_detached(&mut comp_cmd);
        }
        return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
            url: validated,
            launcher: "cmd /C start".to_owned(),
        });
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
