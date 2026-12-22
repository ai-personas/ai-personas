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
pub const CLAUDE_WEB_URL: &str = "https://claude.ai/new";
pub const CHATGPT_WEB_URL: &str = "https://chatgpt.com/";

pub const ENVELOPE_DIRECTION_OUTBOUND: &str = "host_to_workcell";
pub const ENVELOPE_DIRECTION_INBOUND: &str = "workcell_to_host";

/// Supported authenticated web surfaces for ToS-clean warm-browser handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceTarget {
    GeminiTasks,
    ClaudeWeb,
    ChatGptWeb,
}

impl SurfaceTarget {
    pub const fn url(self) -> &'static str {
        match self {
            Self::GeminiTasks => GEMINI_TASKS_URL,
            Self::ClaudeWeb => CLAUDE_WEB_URL,
            Self::ChatGptWeb => CHATGPT_WEB_URL,
        }
    }

    pub const fn surface_key(self) -> &'static str {
        match self {
            Self::GeminiTasks => "gemini_web_tasks",
            Self::ClaudeWeb => "claude_web",
            Self::ChatGptWeb => "chatgpt_web",
        }
    }

    pub fn from_surface_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "gemini_web_tasks" | "gemini_tasks" | "gemini" => Some(Self::GeminiTasks),
            "claude_web" | "claude" => Some(Self::ClaudeWeb),
            "chatgpt_web" | "chatgpt" => Some(Self::ChatGptWeb),
            _ => None,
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

        let prompt = format_atomic_prompt(task_id);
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
    format!(
        "@AI-Personas Claim delegated task {task_id}, switch to Task mode, execute all steps, consult via personas_consult_persona on open decisions, and submit outputs via personas_complete_task."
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

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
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

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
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

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_running_in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || crate::platform::effective_uid() == 0
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn browser_launch_args(bin: &std::path::Path, url: &str, in_container: bool) -> Vec<String> {
    let name = bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_chromium = name.contains("chrom") || name.contains("brave") || name.contains("edge");
    let mut args = Vec::new();
    if is_chromium && in_container {
        args.push("--no-sandbox".to_owned());
        args.push("--disable-dev-shm-usage".to_owned());
        args.push("--disable-gpu".to_owned());
    }
    args.push(url.to_owned());
    args
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum LinuxLaunchPlan {
    XdgOpen,
    DirectBrowser(PathBuf),
    HeadlessManual { reason: String },
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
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

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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
    let validated = validate_handoff_url(url)?.to_string();

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(&validated);
        spawn_detached(&mut cmd)?;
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
        return Ok(BrowserLaunchOutcome::SystemBrowserLaunched {
            url: validated,
            launcher: "cmd /C start".to_owned(),
        });
    }

    #[cfg(target_os = "linux")]
    {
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
                let mut cmd = Command::new(xdg_open.unwrap_or_else(|| PathBuf::from("xdg-open")));
                cmd.arg(&validated);
                if spawn_detached(&mut cmd).is_ok() {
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
                    let args = browser_launch_args(&bin, &validated, in_container);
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
                let args = browser_launch_args(&bin, &validated, in_container);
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
    warm_or_launch_system_browser(surface.url())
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
        brief: brief_trimmed.to_owned(),
        expected_output,
        lease_ttl_secs: None,
        confidential_workspace: false,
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
        if matches!(status.as_str(), "completed" | "cancelled" | "uncertain") {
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
    fn atomic_ticket_seed_and_envelope_round_trip() {
        let seed = AtomicTicketSeed::build(
            "wc_deadbeef01020304",
            "researcher",
            SurfaceTarget::GeminiTasks,
            "Audit Q4 report metrics",
        )
        .expect("seed should build");
        assert!(!seed.prompt.contains('\n'));
        assert_eq!(seed.target_url, GEMINI_TASKS_URL);
        let json = seed.envelope_json().expect("serialize");
        let parsed = AtomicTicketSeed::parse_and_verify_envelope(&json).expect("verify");
        assert_eq!(parsed.task_id, "wc_deadbeef01020304");
    }

    #[test]
    fn linux_launch_plan_handles_headless_and_container_fallbacks() {
        assert_eq!(
            plan_linux_launch(None, None, false, true, Some(PathBuf::from("/usr/bin/chromium"))),
            LinuxLaunchPlan::HeadlessManual {
                reason: "no active DISPLAY or WAYLAND_DISPLAY environment variable".to_owned(),
            }
        );
        assert_eq!(
            plan_linux_launch(Some(":99"), None, false, true, Some(PathBuf::from("/usr/bin/chromium"))),
            LinuxLaunchPlan::HeadlessManual {
                reason: "DISPLAY/WAYLAND_DISPLAY is set, but no live X11 or Wayland socket exists".to_owned(),
            }
        );
        assert_eq!(
            plan_linux_launch(Some(":99"), None, true, false, Some(PathBuf::from("/usr/bin/chromium"))),
            LinuxLaunchPlan::DirectBrowser(PathBuf::from("/usr/bin/chromium"))
        );
    }

    #[test]
    fn browser_launch_args_only_add_safe_container_flags_for_chromium() {
        let chrom = browser_launch_args(std::path::Path::new("/usr/bin/chromium"), GEMINI_TASKS_URL, true);
        assert!(chrom.contains(&"--no-sandbox".to_owned()));
        assert!(chrom.contains(&"--disable-dev-shm-usage".to_owned()));
        assert!(!chrom.contains(&"--ignore-certificate-errors".to_owned()));
        let firefox = browser_launch_args(std::path::Path::new("/usr/bin/firefox"), CLAUDE_WEB_URL, true);
        assert_eq!(firefox, vec![CLAUDE_WEB_URL.to_owned()]);
    }

    #[test]
    fn ingest_inbound_envelope_blocks_actor_spoof_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path(), |_| Ok(())).unwrap();
        let ts = super::super::now();
        store
            .transaction(|tx| {
                let snap = super::super::store::put_bytes(tx, "application/json", b"{}")?;
                tx.execute(
                    "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated) VALUES('inv-1', 'w-1', 'researcher', 'running', ?1, NULL, NULL, ?2, ?2)",
                    rusqlite::params![snap, ts],
                )?;
                Ok(())
            })
            .unwrap();
        let staged = stage_web_surface_task(&mut store, "w-1", "researcher", "inv-1", SurfaceTarget::GeminiTasks, "Audit metrics", None, false).unwrap();
        let spoofed = ApEnvelopeV1::issue(&staged.dispatch.task_id, "other_actor", ENVELOPE_DIRECTION_INBOUND, "Spoofed");
        assert!(ingest_inbound_envelope(&mut store, &serde_json::to_string(&spoofed).unwrap(), &staged.dispatch.lease_token).is_err());

        let valid = ApEnvelopeV1::issue(&staged.dispatch.task_id, "researcher", ENVELOPE_DIRECTION_INBOUND, "Verified output");
        let valid_json = serde_json::to_string(&valid).unwrap();
        let receipt = ingest_inbound_envelope(&mut store, &valid_json, &staged.dispatch.lease_token).unwrap();
        assert_eq!(receipt.status, "completed");
        assert!(ingest_inbound_envelope(&mut store, &valid_json, &staged.dispatch.lease_token).is_err());
    }
}
