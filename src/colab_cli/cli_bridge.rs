//! Subprocess bridge to the official `google-colab-cli` (`colab`) binary.
//!
//! Invokes only official `colab` CLI subcommands (`version`, `whoami`, `logout`,
//! `usage`, `sessions`, `new`, `stop`, `restart-kernel`, `exec`) with strict
//! timeouts, process-group cleanup, non-interactive `Stdio::null()` stdin
//! (except for interactive login flows), and zero secret leakage in errors or
//! logs.

use super::accelerators::{ColabAccelerator, ColabAuthMode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::OsString,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REQUIRED_COLAB_SCOPE: &str = "https://www.googleapis.com/auth/colaboratory";
const REQUIRED_EMAIL_SCOPE: &str = "https://www.googleapis.com/auth/userinfo.email";
const ADC_LOGIN_CMD: &str = "gcloud auth application-default login \
--scopes=openid,https://www.googleapis.com/auth/cloud-platform,\
https://www.googleapis.com/auth/userinfo.email,\
https://www.googleapis.com/auth/colaboratory";
const OAUTH_URL_PREFIX: &str = "https://accounts.google.com/o/oauth2/";

const PROBE_VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_HELP_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_AUTH_TIMEOUT: Duration = Duration::from_secs(35);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(35);
const PROBE_USAGE_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_SESSIONS_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_SESSION_TIMEOUT: Duration = Duration::from_secs(210);
const CREATE_TPU_SESSION_TIMEOUT: Duration = Duration::from_secs(210);
const DEFAULT_GPU_ASSIGN_REQ_TIMEOUT_SECS: u64 = 60;
const DEFAULT_TPU_ASSIGN_REQ_TIMEOUT_SECS: u64 = 150;
const ASSIGN_SUBPROCESS_OVERHEAD_SECS: u64 = 45;
const ADOPT_SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_SESSION_TIMEOUT: Duration = Duration::from_secs(60);
const RESTART_KERNEL_TIMEOUT: Duration = Duration::from_secs(60);
const SSH_KEYGEN_TIMEOUT: Duration = Duration::from_secs(30);
const UV_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const LOGIN_PROMPT_TIMEOUT: Duration = Duration::from_secs(35);
const LOGIN_SUBMIT_TIMEOUT: Duration = Duration::from_secs(45);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const FATAL_TRACEBACK_HANG_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_WS_REQUEST_TIMEOUT_SECS: &str = "45";
const BRIDGE_WS_REQUEST_TIMEOUT_SECS: &str = "15";

const SMALL_OUTPUT_CAP: u64 = 4 * 1024 * 1024;
const EXEC_OUTPUT_CAP: u64 = 16 * 1024 * 1024;
const LOGIN_STREAM_CAP: usize = 512 * 1024;
const MAX_AUTH_CODE_LEN: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ColabAuthStatus {
    CliMissing {
        install_hint: String,
    },
    SignedOut {
        auth_mode: ColabAuthMode,
        cli_version: Option<String>,
        oauth_url: Option<String>,
        hint: String,
    },
    ScopeIncomplete {
        auth_mode: ColabAuthMode,
        cli_version: Option<String>,
        email: Option<String>,
        missing_scopes: Vec<String>,
        hint: String,
    },
    SignedIn {
        auth_mode: ColabAuthMode,
        cli_version: Option<String>,
        email: Option<String>,
        expires_in_min: Option<u64>,
        scopes: Vec<String>,
    },
    Error {
        auth_mode: ColabAuthMode,
        cli_version: Option<String>,
        detail: String,
    },
}

impl ColabAuthStatus {
    pub fn is_signed_in(&self) -> bool {
        matches!(self, Self::SignedIn { .. })
    }

    pub fn email(&self) -> Option<&str> {
        match self {
            Self::SignedIn { email, .. } | Self::ScopeIncomplete { email, .. } => email.as_deref(),
            Self::CliMissing { .. } | Self::SignedOut { .. } | Self::Error { .. } => None,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::CliMissing { install_hint } => {
                format!("Google Colab CLI not installed ({install_hint})")
            }
            Self::SignedOut { auth_mode, .. } => {
                format!("Signed out of Google Colab ({})", auth_mode.label())
            }
            Self::ScopeIncomplete {
                auth_mode,
                email,
                missing_scopes,
                ..
            } => {
                let short_missing: Vec<&str> = missing_scopes
                    .iter()
                    .map(|s| s.rsplit('/').next().unwrap_or(s.as_str()))
                    .collect();
                let who = email
                    .as_deref()
                    .map(|e| format!(" as {e}"))
                    .unwrap_or_default();
                format!(
                    "Google Colab credentials{who} ({}) missing required scope(s): {}",
                    auth_mode.label(),
                    short_missing.join(", ")
                )
            }
            Self::SignedIn {
                auth_mode,
                email,
                expires_in_min,
                ..
            } => {
                let who = email.as_deref().unwrap_or("authenticated user");
                let expiry = expires_in_min
                    .map(|m| format!(", expires in {m}m"))
                    .unwrap_or_default();
                format!("Signed in as {who} ({}{expiry})", auth_mode.label())
            }
            Self::Error { detail, .. } => format!("Google Colab auth error: {detail}"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabUsageInfo {
    pub balance_compute_units: f64,
    pub consumption_rate_hourly: f64,
    pub active_assignments: u32,
    pub probed_unix: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabSessionEntry {
    pub name: String,
    pub endpoint: String,
    pub hardware: String,
    pub shape: String,
    pub variant: String,
    pub status: Option<String>,
    pub is_orphan: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabLoginPrompt {
    pub oauth_url: String,
    pub instructions: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ColabPublicApiStatus {
    pub enabled: bool,
    pub quota_project: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SavedPublicApiConfig {
    #[serde(default)]
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_project: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicApiFlagPlacement {
    GlobalFlag,
    NewSubcommandFlag,
    Unsupported,
}

static PUBLIC_API_FLAG_CACHE: OnceLock<Mutex<HashMap<PathBuf, PublicApiFlagPlacement>>> =
    OnceLock::new();

fn parse_env_bool(var: &str) -> Option<bool> {
    let raw = std::env::var(var).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn validate_gcp_project_id(project_id: &str) -> Result<&str, String> {
    let trimmed = project_id.trim();
    let bytes = trimmed.as_bytes();
    let valid_len = (5..=30).contains(&bytes.len());
    let valid_first = bytes.first().is_some_and(u8::is_ascii_lowercase);
    let valid_rest = bytes
        .iter()
        .skip(1)
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let valid_last = bytes.last().is_some_and(|&b| b != b'-');
    if !valid_len || !valid_first || !valid_rest || !valid_last {
        return Err(
            "Invalid GCP quota project ID: expected 5-30 characters matching [a-z][a-z0-9-]{4,29} (must start with a lowercase letter and not end with '-')."
                .to_owned(),
        );
    }
    Ok(trimmed)
}

fn public_api_state_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("public-api.json"))
}

fn colab_cli_settings_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        paths.push(home.join(".config").join("colab-cli").join("settings.json"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        let candidate = xdg.join("colab-cli").join("settings.json");
        if !paths.iter().any(|existing| existing == &candidate) {
            paths.push(candidate);
        }
    }
    paths
}

fn read_json_object_file(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > 256 * 1024
    {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<serde_json::Value>(&raw).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

fn read_colab_cli_settings() -> (Option<bool>, Option<bool>) {
    for path in colab_cli_settings_paths() {
        if let Some(map) = read_json_object_file(&path) {
            let use_public = map
                .get("use_public_api")
                .and_then(serde_json::Value::as_bool);
            let supported = map
                .get("public_api_supported")
                .and_then(serde_json::Value::as_bool);
            return (use_public, supported);
        }
    }
    (None, None)
}

fn load_saved_public_api_config() -> Option<SavedPublicApiConfig> {
    let path = public_api_state_path()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let mut cfg: SavedPublicApiConfig = serde_json::from_str(&raw).ok()?;
    cfg.quota_project = cfg
        .quota_project
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Some(cfg)
}

/// Inspect Colab Public API (`colaboratory.googleapis.com/v1beta/runtimes`) configuration
/// across `AI_PERSONAS_COLAB_PUBLIC_API`, `COLAB_CLI_PUBLIC_API`,
/// `GOOGLE_CLOUD_QUOTA_PROJECT`, `~/.config/colab-cli/settings.json`, and
/// `~/.local/state/ai-personas/colab-cli/public-api.json`.
pub fn probe_public_api_status() -> ColabPublicApiStatus {
    let env_public_api = parse_env_bool("AI_PERSONAS_COLAB_PUBLIC_API")
        .or_else(|| parse_env_bool("COLAB_CLI_PUBLIC_API"));
    let env_quota_project = std::env::var("GOOGLE_CLOUD_QUOTA_PROJECT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let saved = load_saved_public_api_config();
    let (settings_use_public, settings_supported) = read_colab_cli_settings();

    let quota_project = env_quota_project
        .or_else(|| saved.as_ref().and_then(|s| s.quota_project.clone()));
    let enabled = match env_public_api {
        Some(flag) => flag,
        None => {
            settings_use_public.unwrap_or(false)
                || saved
                    .as_ref()
                    .is_some_and(|s| s.enabled && s.quota_project.is_some())
        }
    };

    let detail = if enabled {
        let proj_desc = quota_project
            .as_deref()
            .map(|p| format!(" with quota project '{p}'"))
            .unwrap_or_else(|| " (no GOOGLE_CLOUD_QUOTA_PROJECT set)".to_owned());
        match settings_supported {
            Some(false) => format!(
                "Colab Public API enabled{proj_desc}, but colab-cli previously recorded public_api_supported=false (verify IAM/Colaboratory API access or run `colab test-public-api`)."
            ),
            Some(true) => format!(
                "Colab Public API enabled{proj_desc} (verified supported; uses colaboratory.googleapis.com/v1beta/runtimes)."
            ),
            None => format!(
                "Colab Public API enabled{proj_desc} (uses colaboratory.googleapis.com/v1beta/runtimes async LRO provisioning)."
            ),
        }
    } else {
        match settings_supported {
            Some(true) => "Colab Public API disabled (using legacy /tun/m/assign); account supports Public API — configure a GCP quota project to enable.".to_owned(),
            Some(false) => "Colab Public API disabled (using legacy /tun/m/assign; colab-cli recorded public_api_supported=false).".to_owned(),
            None => "Colab Public API disabled (using legacy /tun/m/assign). Configure a GCP quota project to enable async Public API provisioning.".to_owned(),
        }
    };

    ColabPublicApiStatus {
        enabled,
        quota_project,
        detail,
    }
}

fn update_colab_cli_settings_public_api(path: &Path, enable: bool) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(meta) = fs::symlink_metadata(parent) {
            if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err(format!(
                    "Refusing unsafe Colab CLI settings directory: {}",
                    parent.display()
                ));
            }
        } else {
            crate::platform::create_private_dir_all(parent).map_err(|err| {
                format!(
                    "Failed to create Colab CLI settings directory {}: {err}",
                    parent.display()
                )
            })?;
        }
    }
    validate_regular_or_missing(path, "Colab CLI settings")?;
    let mut map = match fs::symlink_metadata(path) {
        Ok(_) => {
            let raw = fs::read_to_string(path).map_err(|err| {
                format!("Failed to read Colab CLI settings {}: {err}", path.display())
            })?;
            if raw.trim().is_empty() {
                serde_json::Map::new()
            } else {
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(serde_json::Value::Object(m)) => m,
                    _ => serde_json::Map::new(),
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => {
            return Err(format!(
                "Failed to inspect Colab CLI settings {}: {err}",
                path.display()
            ));
        }
    };
    map.insert(
        "use_public_api".to_owned(),
        serde_json::Value::Bool(enable),
    );
    let serialized = serde_json::to_vec_pretty(&serde_json::Value::Object(map))
        .map_err(|err| format!("Failed serializing Colab CLI settings: {err}"))?;
    write_private_file_nofollow(path, &serialized)?;
    enforce_owner_only_file_if_regular(path);
    Ok(())
}

/// Enable or disable Google Colab Public API provisioning and persist the GCP quota project
/// in `~/.local/state/ai-personas/colab-cli/public-api.json` (`0o600`) while safely updating
/// `~/.config/colab-cli/settings.json` (`use_public_api`).
pub fn configure_public_api_quota_project(
    project_id: Option<&str>,
) -> Result<ColabPublicApiStatus, String> {
    let cleaned = match project_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_gcp_project_id(raw)?.to_owned()),
        None => None,
    };
    let enable = cleaned.is_some();

    let settings_paths = colab_cli_settings_paths();
    let primary_settings = settings_paths.first().ok_or_else(|| {
        "Unable to determine `~/.config/colab-cli/settings.json` path (HOME / XDG_CONFIG_HOME unset)."
            .to_owned()
    })?;
    update_colab_cli_settings_public_api(primary_settings, enable)?;
    for extra_settings in settings_paths.iter().skip(1) {
        if extra_settings.exists() {
            let _ = update_colab_cli_settings_public_api(extra_settings, enable);
        }
    }

    let state_path = public_api_state_path().ok_or_else(|| {
        "Unable to determine AI Personas Colab state directory for public-api.json.".to_owned()
    })?;
    if let Some(parent) = state_path.parent() {
        ensure_private_directory(parent)?;
    }
    validate_regular_or_missing(&state_path, "Colab Public API config")?;
    let saved = SavedPublicApiConfig {
        enabled: enable,
        quota_project: cleaned,
    };
    let bytes = serde_json::to_vec_pretty(&saved)
        .map_err(|err| format!("Failed serializing Colab Public API config: {err}"))?;
    write_private_file_nofollow(&state_path, &bytes)?;
    enforce_owner_only_file_if_regular(&state_path);

    Ok(probe_public_api_status())
}

fn probe_public_api_flag_placement(colab_bin: &Path) -> PublicApiFlagPlacement {
    let cache = PUBLIC_API_FLAG_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(colab_bin)
    {
        return cached;
    }

    let help_contains_public_api = |args: &[&str]| -> bool {
        let mut cmd = Command::new(colab_bin);
        cmd.args(args);
        match run_command_guarded(
            &mut cmd,
            None,
            PROBE_HELP_TIMEOUT,
            SMALL_OUTPUT_CAP,
            None,
            false,
        ) {
            CmdRunOutcome::Completed(out) => {
                let combined = format!(
                    "{}\n{}",
                    strip_ansi(&String::from_utf8_lossy(&out.stdout)),
                    strip_ansi(&String::from_utf8_lossy(&out.stderr))
                );
                combined.contains("--public-api")
            }
            _ => false,
        }
    };

    let placement = if help_contains_public_api(&["--help"]) {
        PublicApiFlagPlacement::GlobalFlag
    } else if help_contains_public_api(&["new", "--help"]) {
        PublicApiFlagPlacement::NewSubcommandFlag
    } else {
        PublicApiFlagPlacement::Unsupported
    };

    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(colab_bin.to_path_buf(), placement);
    placement
}

fn apply_public_api_env(cmd: &mut Command, status: &ColabPublicApiStatus) {
    if status.enabled {
        if let Some(proj) = status
            .quota_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let has_env_proj = std::env::var_os("GOOGLE_CLOUD_QUOTA_PROJECT")
                .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
            if !has_env_proj {
                cmd.env("GOOGLE_CLOUD_QUOTA_PROJECT", proj);
            }
        }
        let has_env_flag = std::env::var_os("COLAB_CLI_PUBLIC_API")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_env_flag {
            cmd.env("COLAB_CLI_PUBLIC_API", "1");
        }
    } else if parse_env_bool("AI_PERSONAS_COLAB_PUBLIC_API") == Some(false) {
        cmd.env("COLAB_CLI_PUBLIC_API", "0");
    }
}

struct PipeCapture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_eof: bool,
    stderr_eof: bool,
}

/// Interactive GUI/programmatic sign-in session backed by `colab --auth oauth2 whoami`.
pub struct ColabLoginSession {
    colab_bin: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pipe_state: Arc<(Mutex<PipeCapture>, Condvar)>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
}

impl fmt::Debug for ColabLoginSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColabLoginSession")
            .field("colab_bin", &self.colab_bin)
            .field("active", &self.child.is_some())
            .finish()
    }
}

impl ColabLoginSession {
    pub fn start(colab_bin: &Path) -> Result<(Self, ColabLoginPrompt), String> {
        let mut cmd = Command::new(colab_bin);
        cmd.args(["--auth", ColabAuthMode::OAuth2.cli_value(), "whoami"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_noninteractive_env(&mut cmd);
        crate::platform::configure_process_group(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed to launch Google Colab CLI at {}: {e}",
                colab_bin.display()
            )
        })?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let pipe_state = Arc::new((
            Mutex::new(PipeCapture {
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_eof: stdout.is_none(),
                stderr_eof: stderr.is_none(),
            }),
            Condvar::new(),
        ));

        let stdout_reader = stdout.map(|pipe| {
            let shared = Arc::clone(&pipe_state);
            thread::spawn(move || pump_login_pipe(pipe, shared, false))
        });
        let stderr_reader = stderr.map(|pipe| {
            let shared = Arc::clone(&pipe_state);
            thread::spawn(move || pump_login_pipe(pipe, shared, true))
        });

        let mut session = Self {
            colab_bin: colab_bin.to_path_buf(),
            child: Some(child),
            stdin,
            pipe_state,
            stdout_reader,
            stderr_reader,
        };

        let deadline = Instant::now() + LOGIN_PROMPT_TIMEOUT;
        let mut captured_url: Option<String> = None;
        let mut timed_out = false;

        loop {
            let (lock, cvar) = &*session.pipe_state;
            let guard = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let stderr_text = strip_ansi(&String::from_utf8_lossy(&guard.stderr));
            if let Some(url) = extract_complete_oauth_url_line(&stderr_text) {
                captured_url = Some(url);
                break;
            }
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&guard.stdout));
            if let Some(url) = extract_complete_oauth_url_line(&stdout_text) {
                captured_url = Some(url);
                break;
            }

            if guard.stdout_eof && guard.stderr_eof {
                break;
            }

            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                break;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(200));
            let _ = cvar.wait_timeout(guard, wait_for);
        }

        if let Some(oauth_url) = captured_url {
            let prompt = ColabLoginPrompt {
                oauth_url,
                instructions: "Open the Google authorization URL in your browser, approve Google Colab access, then paste the authorization code displayed on Google's page.".to_owned(),
            };
            return Ok((session, prompt));
        }

        let mut exit_code = None;
        if let Some(child) = session.child.as_mut() {
            if !timed_out {
                let reap_deadline = Instant::now() + Duration::from_millis(200);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            exit_code = status.code();
                            break;
                        }
                        Ok(None) if Instant::now() < reap_deadline => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        _ => break,
                    }
                }
            } else {
                exit_code = child.try_wait().ok().flatten().and_then(|s| s.code());
            }
        }
        session.cleanup();

        let (stdout_text, stderr_text) = session.snapshot_output();
        if let Some(parsed) = parse_whoami_output(&stdout_text) {
            let who = parsed
                .email
                .as_deref()
                .map(|e| format!(" as {e}"))
                .unwrap_or_default();
            return Err(format!(
                "Already signed in to Google Colab{who}. Run `colab logout` first if you want to sign in with a different account."
            ));
        }
        if is_keyring_locked_message(&stderr_text) || is_keyring_locked_message(&stdout_text) {
            return Err(
                "OS keyring is locked or unavailable and blocked Google Colab OAuth2 sign-in. Unlock your keyring or switch to ADC (--auth adc)."
                    .to_owned(),
            );
        }
        if timed_out {
            return Err(format!(
                "Timed out after {}s waiting for `colab whoami` to emit the Google OAuth2 sign-in URL.",
                LOGIN_PROMPT_TIMEOUT.as_secs()
            ));
        }
        Err(format!(
            "Google Colab sign-in exited before emitting an OAuth URL: {}",
            summarize_cli_error(&stderr_text, &stdout_text, exit_code)
        ))
    }

    pub fn submit_code(mut self, code: &str) -> Result<ColabAuthStatus, String> {
        let trimmed = code.trim();
        if trimmed.is_empty() {
            self.cleanup();
            return Err("Authorization code cannot be empty.".to_owned());
        }
        if trimmed.len() > MAX_AUTH_CODE_LEN {
            self.cleanup();
            return Err(format!(
                "Authorization code is too long (maximum {MAX_AUTH_CODE_LEN} bytes)."
            ));
        }
        if trimmed.contains('\n') || trimmed.contains('\r') {
            self.cleanup();
            return Err("Authorization code must be a single line.".to_owned());
        }

        let Some(mut stdin) = self.stdin.take() else {
            self.cleanup();
            return Err("Colab login session stdin is no longer open.".to_owned());
        };

        let mut payload = Vec::with_capacity(trimmed.len() + 1);
        payload.extend_from_slice(trimmed.as_bytes());
        payload.push(b'\n');

        let write_res = stdin.write_all(&payload).and_then(|()| stdin.flush());
        drop(stdin);
        if let Err(err) = write_res {
            self.cleanup();
            return Err(format!(
                "Failed to deliver authorization code to `colab` CLI: {err}"
            ));
        }

        let Some(mut child) = self.child.take() else {
            self.cleanup();
            return Err("Colab login process already terminated.".to_owned());
        };

        let deadline = Instant::now() + LOGIN_SUBMIT_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        crate::platform::kill_process_tree(&mut child);
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    crate::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break None;
                }
            }
        };

        self.join_readers();
        let (stdout_text, stderr_text) = self.snapshot_output();

        let Some(exit_status) = status else {
            if is_keyring_locked_message(&stderr_text) || is_keyring_locked_message(&stdout_text) {
                return Err(
                    "Timed out waiting to store the OAuth token in a locked or unavailable OS keyring. Unlock your keyring or switch to ADC (--auth adc)."
                        .to_owned(),
                );
            }
            return Err(format!(
                "Timed out after {}s exchanging the Google authorization code.",
                LOGIN_SUBMIT_TIMEOUT.as_secs()
            ));
        };

        let combined_lower = format!("{stdout_text}\n{stderr_text}").to_ascii_lowercase();
        let keyring_save_failed =
            combined_lower.contains("could not save the oauth token to the os keyring");

        if !exit_status.success() {
            if combined_lower.contains("invalid_grant") {
                return Err(
                    "Google rejected the authorization code (invalid or expired). Start sign-in again and paste a fresh code."
                        .to_owned(),
                );
            }
            if combined_lower.contains("access_denied") {
                return Err("Google Colab authorization was denied or cancelled.".to_owned());
            }
            if combined_lower.contains("redirect_uri_mismatch") {
                return Err(
                    "Google OAuth redirect URI mismatch. Verify your `google-colab-cli` installation and OAuth config."
                        .to_owned(),
                );
            }
            return Err(format!(
                "Google Colab sign-in failed: {}",
                summarize_cli_error(&stderr_text, &stdout_text, exit_status.code())
            ));
        }

        invalidate_auth_cache();
        let auth_gen = AUTH_GENERATION.load(Ordering::Acquire);
        let probed = probe_auth_with_bin(&self.colab_bin, ColabAuthMode::OAuth2);
        save_cached_auth(&self.colab_bin, ColabAuthMode::OAuth2, &probed, auth_gen);
        if keyring_save_failed && !probed.is_signed_in() {
            return Err(
                "Google sign-in succeeded, but `google-colab-cli` could not save the token to your OS keyring. Unlock/configure your OS keyring or switch to ADC (--auth adc)."
                    .to_owned(),
            );
        }
        Ok(probed)
    }

    pub fn cancel(mut self) {
        self.cleanup();
    }

    fn join_readers(&mut self) {
        if self.stdout_reader.is_none() && self.stderr_reader.is_none() {
            return;
        }
        let (lock, cvar) = &*self.pipe_state;
        let deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
        let mut guard = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !(guard.stdout_eof && guard.stderr_eof) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_guard, wait_res) = cvar
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                break;
            }
        }
        let stdout_eof = guard.stdout_eof;
        let stderr_eof = guard.stderr_eof;
        drop(guard);

        let stdout_handle = self.stdout_reader.take();
        let stderr_handle = self.stderr_reader.take();
        if stdout_eof {
            if let Some(handle) = stdout_handle {
                let _ = handle.join();
            }
        }
        if stderr_eof {
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
        }
    }

    fn snapshot_output(&self) -> (String, String) {
        let (lock, _) = &*self.pipe_state;
        let guard = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stdout = strip_ansi(&String::from_utf8_lossy(&guard.stdout));
        let stderr = strip_ansi(&String::from_utf8_lossy(&guard.stderr));
        (stdout, stderr)
    }

    fn cleanup(&mut self) {
        let _ = self.stdin.take();
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
            }
        }
        self.join_readers();
    }
}

impl Drop for ColabLoginSession {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn pump_login_pipe(
    mut pipe: impl Read,
    shared: Arc<(Mutex<PipeCapture>, Condvar)>,
    is_stderr: bool,
) {
    let mut buf = [0u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let (lock, cvar) = &*shared;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let target = if is_stderr {
                    &mut guard.stderr
                } else {
                    &mut guard.stdout
                };
                if target.len() < LOGIN_STREAM_CAP {
                    let keep = n.min(LOGIN_STREAM_CAP - target.len());
                    target.extend_from_slice(&buf[..keep]);
                }
                cvar.notify_all();
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let (lock, cvar) = &*shared;
    let mut guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if is_stderr {
        guard.stderr_eof = true;
    } else {
        guard.stdout_eof = true;
    }
    cvar.notify_all();
}

/// Locate the `colab` CLI binary (`google-colab-cli`).
///
/// Search order:
/// 1. Explicit `override_path`
/// 2. `AI_PERSONAS_COLAB_BIN` environment variable
/// 3. `PATH`
/// 4. `~/.local/bin/colab`
/// 5. `~/.local/share/uv/tools/google-colab-cli/bin/colab` (and `UV_TOOL_BIN_DIR` / `UV_TOOL_DIR`)
/// 6. `/opt/homebrew/bin/colab` (and `/usr/local/bin/colab`)
pub fn find_colab_binary(override_path: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = override_path.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = resolve_explicit_binary(raw) {
            return Some(found);
        }
    }

    if let Ok(env_val) = std::env::var(super::COLAB_CLI_BIN_ENV) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            if let Some(found) = resolve_explicit_binary(trimmed) {
                return Some(found);
            }
        }
    }

    if let Some(found) = find_on_path("colab") {
        return Some(found);
    }

    let mut fallback_dirs: Vec<PathBuf> = Vec::new();
    if let Some(uv_bin_dir) = env_abs_dir("UV_TOOL_BIN_DIR") {
        fallback_dirs.push(uv_bin_dir);
    }
    if let Some(xdg_bin_home) = env_abs_dir("XDG_BIN_HOME") {
        fallback_dirs.push(xdg_bin_home);
    }
    if let Some(uv_tool_dir) = env_abs_dir("UV_TOOL_DIR") {
        let tool_root = uv_tool_dir.join("google-colab-cli");
        fallback_dirs.push(tool_root.join("bin"));
        #[cfg(windows)]
        fallback_dirs.push(tool_root.join("Scripts"));
    }
    if let Some(xdg_data_home) = env_abs_dir("XDG_DATA_HOME") {
        if let Some(xdg_sibling_bin) = xdg_data_home
            .parent()
            .map(|p| p.join("bin"))
            .filter(|p| p.is_absolute())
        {
            fallback_dirs.push(xdg_sibling_bin);
        }
        let tool_root = xdg_data_home
            .join("uv")
            .join("tools")
            .join("google-colab-cli");
        fallback_dirs.push(tool_root.join("bin"));
        #[cfg(windows)]
        fallback_dirs.push(tool_root.join("Scripts"));
    }
    if let Some(home) = crate::platform::home_dir() {
        fallback_dirs.push(home.join(".local").join("bin"));
        fallback_dirs.push(
            home.join(".local")
                .join("share")
                .join("uv")
                .join("tools")
                .join("google-colab-cli")
                .join("bin"),
        );
        #[cfg(windows)]
        fallback_dirs.push(
            home.join(".local")
                .join("share")
                .join("uv")
                .join("tools")
                .join("google-colab-cli")
                .join("Scripts"),
        );
    }
    #[cfg(windows)]
    {
        if let Some(local_app_data) = env_abs_dir("LOCALAPPDATA") {
            fallback_dirs.push(
                local_app_data
                    .join("uv")
                    .join("tools")
                    .join("google-colab-cli")
                    .join("Scripts"),
            );
        }
        if let Some(app_data) = env_abs_dir("APPDATA") {
            fallback_dirs.push(
                app_data
                    .join("uv")
                    .join("tools")
                    .join("google-colab-cli")
                    .join("Scripts"),
            );
        }
    }
    #[cfg(unix)]
    {
        fallback_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        fallback_dirs.push(PathBuf::from("/usr/local/bin"));
    }

    for dir in fallback_dirs {
        for candidate in crate::platform::executable_candidates(&dir, "colab") {
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.iter().any(|existing| existing == &dir) {
        dirs.push(dir);
    }
}

fn push_colab_parent_dirs(path: &Path, dirs: &mut Vec<PathBuf>) {
    if let Some(parent) = path.parent() {
        push_unique_dir(dirs, parent.to_path_buf());
        if parent
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("scripts"))
        {
            if let Some(grandparent) = parent.parent() {
                push_unique_dir(dirs, grandparent.to_path_buf());
            }
        }
    }
}

fn push_uv_tool_root_dirs(tool_root: PathBuf, dirs: &mut Vec<PathBuf>) {
    #[cfg(windows)]
    push_unique_dir(dirs, tool_root.join("Scripts"));
    push_unique_dir(dirs, tool_root.join("bin"));
}

fn push_uv_tool_dirs(dirs: &mut Vec<PathBuf>) {
    if let Some(uv_tool_dir) = env_abs_dir("UV_TOOL_DIR") {
        push_uv_tool_root_dirs(uv_tool_dir.join("google-colab-cli"), dirs);
    }
    if let Some(xdg_data_home) = env_abs_dir("XDG_DATA_HOME") {
        push_uv_tool_root_dirs(
            xdg_data_home
                .join("uv")
                .join("tools")
                .join("google-colab-cli"),
            dirs,
        );
    }
    #[cfg(windows)]
    {
        if let Some(local_app_data) = env_abs_dir("LOCALAPPDATA") {
            push_uv_tool_root_dirs(
                local_app_data
                    .join("uv")
                    .join("tools")
                    .join("google-colab-cli"),
                dirs,
            );
        }
        if let Some(app_data) = env_abs_dir("APPDATA") {
            push_uv_tool_root_dirs(
                app_data
                    .join("uv")
                    .join("tools")
                    .join("google-colab-cli"),
                dirs,
            );
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        push_uv_tool_root_dirs(
            home.join(".local")
                .join("share")
                .join("uv")
                .join("tools")
                .join("google-colab-cli"),
            dirs,
        );
    }
}

#[cfg(windows)]
fn looks_like_windows_venv_binary(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("scripts"))
    {
        return true;
    }
    if parent.join("pyvenv.cfg").is_file() {
        return true;
    }
    if let Some(grandparent) = parent.parent() {
        if grandparent.join("pyvenv.cfg").is_file() {
            return true;
        }
    }
    false
}

/// Locate the Python interpreter belonging to `google-colab-cli`'s own venv so
/// `kernel_proxy.py` can import `colab_cli`, `jupyter_kernel_client`, etc.
pub fn find_colab_python(colab_bin: &Path) -> Option<PathBuf> {
    if let Some(shebang_py) = inspect_shebang_python(colab_bin) {
        return Some(shebang_py);
    }

    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    let canonical = crate::platform::canonicalize(colab_bin).ok();

    #[cfg(windows)]
    let prefer_uv_tool_first = !looks_like_windows_venv_binary(colab_bin)
        && !canonical
            .as_deref()
            .is_some_and(looks_like_windows_venv_binary);

    // On Windows, `%USERPROFILE%\.local\bin\colab.exe` is a native PE launcher rather
    // than a symlink or `#!` script, and `.local\bin` may contain an unrelated
    // `python.exe`; check `uv`'s isolated `google-colab-cli` tool venv first unless
    // `colab_bin` (or its canonical target) already sits inside a virtual environment
    // (`Scripts\` or a directory with `pyvenv.cfg` in its parent/grandparent).
    #[cfg(windows)]
    if prefer_uv_tool_first {
        push_uv_tool_dirs(&mut candidate_dirs);
    }

    if let Some(canonical_path) = canonical.as_deref() {
        push_colab_parent_dirs(canonical_path, &mut candidate_dirs);
    }
    push_colab_parent_dirs(colab_bin, &mut candidate_dirs);

    #[cfg(windows)]
    if !prefer_uv_tool_first {
        push_uv_tool_dirs(&mut candidate_dirs);
    }
    #[cfg(not(windows))]
    push_uv_tool_dirs(&mut candidate_dirs);

    for dir in candidate_dirs {
        for py_name in ["python3", "python"] {
            for candidate in crate::platform::executable_candidates(&dir, py_name) {
                if crate::platform::is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Locate an OpenSSH client binary (e.g. `ssh` or `ssh-keygen`) from `PATH` or standard OS
/// locations (`/usr/bin`, `/bin` on Unix; `%SystemRoot%\System32\OpenSSH` on Windows),
/// rejecting `.cmd`/`.bat` shims and relative `PATH` entries.
pub fn find_openssh_binary(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".cmd") || lower.ends_with(".bat") {
        return None;
    }

    #[cfg(windows)]
    let file_name = if lower.ends_with(".exe") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.exe")
    };
    #[cfg(not(windows))]
    let file_name = trimmed.to_owned();

    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(&file_name);
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    #[cfg(unix)]
    {
        for dir in ["/usr/bin", "/bin"] {
            let candidate = Path::new(dir).join(&file_name);
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    #[cfg(windows)]
    {
        if let Some(sys_root) = env_abs_dir("SystemRoot").or_else(|| env_abs_dir("WINDIR")) {
            let candidate = sys_root
                .join("System32")
                .join("OpenSSH")
                .join(&file_name);
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Verify that OpenSSH client binaries (`ssh` and `ssh-keygen`) are available.
pub fn has_openssh_client() -> bool {
    find_openssh_binary("ssh").is_some() && find_openssh_binary("ssh-keygen").is_some()
}

/// Run `colab version` (10s timeout, `Stdio::null()` stdin) and return the version string.
pub fn probe_cli_version(colab_bin: &Path) -> Option<String> {
    let mut cmd = Command::new(colab_bin);
    cmd.arg("version");
    let out = match run_command_guarded(
        &mut cmd,
        None,
        PROBE_VERSION_TIMEOUT,
        SMALL_OUTPUT_CAP,
        None,
        false,
    ) {
        CmdRunOutcome::Completed(output) if output.status.success() => output,
        _ => return None,
    };
    let stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_colab_status_line(trimmed) {
            continue;
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "version:") {
            let ver = rest.trim();
            if !ver.is_empty() {
                return Some(ver.to_owned());
            }
        }
    }
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !is_colab_status_line(line))
        .map(|line| {
            strip_ascii_prefix_ignore_case(line, "colab ")
                .unwrap_or(line)
                .trim()
                .to_owned()
        })
        .filter(|v| !v.is_empty())
}

const AUTH_CACHE_TTL_SECS: u64 = 15 * 60;
const AUTH_CACHE_MAX_BYTES: u64 = 65_536;

static AUTH_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedAuthEntry {
    colab_bin: String,
    auth_mode: ColabAuthMode,
    cached_at_unix: u64,
    status: ColabAuthStatus,
}

fn auth_cache_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("auth-cache.json"))
}

pub fn invalidate_auth_cache() {
    AUTH_GENERATION.fetch_add(1, Ordering::AcqRel);
    if let Some(path) = auth_cache_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn load_cached_auth(colab_bin: &Path, auth_mode: ColabAuthMode) -> Option<ColabAuthStatus> {
    let path = auth_cache_path()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if crate::platform::is_reparse_or_symlink(&meta)
        || !meta.is_file()
        || meta.len() > AUTH_CACHE_MAX_BYTES
    {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&path).ok()?;
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.len() > AUTH_CACHE_MAX_BYTES {
        return None;
    }
    let mut raw = String::new();
    file.take(AUTH_CACHE_MAX_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() as u64 > AUTH_CACHE_MAX_BYTES {
        return None;
    }
    let mut entry: CachedAuthEntry = serde_json::from_str(&raw).ok()?;
    if entry.auth_mode != auth_mode || entry.colab_bin != colab_bin.to_string_lossy() {
        return None;
    }
    let now = unix_now_secs();
    let age = now.checked_sub(entry.cached_at_unix)?;
    let max_ttl = match &entry.status {
        ColabAuthStatus::SignedIn {
            expires_in_min: Some(mins),
            ..
        } => AUTH_CACHE_TTL_SECS.min(mins.saturating_mul(60).checked_sub(60)?),
        ColabAuthStatus::SignedIn { .. } => AUTH_CACHE_TTL_SECS,
        _ => return None,
    };
    if max_ttl > 0 && age < max_ttl {
        if let ColabAuthStatus::SignedIn {
            expires_in_min: Some(mins),
            ..
        } = &mut entry.status
        {
            let elapsed_mins = age.saturating_add(59) / 60;
            *mins = mins.saturating_sub(elapsed_mins);
        }
        Some(entry.status)
    } else {
        None
    }
}

fn save_cached_auth(
    colab_bin: &Path,
    auth_mode: ColabAuthMode,
    status: &ColabAuthStatus,
    expected_generation: u64,
) {
    if AUTH_GENERATION.load(Ordering::Acquire) != expected_generation {
        return;
    }
    if !status.is_signed_in() {
        invalidate_auth_cache();
        return;
    }
    let Some(path) = auth_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        if ensure_private_directory(parent).is_err() {
            return;
        }
    }
    if validate_regular_or_missing(&path, "Colab auth cache").is_err() {
        return;
    }
    if AUTH_GENERATION.load(Ordering::Acquire) != expected_generation {
        return;
    }
    let entry = CachedAuthEntry {
        colab_bin: colab_bin.to_string_lossy().into_owned(),
        auth_mode,
        cached_at_unix: unix_now_secs(),
        status: status.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&entry) {
        let _ = write_private_file_nofollow(&path, &bytes);
    }
}

/// Non-interactive authentication probe (`colab --auth <mode> whoami`, 35s timeout, `Stdio::null()`).
/// Uses a short-lived local `auth-cache.json` (up to 15 min) for signed-in sessions to avoid
/// spawning repeated CLI subprocesses on every UI open or switch.
pub fn probe_auth(colab_bin_override: Option<&str>, auth_mode: ColabAuthMode) -> ColabAuthStatus {
    let Some(colab_bin) = find_colab_binary(colab_bin_override) else {
        return ColabAuthStatus::CliMissing {
            install_hint: "Run `ai-personas colab install-cli` or `uv tool install --python 3.12 --with keyrings.alt google-colab-cli`.".to_owned(),
        };
    };
    if let Some(cached) = load_cached_auth(&colab_bin, auth_mode) {
        return cached;
    }
    let auth_gen = AUTH_GENERATION.load(Ordering::Acquire);
    let status = probe_auth_with_bin(&colab_bin, auth_mode);
    save_cached_auth(&colab_bin, auth_mode, &status, auth_gen);
    status
}

/// Force a live `colab whoami` probe, bypassing and refreshing `auth-cache.json`.
pub fn probe_auth_fresh(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
) -> ColabAuthStatus {
    invalidate_auth_cache();
    probe_auth(colab_bin_override, auth_mode)
}

fn probe_auth_with_bin(colab_bin: &Path, auth_mode: ColabAuthMode) -> ColabAuthStatus {
    let cli_version = probe_cli_version(colab_bin);
    let mut cmd = Command::new(colab_bin);
    cmd.args(["--auth", auth_mode.cli_value(), "whoami"]);

    let output = match run_command_guarded(
        &mut cmd,
        None,
        PROBE_AUTH_TIMEOUT,
        SMALL_OUTPUT_CAP,
        None,
        false,
    ) {
        CmdRunOutcome::Completed(out) => out,
        CmdRunOutcome::SpawnError(err) => {
            return ColabAuthStatus::Error {
                auth_mode,
                cli_version,
                detail: format!("Failed to launch `{}`: {err}", colab_bin.display()),
            };
        }
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail = if tail.is_empty() || tail == "command failed with no output" {
                format!("Failed waiting for `{}`: {err}", colab_bin.display())
            } else {
                format!(
                    "Failed waiting for `{}`: {err} ({tail})",
                    colab_bin.display()
                )
            };
            return ColabAuthStatus::Error {
                auth_mode,
                cli_version,
                detail,
            };
        }
        CmdRunOutcome::Cancelled => {
            return ColabAuthStatus::Error {
                auth_mode,
                cli_version,
                detail: "Google Colab authentication probe was cancelled.".to_owned(),
            };
        }
        CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            return ColabAuthStatus::Error {
                auth_mode,
                cli_version,
                detail: summarize_cli_error(&stderr_text, &stdout_text, None),
            };
        }
        CmdRunOutcome::TimedOut { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let combined = format!("{stdout_text}\n{stderr_text}");
            if is_keyring_locked_message(&combined) {
                return ColabAuthStatus::Error {
                    auth_mode,
                    cli_version,
                    detail: "Timed out waiting for a locked or unavailable OS keyring while probing Google Colab auth. Unlock your keyring or use --auth adc.".to_owned(),
                };
            }
            if let Some(oauth_url) = extract_oauth_url(&combined) {
                return ColabAuthStatus::SignedOut {
                    auth_mode,
                    cli_version,
                    oauth_url: Some(oauth_url),
                    hint: oauth_sign_in_hint(),
                };
            }
            if looks_like_auth_prompt(&stdout_text, &stderr_text) {
                return ColabAuthStatus::SignedOut {
                    auth_mode,
                    cli_version,
                    oauth_url: None,
                    hint: auth_required_message(auth_mode),
                };
            }
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            return ColabAuthStatus::Error {
                auth_mode,
                cli_version,
                detail: format!(
                    "Timed out after {}s running `colab --auth {} whoami`{detail_suffix}.",
                    PROBE_AUTH_TIMEOUT.as_secs(),
                    auth_mode.cli_value()
                ),
            };
        }
    };

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    let combined = format!("{stdout_text}\n{stderr_text}");

    if output.status.success() {
        if let Some(parsed) = parse_whoami_output(&stdout_text) {
            let missing_scopes = compute_missing_scopes(&parsed.scopes);
            if !missing_scopes.is_empty() {
                let hint = match auth_mode {
                    ColabAuthMode::OAuth2 => {
                        "Run `colab logout` and sign in again (`ai-personas colab login`), approving all requested Google Colab scopes.".to_owned()
                    }
                    ColabAuthMode::Adc => format!("Re-authenticate ADC with Colab scopes: {ADC_LOGIN_CMD}"),
                };
                return ColabAuthStatus::ScopeIncomplete {
                    auth_mode,
                    cli_version,
                    email: parsed.email,
                    missing_scopes,
                    hint,
                };
            }
            return ColabAuthStatus::SignedIn {
                auth_mode,
                cli_version,
                email: parsed.email,
                expires_in_min: parsed.expires_in_min,
                scopes: parsed.scopes,
            };
        }
        return ColabAuthStatus::Error {
            auth_mode,
            cli_version,
            detail: format!(
                "`colab whoami` succeeded but returned unexpected output: {}",
                summarize_cli_error(&stderr_text, &stdout_text, output.status.code())
            ),
        };
    }

    if is_keyring_locked_message(&combined) {
        return ColabAuthStatus::Error {
            auth_mode,
            cli_version,
            detail: format!(
                "OS keyring is locked or unavailable ({}). Unlock your keyring or use --auth adc.",
                summarize_cli_error(&stderr_text, &stdout_text, output.status.code())
            ),
        };
    }

    let combined_lower = combined.to_ascii_lowercase();
    let oauth_url = extract_oauth_url(&combined);
    if oauth_url.is_some()
        || combined_lower.contains("to authorize colab-cli")
        || combined_lower.contains("enter the authorization code")
    {
        return ColabAuthStatus::SignedOut {
            auth_mode,
            cli_version,
            oauth_url,
            hint: oauth_sign_in_hint(),
        };
    }

    if combined_lower.contains("no valid default credentials found")
        || combined_lower.contains("gcloud auth application-default login")
        || combined_lower.contains("defaultcredentialserror")
    {
        return ColabAuthStatus::SignedOut {
            auth_mode,
            cli_version,
            oauth_url: None,
            hint: format!("Run: {ADC_LOGIN_CMD}"),
        };
    }

    if combined_lower.contains("invalid_token")
        || combined_lower.contains("invalid_grant")
        || combined_lower.contains("token has been expired or revoked")
        || combined_lower.contains("refresherror")
    {
        let hint = match auth_mode {
            ColabAuthMode::OAuth2 => {
                "Your Google Colab OAuth2 token expired or was revoked. Run `colab logout` and `ai-personas colab login`.".to_owned()
            }
            ColabAuthMode::Adc => format!(
                "Your Google ADC credentials expired or were revoked. Run: {ADC_LOGIN_CMD}"
            ),
        };
        return ColabAuthStatus::SignedOut {
            auth_mode,
            cli_version,
            oauth_url: None,
            hint,
        };
    }

    ColabAuthStatus::Error {
        auth_mode,
        cli_version,
        detail: summarize_cli_error(&stderr_text, &stdout_text, output.status.code()),
    }
}

/// Clear cached Google Colab OAuth2 credentials via `colab logout` (`Stdio::null()` stdin).
pub fn logout(colab_bin_override: Option<&str>) -> Result<(), String> {
    invalidate_auth_cache();
    let colab_bin = find_colab_binary(colab_bin_override).ok_or_else(|| {
        if let Some(raw) = colab_bin_override.map(str::trim).filter(|s| !s.is_empty()) {
            format!("Configured Google Colab CLI path '{raw}' was not found.")
        } else {
            "Google Colab CLI (`colab`) was not found. Install it with `ai-personas colab install-cli` or `uv tool install --python 3.12 --with keyrings.alt google-colab-cli` (or set `AI_PERSONAS_COLAB_BIN`).".to_owned()
        }
    })?;
    let sessions_cfg = super::sessions_config_path().filter(|p| {
        fs::symlink_metadata(p)
            .is_ok_and(|m| !crate::platform::is_reparse_or_symlink(&m) && m.is_file())
    });
    if let Some(ref cfg) = sessions_cfg {
        ensure_safe_config_path(cfg)?;
    }
    let _cfg_perms = sessions_cfg.as_deref().map(ConfigPermsGuard);

    let mut cmd = Command::new(&colab_bin);
    if let Some(ref cfg) = sessions_cfg {
        cmd.arg("--config").arg(cfg);
    }
    cmd.arg("logout");

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        LOGOUT_TIMEOUT,
        SMALL_OUTPUT_CAP,
        "sign out of Google Colab",
        ColabAuthMode::OAuth2,
        None,
        false,
        None,
    )?;

    invalidate_auth_cache();
    if !output.status.success() {
        let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
        let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
        return Err(classify_colab_error(
            "sign out of Google Colab",
            &stderr_text,
            &stdout_text,
            output.status.code(),
            ColabAuthMode::OAuth2,
            None,
            false,
        ));
    }

    Ok(())
}

/// Probe account compute-unit balance, hourly burn rate, and active assignments via `colab usage`.
pub fn probe_usage(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
) -> Result<ColabUsageInfo, String> {
    let colab_bin = require_colab_binary(colab_bin_override)?;
    let mut cmd = Command::new(&colab_bin);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    cmd.args(["--auth", auth_mode.cli_value(), "usage"]);

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        PROBE_USAGE_TIMEOUT,
        SMALL_OUTPUT_CAP,
        "fetch Colab compute-unit usage",
        auth_mode,
        None,
        false,
        None,
    )?;

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    let combined = format!("{stderr_text}\n{stdout_text}");

    if is_keyring_locked_message(&combined)
        && (!output.status.success() || looks_like_auth_prompt(&stdout_text, &stderr_text))
    {
        invalidate_auth_cache();
        return Err(classify_colab_error(
            "fetch Colab compute-unit usage",
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    if looks_like_auth_prompt(&stdout_text, &stderr_text) {
        invalidate_auth_cache();
        return Err(auth_required_message(auth_mode));
    }

    if !output.status.success() {
        return Err(classify_colab_error(
            "fetch Colab compute-unit usage",
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    let mut balance_compute_units: Option<f64> = None;
    let mut consumption_rate_hourly: Option<f64> = None;
    let mut active_assignments: Option<u32> = None;

    for line in stdout_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_colab_status_line(trimmed) {
            continue;
        }
        if let Some(val) = strip_ascii_prefix_ignore_case(trimmed, "current balance:") {
            if let Some(num) = parse_leading_f64(val) {
                balance_compute_units = Some(num);
            }
        } else if let Some(val) = strip_ascii_prefix_ignore_case(trimmed, "usage rate:") {
            if let Some(num) = parse_leading_f64(val) {
                consumption_rate_hourly = Some(num);
            }
        } else if let Some(val) = strip_ascii_prefix_ignore_case(trimmed, "active assignments:") {
            if let Some(num) = parse_leading_u32(val) {
                active_assignments = Some(num);
            }
        }
    }

    match (
        balance_compute_units,
        consumption_rate_hourly,
        active_assignments,
    ) {
        (Some(balance), Some(rate), Some(active)) => Ok(ColabUsageInfo {
            balance_compute_units: balance,
            consumption_rate_hourly: rate,
            active_assignments: active,
            probed_unix: unix_now_secs(),
        }),
        _ => Err(format!(
            "Unable to parse `colab usage` output: {}",
            summarize_cli_error(&stderr_text, &stdout_text, output.status.code())
        )),
    }
}

/// List active Colab assignments via `colab --auth <mode> [--config <path>] sessions`.
pub fn list_sessions(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: Option<&Path>,
) -> Result<Vec<ColabSessionEntry>, String> {
    let colab_bin = require_colab_binary(colab_bin_override)?;
    if let Some(cfg) = config_path {
        ensure_safe_config_path(cfg)?;
    }
    let _cfg_perms = config_path.map(ConfigPermsGuard);

    let mut cmd = Command::new(&colab_bin);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    cmd.args(["--auth", auth_mode.cli_value()]);
    if let Some(cfg) = config_path {
        cmd.arg("--config").arg(cfg);
    }
    cmd.arg("sessions");

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        LIST_SESSIONS_TIMEOUT,
        SMALL_OUTPUT_CAP,
        "list Colab sessions",
        auth_mode,
        None,
        false,
        None,
    )?;

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    let combined = format!("{stderr_text}\n{stdout_text}");

    // Note: in google-colab-cli 0.8.1, `sync_sessions()` catches `SystemExit` from ADC auth
    // failures when local state is empty and exits 0; inspect stderr before trusting exit 0.
    if is_keyring_locked_message(&combined)
        && (!output.status.success() || looks_like_auth_prompt(&stdout_text, &stderr_text))
    {
        invalidate_auth_cache();
        return Err(classify_colab_error(
            "list Colab sessions",
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    if looks_like_auth_prompt(&stdout_text, &stderr_text) {
        invalidate_auth_cache();
        return Err(auth_required_message(auth_mode));
    }

    if !output.status.success() {
        return Err(classify_colab_error(
            "list Colab sessions",
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    let mut entries = Vec::new();
    for line in stdout_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_colab_status_line(trimmed) {
            continue;
        }
        if let Some(entry) = parse_session_line(trimmed) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// Allocate a new Colab runtime via `colab --auth <mode> --config <path> new -s <name> ...`.
pub fn create_session(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    accelerator: ColabAccelerator,
    high_mem: bool,
) -> Result<String, String> {
    create_session_cancellable(
        colab_bin_override,
        auth_mode,
        config_path,
        session_name,
        accelerator,
        high_mem,
        None,
    )
}

/// Allocation parameters and optional timeout/retry budget overrides for `colab new`
/// (used by automatic accelerator fallback so secondary tiers fail over quickly).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ColabAssignBudget {
    pub(crate) accelerator: ColabAccelerator,
    pub(crate) high_mem: bool,
    pub(crate) req_timeout_secs: Option<u64>,
    pub(crate) assign_retries: Option<u64>,
}

fn contains_status_code(haystack: &str, code: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = code.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(code) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = end;
    }
    false
}

/// Returns `true` when a `colab new` allocation error reflects Google Colab capacity,
/// assign timeout, backend 5xx, precondition limit, or accelerator entitlement rather
/// than broken user authentication, missing scopes, or user cancellation.
pub(crate) fn is_assign_capacity_or_timeout_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("cancelled")
        || lower.contains("canceled")
        || lower.contains("not signed in")
        || lower.contains("authentication/authorization failed")
        || lower.contains("missing required scope")
        || lower.contains("insufficient_scope")
        || lower.contains("access_token_scope_insufficient")
        || lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("token has been expired or revoked")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
        || lower.contains("http 403")
        || lower.contains("403 forbidden")
        || lower.contains("permission_denied")
        || lower.contains("keyring is locked")
        || lower.contains("os keyring")
        || lower.contains("no valid google application default credentials")
        || lower.contains("not found. install it")
        || lower.contains("missing `colab_cli`")
        || lower.contains("no module named 'colab_cli'")
        || lower.contains("failed to launch")
        || lower.contains("invalid colab session name")
    {
        return false;
    }
    lower.contains("timed out")
        || lower.contains("readtimeout")
        || contains_status_code(&lower, "503")
        || contains_status_code(&lower, "502")
        || contains_status_code(&lower, "504")
        || contains_status_code(&lower, "412")
        || lower.contains("http 5xx")
        || lower.contains("http 400")
        || lower.contains("http 429")
        || lower.contains("service unavailable")
        || lower.contains("temporarily unavailable")
        || lower.contains("unavailable")
        || lower.contains("no backends")
        || lower.contains("capacity")
        || lower.contains("try again later")
        || lower.contains("deadline")
        || lower.contains("allocation request")
        || lower.contains("too many assignments")
        || lower.contains("toomanyassignments")
        || lower.contains("too many active sessions")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("precondition failed")
        || lower.contains("entitlement")
        || lower.contains("resource exhausted")
        || lower.contains("resource_exhausted")
        || lower.contains("cannot connect to gpu")
        || lower.contains("cannot connect to tpu")
        || lower.contains("backend rejected accelerator")
}

/// Cancellable variant of [`create_session`]: kills the `colab new` child immediately when
/// `cancel` becomes `true`, configures `COLAB_CLI_REQUEST_TIMEOUT` for slow TPU allocations,
/// and limits blind retries so HTTP 503 / capacity timeouts surface clearly.
pub fn create_session_cancellable(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    accelerator: ColabAccelerator,
    high_mem: bool,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    create_session_with_budget(
        colab_bin_override,
        auth_mode,
        config_path,
        session_name,
        ColabAssignBudget {
            accelerator,
            high_mem,
            req_timeout_secs: None,
            assign_retries: None,
        },
        cancel,
    )
}

fn compute_create_session_timeout(
    accelerator: ColabAccelerator,
    req_timeout_secs: u64,
    assign_retries: u64,
    retry_backoff_secs: u64,
    has_explicit_override: bool,
) -> Duration {
    let base_timeout = if accelerator.is_tpu() {
        CREATE_TPU_SESSION_TIMEOUT
    } else {
        CREATE_SESSION_TIMEOUT
    };
    let attempts = assign_retries.saturating_add(1);
    let total_backoff = if assign_retries == 0 {
        0
    } else {
        let shift = assign_retries.min(10) as u32;
        retry_backoff_secs.saturating_mul((1u64 << shift).saturating_sub(1))
    };
    let min_ceiling_secs = req_timeout_secs
        .saturating_add(ASSIGN_SUBPROCESS_OVERHEAD_SECS)
        .min(1800);
    let scaled_secs = attempts
        .saturating_mul(req_timeout_secs)
        .saturating_add(total_backoff)
        .saturating_add(ASSIGN_SUBPROCESS_OVERHEAD_SECS)
        .max(min_ceiling_secs)
        .min(1800);
    if has_explicit_override {
        Duration::from_secs(scaled_secs)
    } else {
        Duration::from_secs(scaled_secs).max(base_timeout)
    }
}

pub(crate) fn create_session_with_budget(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    budget: ColabAssignBudget,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let accelerator = budget.accelerator;
    let high_mem = budget.high_mem;
    let clean_name = normalize_session_name(session_name)?;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(format!(
            "Cancelled trying to allocate Colab {} runtime.",
            accelerator.colab_name()
        ));
    }
    let colab_bin = require_colab_binary(colab_bin_override)?;
    ensure_safe_config_path(config_path)?;
    let _cfg_perms = ConfigPermsGuard(config_path);

    let effective_high_mem = high_mem && accelerator.supports_high_mem();
    let public_api_status = probe_public_api_status();
    let public_api_flag = if public_api_status.enabled {
        probe_public_api_flag_placement(&colab_bin)
    } else {
        PublicApiFlagPlacement::Unsupported
    };

    let mut cmd = Command::new(&colab_bin);
    apply_noninteractive_env(&mut cmd);
    apply_public_api_env(&mut cmd, &public_api_status);
    cmd.args(["--auth", auth_mode.cli_value()])
        .arg("--config")
        .arg(config_path);
    if public_api_flag == PublicApiFlagPlacement::GlobalFlag {
        cmd.arg("--public-api");
    }
    cmd.args(["new", "-s", clean_name]);
    if public_api_flag == PublicApiFlagPlacement::NewSubcommandFlag {
        cmd.arg("--public-api");
    }
    if let Some((flag, value)) = accelerator.cli_flag_pair() {
        cmd.args([flag, value]);
    }
    if effective_high_mem {
        cmd.arg("--high-mem");
    }
    // Configure assign HTTP read timeout for cold TPU boots (240s default; Google's
    // google-colab-cli docs recommend up to 300s for v5e/v6e) and GPU retries (60s
    // per POST). Honors budget overrides and explicit user COLAB_CLI_REQUEST_TIMEOUT
    // env vars, while guarding against empty or non-numeric strings that would crash
    // `float(...)` in `colab_cli/client.py`.
    let default_req_timeout_secs: u64 = budget.req_timeout_secs.unwrap_or(if accelerator.is_tpu() {
        DEFAULT_TPU_ASSIGN_REQ_TIMEOUT_SECS
    } else {
        DEFAULT_GPU_ASSIGN_REQ_TIMEOUT_SECS
    });
    let user_req_timeout_secs = std::env::var_os("COLAB_CLI_REQUEST_TIMEOUT").and_then(|raw| {
        raw.to_string_lossy()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.ceil() as u64)
    });
    let effective_req_timeout_secs = match user_req_timeout_secs {
        Some(secs) => secs,
        None => {
            cmd.env(
                "COLAB_CLI_REQUEST_TIMEOUT",
                default_req_timeout_secs.to_string(),
            );
            default_req_timeout_secs
        }
    };

    let default_assign_retries = budget
        .assign_retries
        .unwrap_or(if accelerator.is_tpu() { 0 } else { 2 });
    let user_assign_retries = std::env::var_os("COLAB_CLI_ASSIGN_RETRIES")
        .and_then(|raw| raw.to_string_lossy().trim().parse::<u64>().ok());
    let effective_assign_retries = match user_assign_retries {
        Some(retries) => retries,
        None => {
            cmd.env(
                "COLAB_CLI_ASSIGN_RETRIES",
                default_assign_retries.to_string(),
            );
            default_assign_retries
        }
    };

    let raw_retry_backoff = std::env::var_os("COLAB_CLI_RETRY_BACKOFF");
    let user_retry_backoff_secs = raw_retry_backoff.as_ref().and_then(|v| {
        v.to_string_lossy()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.ceil() as u64)
    });
    let effective_retry_backoff_secs = match user_retry_backoff_secs {
        Some(secs) => secs,
        None => {
            if effective_assign_retries > 0 {
                cmd.env("COLAB_CLI_RETRY_BACKOFF", "2");
                2
            } else {
                if raw_retry_backoff.is_some() {
                    cmd.env_remove("COLAB_CLI_RETRY_BACKOFF");
                }
                2
            }
        }
    };

    let has_explicit_override = user_req_timeout_secs.is_some()
        || user_assign_retries.is_some()
        || user_retry_backoff_secs.is_some()
        || budget.req_timeout_secs.is_some()
        || budget.assign_retries.is_some();
    let timeout = compute_create_session_timeout(
        accelerator,
        effective_req_timeout_secs,
        effective_assign_retries,
        effective_retry_backoff_secs,
        has_explicit_override,
    );

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        timeout,
        SMALL_OUTPUT_CAP,
        &format!("allocate Colab {} runtime", accelerator.colab_name()),
        auth_mode,
        Some(accelerator),
        effective_high_mem,
        cancel,
    )?;

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));

    if !output.status.success() {
        return Err(classify_colab_error_with_ctx(ColabErrorContext {
            action: &format!("allocate Colab {} runtime", accelerator.colab_name()),
            stderr: &stderr_text,
            stdout: &stdout_text,
            exit_code: output.status.code(),
            auth_mode,
            accelerator: Some(accelerator),
            high_mem: effective_high_mem,
            req_timeout_secs: Some(effective_req_timeout_secs),
        }));
    }

    enforce_owner_only_file_if_regular(config_path);

    if let Some(endpoint) = read_session_endpoint_from_config(config_path, clean_name) {
        return Ok(endpoint);
    }

    let cleaned = strip_leading_auto_update_banner(&stdout_text);
    let summary = cleaned.trim();
    if summary.is_empty() {
        Ok(clean_name.to_owned())
    } else {
        Ok(summary.to_owned())
    }
}

/// Adopt an existing active server-side Colab assignment (for example a TPU or GPU runtime
/// started in the Google Colab Web UI, or an assignment that completed server-side after a
/// client timeout) into `config_path` under `session_name` using the official `colab_cli` SDK.
pub fn adopt_orphan_session(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    target_endpoint: &str,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let clean_name = normalize_session_name(session_name)?;
    let clean_endpoint = target_endpoint.trim();
    if clean_endpoint.is_empty()
        || clean_endpoint.len() > 160
        || clean_endpoint
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err("Invalid Colab server endpoint for session adoption.".to_owned());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(format!(
            "Cancelled trying to adopt active Colab session '{clean_endpoint}'."
        ));
    }
    let colab_bin = require_colab_binary(colab_bin_override)?;
    let py_bin = find_colab_python(&colab_bin).ok_or_else(|| {
        "Unable to locate the Python interpreter for `google-colab-cli` to adopt an active Colab session.".to_owned()
    })?;
    ensure_safe_config_path(config_path)?;
    let _cfg_perms = ConfigPermsGuard(config_path);

    const ADOPT_SCRIPT: &str = r##"import json, os, re, sys

def _safe_exc_summary(exc):
    name = type(exc).__name__
    if name == "ValidationError" or hasattr(exc, "errors"):
        return f"adopt_error: {name}"
    detail = " ".join(str(exc).split())
    if "input_value=" in detail.lower():
        return f"adopt_error: {name}"
    detail = re.sub(
        r"(?i)([\w-]+token|authorization|cookie|set-cookie|client_secret|api_key|code_verifier)((?:\\?['\"]?\s*[:=,]\s*|%(?:25)?3d|\\u003d)(?:(?:bearer|basic)\s+)?)(b?\\?['\"][^'\"\r\n]*\\?['\"]|[^\s&'\",;#)}\]]+)",
        r"\1\2[REDACTED]",
        detail,
    )
    detail = re.sub(
        r"(?i)(^|[^A-Za-z0-9_-])(token|code)(\\?['\"]\s*[:=,]\s*b?\\?['\"](?:(?:bearer|basic)\s+)?|\s*[:=]\s*b?\\?['\"](?:(?:bearer|basic)\s+)?|(?:\s*=\s*|%(?:25)?3d|\\u003d)(?:(?:bearer|basic)\s+)?)([^'\"\r\n\s&;,)}\]]+)",
        r"\1\2\3[REDACTED]",
        detail,
    )
    detail = re.sub(r"(?i)\b(bearer|basic)\s+\S+", r"\1 [REDACTED]", detail)
    if len(detail) > 240:
        detail = detail[:240] + "..."
    return f"adopt_error: {name}: {detail}" if detail else f"adopt_error: {name}"

try:
    from colab_cli.auth import AuthProvider
    from colab_cli.common import state
    from colab_cli.state import SessionState

    auth_mode, config_path, sess_name, target_ep = sys.argv[1:5]
    state.auth_provider = AuthProvider(auth_mode)
    state.config_path = os.path.abspath(config_path)
    pub_env = os.environ.get("COLAB_CLI_PUBLIC_API")
    if pub_env is not None and pub_env.strip() != "":
        low = pub_env.strip().lower()
        if low in ("1", "true", "t", "yes", "y", "on"):
            state.use_public_api = True
        elif low in ("0", "false", "f", "no", "n", "off"):
            state.use_public_api = False
    assignments = state.client.list_assignments()
    match = next((a for a in assignments if getattr(a, "endpoint", "") == target_ep), None)
    if match is None:
        sys.stderr.write(f"Server-side Colab assignment '{target_ep}' is no longer active.\n")
        sys.exit(2)
    info = match.runtime_proxy_info
    variant_name = getattr(match.variant, "name", str(match.variant))
    accel_value = getattr(match.accelerator, "value", str(match.accelerator))
    shape_name = getattr(match.machine_shape, "name", str(match.machine_shape))
    s = SessionState(
        name=sess_name,
        token=info.token,
        url=info.url,
        endpoint=match.endpoint,
        token_expires_at=info.expires_at(),
        variant=variant_name,
        accelerator=accel_value,
        machine_shape=shape_name,
    )
    state.store.add(s)
    try:
        state.history.log_event(
            sess_name,
            "session_adopted",
            {
                "endpoint": match.endpoint,
                "variant": variant_name,
                "accelerator": accel_value,
                "machine_shape": shape_name,
                "via": "adopt_orphan",
            },
        )
    except Exception:
        pass
    print(json.dumps({"endpoint": match.endpoint, "accelerator": accel_value}))
except SystemExit as exc:
    code = exc.code if isinstance(exc.code, int) else 2
    sys.exit(code)
except Exception as exc:
    sys.stderr.write(_safe_exc_summary(exc) + "\n")
    sys.exit(2)
"##;

    let script_dir = super::state_dir()
        .or_else(|| {
            config_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .ok_or_else(|| {
            "Unable to determine private Colab state directory for temporary script.".to_owned()
        })?;
    let temp_script = TempPrivateFile::create(
        &script_dir,
        ".colab-adopt",
        ".py",
        ADOPT_SCRIPT.as_bytes(),
    )?;

    let mut cmd = Command::new(&py_bin);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    cmd.arg(temp_script.path())
        .arg(auth_mode.cli_value())
        .arg(config_path)
        .args([clean_name, clean_endpoint]);

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        ADOPT_SESSION_TIMEOUT,
        SMALL_OUTPUT_CAP,
        &format!("adopt active Colab session '{clean_endpoint}'"),
        auth_mode,
        None,
        false,
        cancel,
    )?;

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(classify_colab_error(
            &format!("adopt active Colab session '{clean_endpoint}'"),
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    enforce_owner_only_file_if_regular(config_path);
    Ok(clean_endpoint.to_owned())
}

/// Terminate a Colab session via `colab --auth <mode> --config <path> stop -s <name>`.
pub fn stop_session(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
) -> Result<String, String> {
    let clean_name = normalize_session_name(session_name)?;
    let colab_bin = require_colab_binary(colab_bin_override)?;
    ensure_safe_config_path(config_path)?;
    let _cfg_perms = ConfigPermsGuard(config_path);

    let mut cmd = Command::new(&colab_bin);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    cmd.args(["--auth", auth_mode.cli_value()])
        .arg("--config")
        .arg(config_path)
        .args(["stop", "-s", clean_name]);

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        STOP_SESSION_TIMEOUT,
        SMALL_OUTPUT_CAP,
        &format!("stop Colab session '{clean_name}'"),
        auth_mode,
        None,
        false,
        None,
    )?;

    let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));

    if !output.status.success() {
        return Err(classify_colab_error(
            &format!("stop Colab session '{clean_name}'"),
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    let cleaned = strip_leading_auto_update_banner(&stdout_text);
    let summary = cleaned.trim();
    if summary.is_empty() {
        Ok(format!("Stopped Colab session '{clean_name}'."))
    } else {
        Ok(summary.to_owned())
    }
}

/// Restart the Jupyter kernel for an active Colab session.
pub fn restart_kernel(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
) -> Result<(), String> {
    let clean_name = normalize_session_name(session_name)?;
    let colab_bin = require_colab_binary(colab_bin_override)?;
    ensure_safe_config_path(config_path)?;
    let _cfg_perms = ConfigPermsGuard(config_path);

    if is_ws_exec_fallback_active() {
        return Ok(());
    }
    let mut cmd = Command::new(&colab_bin);
    apply_noninteractive_env(&mut cmd);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    cmd.args(["--auth", auth_mode.cli_value()])
        .arg("--config")
        .arg(config_path)
        .args(["restart-kernel", "-s", clean_name]);

    let output = run_colab_command_or_err(
        &mut cmd,
        None,
        RESTART_KERNEL_TIMEOUT,
        SMALL_OUTPUT_CAP,
        &format!("restart Colab kernel for '{clean_name}'"),
        auth_mode,
        None,
        false,
        None,
    )?;

    if !output.status.success() {
        let stdout_text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
        let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));
        if is_ws_proxy_upgrade_blocked_text(&stderr_text, &stdout_text) {
            return Ok(());
        }
        return Err(classify_colab_error(
            &format!("restart Colab kernel for '{clean_name}'"),
            &stderr_text,
            &stdout_text,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    Ok(())
}

/// Execute Python source in a Colab session by streaming it over stdin to
/// `colab --auth <mode> --config <path> exec -s <name> --timeout 0`
/// (with automatic pure-HTTPS Contents RPC fallback if an egress proxy rejects
/// WebSocket upgrades), guarded by a local wall-clock timeout.
pub fn exec_python(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    python_code: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    exec_python_cancellable(
        colab_bin_override,
        auth_mode,
        config_path,
        session_name,
        python_code,
        timeout_secs,
        None,
    )
}

/// Cancellable variant of [`exec_python`]: when `cancel` becomes `true`, the child process
/// group is terminated immediately via `kill_process_tree`.
pub fn exec_python_cancellable(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    python_code: &str,
    timeout_secs: u64,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    exec_python_streaming(
        colab_bin_override,
        auth_mode,
        config_path,
        session_name,
        python_code,
        timeout_secs,
        cancel,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn exec_python_streaming(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    python_code: &str,
    timeout_secs: u64,
    cancel: Option<&AtomicBool>,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    let clean_name = normalize_session_name(session_name)?;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(format!(
            "Cancelled trying to execute Python in Colab session '{clean_name}'."
        ));
    }
    let colab_bin = require_colab_binary(colab_bin_override)?;
    ensure_safe_config_path(config_path)?;
    let _cfg_perms = ConfigPermsGuard(config_path);

    if let Some(script_dir) = super::state_dir().or_else(|| {
        config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }) {
        sweep_stale_temp_scripts_once(&script_dir);
    }

    let effective_timeout = if timeout_secs == 0 {
        Duration::from_secs(600)
    } else {
        Duration::from_secs(timeout_secs)
    };

    if is_ws_exec_fallback_active() {
        if let Some(res) = run_https_exec_fallback(
            &colab_bin,
            auth_mode,
            config_path,
            clean_name,
            python_code,
            effective_timeout,
            cancel,
            on_stdout_line,
        ) {
            return res;
        }
    }

    let mut cmd = Command::new(&colab_bin);
    apply_noninteractive_env(&mut cmd);
    apply_public_api_env(&mut cmd, &probe_public_api_status());
    if std::env::var_os("HTTPS_PROXY").is_some() || std::env::var_os("https_proxy").is_some() {
        cmd.env("REQUEST_TIMEOUT", "10");
    }
    cmd.args(["--auth", auth_mode.cli_value()])
        .arg("--config")
        .arg(config_path)
        .args(["exec", "-s", clean_name, "--timeout", "0"]);

    let output = run_colab_command_or_err_streaming(
        &mut cmd,
        Some(python_code.as_bytes()),
        effective_timeout,
        EXEC_OUTPUT_CAP,
        &format!("execute Python in Colab session '{clean_name}'"),
        auth_mode,
        None,
        false,
        cancel,
        on_stdout_line,
    )?;

    let stdout_raw = String::from_utf8_lossy(&output.stdout).into_owned();
    let stdout_clean = strip_leading_auto_update_banner(&stdout_raw);
    let stderr_text = strip_ansi(&String::from_utf8_lossy(&output.stderr));

    if !output.status.success() {
        let stdout_ansi_stripped = strip_ansi(&stdout_clean);
        if is_ws_proxy_upgrade_blocked_text(&stderr_text, &stdout_ansi_stripped) {
            mark_ws_exec_fallback_cooldown();
            if let Some(res) = run_https_exec_fallback(
                &colab_bin,
                auth_mode,
                config_path,
                clean_name,
                python_code,
                effective_timeout,
                cancel,
                on_stdout_line,
            ) {
                return res;
            }
        }
        return Err(classify_colab_error(
            &format!("execute Python in Colab session '{clean_name}'"),
            &stderr_text,
            &stdout_ansi_stripped,
            output.status.code(),
            auth_mode,
            None,
            false,
        ));
    }

    clear_ws_exec_fallback_cooldown();
    Ok(stdout_clean)
}

/// Only treat explicit HTTP proxy WebSocket upgrade rejections (400/403/501,
/// 502 protocol/upgrade error, or our explicit proxy-blocked sentinel) as
/// upgrade blocks. Never latch permanent fallback on transient disconnects or
/// socket timeouts (`WebSocketConnectionClosedException`, `WebSocketTimeoutException`,
/// `"connection is already closed"`).
fn is_ws_proxy_upgrade_blocked_text(stderr: &str, stdout: &str) -> bool {
    let lower = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if lower.contains("ai_personas_ws_proxy_blocked")
        || lower.contains("websocket_upgrade_blocked_by_proxy")
        || lower.contains("handshake status 501")
    {
        return true;
    }
    if lower.contains("handshake status 502")
        && (lower.contains("protocol error")
            || lower.contains("upstream connect error")
            || lower.contains("upgrade"))
    {
        return true;
    }
    if lower.contains("handshake status 400")
        && (lower.contains("websocket")
            || lower.contains("upgrade")
            || lower.contains("bad request"))
    {
        return true;
    }
    if lower.contains("handshake status 403")
        && (lower.contains("websocket") || lower.contains("upgrade"))
    {
        return true;
    }
    if lower.contains("websocketbadstatusexception") {
        let explicit_status = lower.contains("400")
            || lower.contains("403")
            || lower.contains("501")
            || (lower.contains("502")
                && (lower.contains("protocol error")
                    || lower.contains("upstream connect error")
                    || lower.contains("upgrade")));
        if explicit_status {
            return true;
        }
    }
    false
}

/// Cooldown duration before re-probing native WebSocket transport after an
/// explicit proxy WebSocket upgrade rejection (prevents a transient proxy hiccup
/// from permanently downgrading the entire process).
const WS_EXEC_FALLBACK_COOLDOWN_SECS: u64 = 300;
const HTTPS_EXEC_ERROR_MAX_BYTES: usize = 4096;

static WS_EXEC_FALLBACK_UNTIL_SECS: AtomicU64 = AtomicU64::new(0);

fn mark_ws_exec_fallback_cooldown() {
    let until = unix_now_secs().saturating_add(WS_EXEC_FALLBACK_COOLDOWN_SECS);
    WS_EXEC_FALLBACK_UNTIL_SECS.store(until, Ordering::Release);
}

fn clear_ws_exec_fallback_cooldown() {
    WS_EXEC_FALLBACK_UNTIL_SECS.store(0, Ordering::Release);
}

fn is_ws_exec_fallback_active_at(until_secs: u64, now_secs: u64, env_force: bool) -> bool {
    env_force || (until_secs > 0 && now_secs < until_secs)
}

pub fn is_ws_exec_fallback_active() -> bool {
    let env_force = std::env::var("AI_PERSONAS_COLAB_HTTPS_RPC")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });
    is_ws_exec_fallback_active_at(
        WS_EXEC_FALLBACK_UNTIL_SECS.load(Ordering::Acquire),
        unix_now_secs(),
        env_force,
    )
}

fn private_temp_staging_dir() -> Result<PathBuf, String> {
    #[cfg(unix)]
    let uid_tag = unsafe { libc::geteuid() }.to_string();
    #[cfg(not(unix))]
    let uid_tag = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_owned())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let dir = std::env::temp_dir().join(format!("ai-personas-colab-{uid_tag}"));
    ensure_private_directory(&dir)?;
    Ok(dir)
}

fn cap_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    const SUFFIX: &str = "…[truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_owned();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{SUFFIX}", &s[..end])
}

fn format_https_exec_fallback_error(
    clean_name: &str,
    stderr: &str,
    stdout: &str,
    exit_code: Option<i32>,
    auth_mode: ColabAuthMode,
) -> String {
    let classified = classify_colab_error(
        &format!("execute Python over pure HTTPS in Colab session '{clean_name}'"),
        stderr,
        stdout,
        exit_code,
        auth_mode,
        None,
        false,
    );
    let redacted = redact_secrets(&classified);
    cap_utf8_bytes(&redacted, HTTPS_EXEC_ERROR_MAX_BYTES)
}

#[allow(clippy::too_many_arguments)]
fn run_https_exec_fallback(
    colab_bin: &Path,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    clean_name: &str,
    python_code: &str,
    effective_timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Option<Result<String, String>> {
    let colab_py = find_colab_python(colab_bin)?;
    let script_dir = match super::state_dir().or_else(|| {
        config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }) {
        Some(dir) => {
            ensure_private_directory(&dir).ok()?;
            dir
        }
        None => private_temp_staging_dir().ok()?,
    };
    let proxy_py = super::remote_server::write_kernel_proxy_script(&script_dir).ok()?;
    let mut fb_cmd = Command::new(&colab_py);
    apply_noninteractive_env(&mut fb_cmd);
    apply_public_api_env(&mut fb_cmd, &probe_public_api_status());
    fb_cmd
        .arg(&proxy_py)
        .arg("--https-exec")
        .args(["--auth", auth_mode.cli_value()])
        .arg("--config")
        .arg(config_path)
        .args(["--session", clean_name])
        .args(["--exec-timeout", &effective_timeout.as_secs().to_string()]);
    match run_colab_command_or_err_streaming(
        &mut fb_cmd,
        Some(python_code.as_bytes()),
        effective_timeout,
        EXEC_OUTPUT_CAP,
        &format!("execute Python over pure HTTPS in Colab session '{clean_name}'"),
        auth_mode,
        None,
        false,
        cancel,
        on_stdout_line,
    ) {
        Ok(fb_out) if fb_out.status.success() => {
            let fb_raw = String::from_utf8_lossy(&fb_out.stdout).into_owned();
            Some(Ok(strip_leading_auto_update_banner(&fb_raw)))
        }
        Ok(fb_out) => {
            let fb_err = strip_ansi(&String::from_utf8_lossy(&fb_out.stderr));
            let fb_std = strip_ansi(&String::from_utf8_lossy(&fb_out.stdout));
            Some(Err(format_https_exec_fallback_error(
                clean_name,
                &fb_err,
                &fb_std,
                fb_out.status.code(),
                auth_mode,
            )))
        }
        Err(e) => Some(Err(cap_utf8_bytes(
            &redact_secrets(&e),
            HTTPS_EXEC_ERROR_MAX_BYTES,
        ))),
    }
}

static SSH_KEY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct TempSshKeyCleanup {
    key_path: PathBuf,
    pub_path: PathBuf,
}

impl Drop for TempSshKeyCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.key_path);
        let _ = fs::remove_file(&self.pub_path);
    }
}

/// Ensure a dedicated `ed25519` SSH keypair exists in `data_dir()` with `0o700` dir / `0o600` key.
pub fn ensure_ssh_key() -> Result<PathBuf, String> {
    let dir = super::data_dir()
        .ok_or_else(|| "Unable to determine AI Personas Colab data directory.".to_owned())?;
    let key_path = super::ssh_key_path()
        .ok_or_else(|| "Unable to determine AI Personas Colab SSH key path.".to_owned())?;

    ensure_private_directory(&dir)?;
    let key_parent = key_path.parent().unwrap_or(&dir);
    if key_parent != dir {
        ensure_private_directory(key_parent)?;
    }

    let _inproc_guard = SSH_KEY_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock_path = key_parent.join(".id_ed25519.lock");
    let _file_lock = acquire_exclusive_file_lock(&lock_path, SSH_KEYGEN_TIMEOUT, "Colab SSH key")?;

    let pub_path = append_suffix(&key_path, ".pub");

    let key_exists = match fs::symlink_metadata(&key_path) {
        Ok(meta) => {
            if crate::platform::is_reparse_or_symlink(&meta) {
                return Err(format!(
                    "Refusing to use symlinked SSH private key path: {}",
                    key_path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "Colab SSH private key path is not a regular file: {}",
                    key_path.display()
                ));
            }
            meta.len() > 0
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "Failed to inspect Colab SSH private key {}: {err}",
                key_path.display()
            ));
        }
    };

    let pub_exists = match fs::symlink_metadata(&pub_path) {
        Ok(meta) => {
            if crate::platform::is_reparse_or_symlink(&meta) {
                return Err(format!(
                    "Refusing to use symlinked SSH public key path: {}",
                    pub_path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "Colab SSH public key path is not a regular file: {}",
                    pub_path.display()
                ));
            }
            meta.len() > 0
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "Failed to inspect Colab SSH public key {}: {err}",
                pub_path.display()
            ));
        }
    };

    if key_exists {
        enforce_owner_only_file(&key_path)?;
        if !pub_exists {
            regenerate_public_key(&key_path, &pub_path)?;
        }
        return Ok(key_path);
    }

    let ssh_keygen = find_openssh_binary("ssh-keygen").ok_or_else(|| {
        "OpenSSH `ssh-keygen` was not found on PATH or standard OS locations. Install OpenSSH client or use the Jupyter kernel proxy fallback.".to_owned()
    })?;

    static SSH_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SSH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_key_path = key_parent.join(format!(
        ".id_ed25519.tmp.{}.{}.{seq}",
        std::process::id(),
        unix_now_nanos()
    ));
    let tmp_pub_path = append_suffix(&tmp_key_path, ".pub");
    let _tmp_cleanup = TempSshKeyCleanup {
        key_path: tmp_key_path.clone(),
        pub_path: tmp_pub_path.clone(),
    };

    let mut cmd = Command::new(&ssh_keygen);
    cmd.args(["-t", "ed25519", "-N", "", "-C", "ai-personas-colab", "-f"])
        .arg(&tmp_key_path);

    match run_command_guarded(
        &mut cmd,
        None,
        SSH_KEYGEN_TIMEOUT,
        SMALL_OUTPUT_CAP,
        None,
        false,
    ) {
        CmdRunOutcome::Completed(out) if out.status.success() => {}
        CmdRunOutcome::Completed(out) => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&out.stderr));
            return Err(format!(
                "Failed to generate Colab SSH keypair via `ssh-keygen`: {}",
                summarize_cli_error(&stderr_text, &stdout_text, out.status.code())
            ));
        }
        CmdRunOutcome::SpawnError(err) => {
            return Err(format!("Failed to launch `ssh-keygen`: {err}"));
        }
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            if tail.is_empty() || tail == "command failed with no output" {
                return Err(format!("Failed waiting for `ssh-keygen`: {err}"));
            }
            return Err(format!("Failed waiting for `ssh-keygen`: {err} ({tail})"));
        }
        CmdRunOutcome::TimedOut { stdout, stderr }
        | CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            return Err(format!(
                "Timed out after {}s generating Colab SSH keypair{detail_suffix}.",
                SSH_KEYGEN_TIMEOUT.as_secs()
            ));
        }
        CmdRunOutcome::Cancelled => {
            return Err("Cancelled generating Colab SSH keypair.".to_owned());
        }
    }

    let created_meta = fs::symlink_metadata(&tmp_key_path).map_err(|err| {
        format!(
            "`ssh-keygen` succeeded but private key {} was not created: {err}",
            tmp_key_path.display()
        )
    })?;
    if crate::platform::is_reparse_or_symlink(&created_meta) || !created_meta.is_file() {
        return Err(format!(
            "Generated SSH private key at {} is not a regular file.",
            tmp_key_path.display()
        ));
    }

    let created_pub_meta = fs::symlink_metadata(&tmp_pub_path).map_err(|err| {
        format!(
            "`ssh-keygen` succeeded but public key {} was not created: {err}",
            tmp_pub_path.display()
        )
    })?;
    if crate::platform::is_reparse_or_symlink(&created_pub_meta) || !created_pub_meta.is_file() {
        return Err(format!(
            "Generated SSH public key at {} is not a regular file.",
            tmp_pub_path.display()
        ));
    }

    enforce_owner_only_file(&tmp_key_path)?;
    enforce_owner_only_file(&tmp_pub_path)?;

    // Remove empty/stale key files so rename succeeds cleanly on all platforms.
    remove_regular_file_if_exists(&key_path).map_err(|err| {
        format!(
            "Failed to remove stale Colab SSH private key {}: {err}",
            key_path.display()
        )
    })?;
    remove_regular_file_if_exists(&pub_path).map_err(|err| {
        format!(
            "Failed to remove stale Colab SSH public key {}: {err}",
            pub_path.display()
        )
    })?;

    fs::rename(&tmp_pub_path, &pub_path).map_err(|err| {
        format!(
            "Failed to atomically place Colab SSH public key {}: {err}",
            pub_path.display()
        )
    })?;
    fs::rename(&tmp_key_path, &key_path).map_err(|err| {
        format!(
            "Failed to atomically place Colab SSH private key {}: {err}",
            key_path.display()
        )
    })?;

    enforce_owner_only_file(&key_path)?;
    enforce_owner_only_file(&pub_path)?;
    Ok(key_path)
}

/// Interactive terminal login (`ai-personas colab login`): runs `colab --auth <mode> whoami`
/// inheriting stdin/stdout/stderr, then re-probes auth status.
pub fn login_interactive(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
) -> Result<ColabAuthStatus, String> {
    login_interactive_impl(colab_bin_override, auth_mode, false)
}

/// Interactive terminal login for `--json` CLI commands: runs `colab --auth <mode> whoami`
/// with stdin/stderr inherited and child stdout redirected to stderr so parent stdout stays
/// pure JSON, then re-probes auth status.
pub fn login_interactive_to_stderr(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
) -> Result<ColabAuthStatus, String> {
    login_interactive_impl(colab_bin_override, auth_mode, true)
}

fn login_interactive_impl(
    colab_bin_override: Option<&str>,
    auth_mode: ColabAuthMode,
    redirect_stdout_to_stderr: bool,
) -> Result<ColabAuthStatus, String> {
    let colab_bin = require_colab_binary(colab_bin_override)?;
    let mut cmd = Command::new(&colab_bin);
    strip_unrelated_host_secret_env(&mut cmd);
    apply_headless_linux_keyring_env(&mut cmd);
    cmd.args(["--auth", auth_mode.cli_value(), "whoami"])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit());

    if !redirect_stdout_to_stderr {
        cmd.stdout(Stdio::inherit());
        let _status: ExitStatus = cmd.status().map_err(|err| {
            format!(
                "Failed to launch interactive Google Colab login ({}): {err}",
                colab_bin.display()
            )
        })?;
        invalidate_auth_cache();
        let auth_gen = AUTH_GENERATION.load(Ordering::Acquire);
        let probed = probe_auth_with_bin(&colab_bin, auth_mode);
        save_cached_auth(&colab_bin, auth_mode, &probed, auth_gen);
        return Ok(probed);
    }

    if let Some(stderr_stdio) = duplicate_stderr_stdio() {
        cmd.stdout(stderr_stdio);
        let _status: ExitStatus = cmd.status().map_err(|err| {
            format!(
                "Failed to launch interactive Google Colab login ({}): {err}",
                colab_bin.display()
            )
        })?;
        invalidate_auth_cache();
        let auth_gen = AUTH_GENERATION.load(Ordering::Acquire);
        let probed = probe_auth_with_bin(&colab_bin, auth_mode);
        save_cached_auth(&colab_bin, auth_mode, &probed, auth_gen);
        return Ok(probed);
    }

    cmd.stdout(Stdio::piped()).env("PYTHONUNBUFFERED", "1");
    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "Failed to launch interactive Google Colab login ({}): {err}",
            colab_bin.display()
        )
    })?;

    let forward_done = Arc::new((Mutex::new(false), Condvar::new()));
    let forward_handle = child.stdout.take().map(|mut pipe| {
        let shared = Arc::clone(&forward_done);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut err_out = io::stderr().lock();
                        let _ = err_out.write_all(&buf[..n]);
                        let _ = err_out.flush();
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let (lock, cvar) = &*shared;
            let mut done = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *done = true;
            cvar.notify_all();
        })
    });

    let _status: ExitStatus = child.wait().map_err(|err| {
        format!(
            "Failed waiting for interactive Google Colab login ({}): {err}",
            colab_bin.display()
        )
    })?;

    if let Some(handle) = forward_handle {
        let (lock, cvar) = &*forward_done;
        let deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
        let mut done = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_done, wait_res) = cvar
                .wait_timeout(done, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            done = next_done;
            if wait_res.timed_out() {
                break;
            }
        }
        let finished = *done;
        drop(done);
        if finished {
            let _ = handle.join();
        }
    }

    invalidate_auth_cache();
    let auth_gen = AUTH_GENERATION.load(Ordering::Acquire);
    let probed = probe_auth_with_bin(&colab_bin, auth_mode);
    save_cached_auth(&colab_bin, auth_mode, &probed, auth_gen);
    Ok(probed)
}

fn duplicate_stderr_stdio() -> Option<Stdio> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(Stdio::from)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

static AUTO_INSTALL_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        crate::platform::unlock_file(&self.file);
    }
}

fn acquire_exclusive_file_lock(
    lock_path: &Path,
    timeout: Duration,
    label: &str,
) -> Result<FileLockGuard, String> {
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_directory(parent)?;
    }
    validate_regular_or_missing(lock_path, label)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(lock_path).map_err(|err| {
        format!(
            "Failed to open {label} lock {}: {err}",
            lock_path.display()
        )
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        match crate::platform::try_lock_exclusive(&file) {
            Ok(true) => return Ok(FileLockGuard { file }),
            Ok(false) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Timed out waiting for {label} lock ({}). Another process may still be running.",
                        lock_path.display()
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                return Err(format!(
                    "Failed to acquire {label} lock {}: {err}",
                    lock_path.display()
                ));
            }
        }
    }
}

struct InstallLockGuard {
    _file_lock: Option<FileLockGuard>,
    _inproc_guard: std::sync::MutexGuard<'static, ()>,
}

fn acquire_install_locks() -> Result<InstallLockGuard, String> {
    let lock = AUTO_INSTALL_LOCK.get_or_init(|| std::sync::Mutex::new(()));
    let inproc_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let file_lock = if let Some(state_dir) = super::state_dir() {
        Some(acquire_exclusive_file_lock(
            &state_dir.join("colab-install.lock"),
            UV_INSTALL_TIMEOUT,
            "Colab CLI install",
        )?)
    } else {
        None
    };
    Ok(InstallLockGuard {
        _file_lock: file_lock,
        _inproc_guard: inproc_guard,
    })
}

fn check_uv_bootstrap_outcome(outcome: CmdRunOutcome) -> Result<(), String> {
    match outcome {
        CmdRunOutcome::Completed(out) if out.status.success() => Ok(()),
        CmdRunOutcome::Completed(out) => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&out.stderr));
            Err(format!(
                "Failed to automatically install `uv`: {}",
                summarize_cli_error(&stderr_text, &stdout_text, out.status.code())
            ))
        }
        CmdRunOutcome::SpawnError(err) => Err(format!("Failed to launch `uv` installer: {err}")),
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            if tail.is_empty() || tail == "command failed with no output" {
                Err(format!("Failed waiting for `uv` installer: {err}"))
            } else {
                Err(format!("Failed waiting for `uv` installer: {err} ({tail})"))
            }
        }
        CmdRunOutcome::TimedOut { stdout, stderr }
        | CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            Err(format!(
                "Timed out after 120s automatically installing `uv`{detail_suffix}."
            ))
        }
        CmdRunOutcome::Cancelled => Err("Cancelled automatically installing `uv`.".to_owned()),
    }
}

fn ensure_uv_binary() -> Result<PathBuf, String> {
    if let Some(uv) = find_uv_binary() {
        return Ok(uv);
    }
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.env("UV_NO_MODIFY_PATH", "1")
            .args(["-c", "curl -LsSf https://astral.sh/uv/install.sh | sh"]);
        let outcome = run_command_guarded(
            &mut cmd,
            None,
            Duration::from_secs(120),
            SMALL_OUTPUT_CAP,
            None,
            false,
        );
        check_uv_bootstrap_outcome(outcome)?;
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("powershell");
        cmd.env("UV_NO_MODIFY_PATH", "1").args([
            "-ExecutionPolicy",
            "ByPass",
            "-NoProfile",
            "-Command",
            "irm https://astral.sh/uv/install.ps1 | iex",
        ]);
        let outcome = run_command_guarded(
            &mut cmd,
            None,
            Duration::from_secs(120),
            SMALL_OUTPUT_CAP,
            None,
            false,
        );
        check_uv_bootstrap_outcome(outcome)?;
    }
    find_uv_binary().ok_or_else(|| {
        "Could not locate or automatically install `uv`. Install `uv` (https://docs.astral.sh/uv/) or install `google-colab-cli` via `pip install google-colab-cli`.".to_owned()
    })
}

/// Return the `colab` binary if installed, or seamlessly install `google-colab-cli`
/// (bootstrapping `uv` first if needed) on the local machine.
pub fn ensure_colab_binary(colab_bin_override: Option<&str>) -> Result<PathBuf, String> {
    if let Some(found) = find_colab_binary(colab_bin_override) {
        return Ok(found);
    }
    if colab_bin_override.is_some_and(|s| !s.trim().is_empty()) {
        return Err(format!(
            "Configured Google Colab CLI path '{}' was not found.",
            colab_bin_override.unwrap_or_default().trim()
        ));
    }
    #[cfg(windows)]
    if parse_env_bool("AI_PERSONAS_ALLOW_WINDOWS_COLAB_CLI") != Some(true) {
        return Err(
            "`google-colab-cli` currently supports Linux and macOS only. Run AI Personas inside WSL2 on Windows, or set `AI_PERSONAS_ALLOW_WINDOWS_COLAB_CLI=1` to override and attempt installation anyway."
                .to_owned(),
        );
    }
    let _locks = acquire_install_locks()?;
    if let Some(found) = find_colab_binary(None) {
        return Ok(found);
    }
    install_colab_cli_via_uv_locked()
}

/// Install `google-colab-cli` in an isolated Python tool environment via `uv`
/// (automatically bootstrapping `uv` if it is not yet installed).
pub fn install_colab_cli_via_uv() -> Result<PathBuf, String> {
    #[cfg(windows)]
    if parse_env_bool("AI_PERSONAS_ALLOW_WINDOWS_COLAB_CLI") != Some(true) {
        return Err(
            "`google-colab-cli` currently supports Linux and macOS only. Run AI Personas inside WSL2 on Windows, or set `AI_PERSONAS_ALLOW_WINDOWS_COLAB_CLI=1` to override and attempt installation anyway."
                .to_owned(),
        );
    }
    let _locks = acquire_install_locks()?;
    install_colab_cli_via_uv_locked()
}

fn install_colab_cli_via_uv_locked() -> Result<PathBuf, String> {
    let uv_bin = ensure_uv_binary()?;

    let mut cmd = Command::new(&uv_bin);
    cmd.args([
        "tool",
        "install",
        "--python",
        "3.12",
        "--with",
        "keyrings.alt",
        "google-colab-cli",
    ]);

    match run_command_guarded(
        &mut cmd,
        None,
        UV_INSTALL_TIMEOUT,
        SMALL_OUTPUT_CAP,
        None,
        false,
    ) {
        CmdRunOutcome::Completed(out) if out.status.success() => {}
        CmdRunOutcome::Completed(out) => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&out.stderr));
            return Err(format!(
                "`uv tool install --python 3.12 --with keyrings.alt google-colab-cli` failed: {}",
                summarize_cli_error(&stderr_text, &stdout_text, out.status.code())
            ));
        }
        CmdRunOutcome::SpawnError(err) => {
            return Err(format!(
                "Failed to launch `uv` at {}: {err}",
                uv_bin.display()
            ));
        }
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            if tail.is_empty() || tail == "command failed with no output" {
                return Err(format!(
                    "Failed waiting for `uv` at {}: {err}",
                    uv_bin.display()
                ));
            }
            return Err(format!(
                "Failed waiting for `uv` at {}: {err} ({tail})",
                uv_bin.display()
            ));
        }
        CmdRunOutcome::TimedOut { stdout, stderr }
        | CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            return Err(format!(
                "Timed out after {}s installing `google-colab-cli` via `uv`{detail_suffix}.",
                UV_INSTALL_TIMEOUT.as_secs()
            ));
        }
        CmdRunOutcome::Cancelled => {
            return Err("Cancelled installing `google-colab-cli` via `uv`.".to_owned());
        }
    }

    find_colab_binary(None).ok_or_else(|| {
        "`uv tool install --python 3.12 --with keyrings.alt google-colab-cli` succeeded, but the `colab` binary was not found on PATH or standard uv tool directories. Add `~/.local/bin` to PATH or set `AI_PERSONAS_COLAB_BIN`."
            .to_owned()
    })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

enum CmdRunOutcome {
    Completed(Output),
    SpawnError(io::Error),
    WaitError {
        err: String,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut { stdout: Vec<u8>, stderr: Vec<u8> },
    TracebackHang { stdout: Vec<u8>, stderr: Vec<u8> },
    Cancelled,
}

enum WaitOutcome {
    Exited(ExitStatus),
    TimedOut,
    TracebackHang,
    Cancelled,
    Error(String),
}

const GUARDED_TAIL_CAP: usize = 64 * 1024;

struct GuardedPipeState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_tail: Vec<u8>,
    stderr_tail: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    stdout_done: bool,
    stderr_done: bool,
    stdin_done: bool,
    detached: bool,
    last_activity: Instant,
}

fn push_rolling_tail(tail: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) {
    if chunk.is_empty() || max_bytes == 0 {
        return;
    }
    if chunk.len() >= max_bytes {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - max_bytes..]);
        return;
    }
    let total = tail.len() + chunk.len();
    if total > max_bytes {
        let drop_n = total - max_bytes;
        tail.drain(..drop_n);
    }
    tail.extend_from_slice(chunk);
}

fn drain_pipe_bounded(
    mut pipe: impl Read,
    cap: usize,
    shared: Arc<(Mutex<GuardedPipeState>, Condvar)>,
    is_stderr: bool,
) {
    let mut buf = [0u8; 8192];
    let mut captured: usize = 0;
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let (lock, _) = &*shared;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.last_activity = Instant::now();
                if guard.detached {
                    captured = cap;
                    continue;
                }
                let tail_target = if is_stderr {
                    &mut guard.stderr_tail
                } else {
                    &mut guard.stdout_tail
                };
                push_rolling_tail(tail_target, &buf[..n], GUARDED_TAIL_CAP);
                if captured < cap {
                    let keep = n.min(cap - captured);
                    let target = if is_stderr {
                        &mut guard.stderr
                    } else {
                        &mut guard.stdout
                    };
                    target.extend_from_slice(&buf[..keep]);
                    captured += keep;
                    if keep < n {
                        if is_stderr {
                            guard.stderr_truncated = true;
                        } else {
                            guard.stdout_truncated = true;
                        }
                    }
                } else if is_stderr {
                    guard.stderr_truncated = true;
                } else {
                    guard.stdout_truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let (lock, cvar) = &*shared;
    let mut guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if is_stderr {
        guard.stderr_done = true;
    } else {
        guard.stdout_done = true;
    }
    cvar.notify_all();
}

#[cfg(target_os = "linux")]
fn is_dbus_session_bus_reachable() -> bool {
    let Some(raw) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") else {
        return false;
    };
    let addr = raw.to_string_lossy();
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return false;
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        if let Some(rest) = entry.strip_prefix("unix:") {
            for kv in rest.split(',') {
                if let Some(path) = kv.strip_prefix("path=") {
                    if !path.is_empty()
                        && std::os::unix::net::UnixStream::connect(path).is_ok()
                    {
                        return true;
                    }
                } else if kv == "runtime=yes" {
                    if let Some(runtime_dir) = env_abs_dir("XDG_RUNTIME_DIR") {
                        if std::os::unix::net::UnixStream::connect(runtime_dir.join("bus")).is_ok()
                        {
                            return true;
                        }
                    }
                } else if kv.starts_with("abstract=") {
                    return true;
                }
            }
        } else if !entry.is_empty() {
            return true;
        }
    }
    false
}

fn apply_headless_linux_keyring_env(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        let has_cmd_backend = cmd.get_envs().any(|(k, v)| {
            k.to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("PYTHON_KEYRING_BACKEND"))
                && v.is_some_and(|val| !val.to_string_lossy().trim().is_empty())
        });
        let has_env_backend = std::env::var_os("PYTHON_KEYRING_BACKEND")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if has_cmd_backend || has_env_backend || is_dbus_session_bus_reachable() {
            return;
        }
        let data_root = env_abs_dir("XDG_DATA_HOME")
            .or_else(|| crate::platform::home_dir().map(|h| h.join(".local").join("share")));
        if let Some(root) = data_root {
            let keyring_dir = root.join("python_keyring");
            let _ = ensure_private_directory(&keyring_dir);
            let cfg_file = keyring_dir.join("keyring_pass.cfg");
            if cfg_file.exists() {
                let _ = enforce_owner_only_file(&cfg_file);
            }
        }
        cmd.env(
            "PYTHON_KEYRING_BACKEND",
            "keyrings.alt.file.PlaintextKeyring",
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
    }
}

pub(super) fn apply_bridge_subprocess_env(cmd: &mut Command) {
    apply_noninteractive_env_with_ws_timeout(cmd, BRIDGE_WS_REQUEST_TIMEOUT_SECS);
    let pub_status = probe_public_api_status();
    apply_public_api_env(cmd, &pub_status);
}

pub(super) fn proxy_command_env_prefix() -> String {
    #[cfg(not(unix))]
    {
        return String::new();
    }
    #[cfg(unix)]
    {
    let mut parts: Vec<String> = Vec::new();
    let pub_status = probe_public_api_status();
    if pub_status.enabled {
        let has_env_flag = std::env::var_os("COLAB_CLI_PUBLIC_API")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_env_flag {
            parts.push("COLAB_CLI_PUBLIC_API=1".to_owned());
        }
        if let Some(proj) = pub_status
            .quota_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if validate_gcp_project_id(proj).is_ok()
                && std::env::var_os("GOOGLE_CLOUD_QUOTA_PROJECT")
                    .is_none_or(|v| v.to_string_lossy().trim().is_empty())
            {
                parts.push(format!("GOOGLE_CLOUD_QUOTA_PROJECT={proj}"));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let has_env_backend = std::env::var_os("PYTHON_KEYRING_BACKEND")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_env_backend && !is_dbus_session_bus_reachable() {
            let data_root = env_abs_dir("XDG_DATA_HOME")
                .or_else(|| crate::platform::home_dir().map(|h| h.join(".local").join("share")));
            if let Some(root) = data_root {
                let keyring_dir = root.join("python_keyring");
                let _ = ensure_private_directory(&keyring_dir);
                let cfg_file = keyring_dir.join("keyring_pass.cfg");
                if cfg_file.exists() {
                    let _ = enforce_owner_only_file(&cfg_file);
                }
            }
            parts.push(
                "PYTHON_KEYRING_BACKEND=keyrings.alt.file.PlaintextKeyring".to_owned(),
            );
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("env {} ", parts.join(" "))
    }
    }
}

fn is_colab_allowed_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.starts_with("COLAB_CLI_")
        || upper.starts_with("CLOUDSDK_")
        || matches!(
            upper.as_str(),
            "AI_PERSONAS_COLAB_BIN"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "GOOGLE_APPLICATION_CREDENTIALS_JSON"
                | "GOOGLE_CREDENTIALS"
                | "GOOGLE_AUTH_CREDENTIALS"
                | "GOOGLE_IMPERSONATE_SERVICE_ACCOUNT"
                | "GOOGLE_API_CERTIFICATE_CONFIG"
                | "GOOGLE_CLOUD_QUOTA_PROJECT"
                | "GOOGLE_CLOUD_PROJECT"
                | "GCLOUD_PROJECT"
                | "PYTHON_KEYRING_BACKEND"
                | "COLAB_RELEASE_TAG"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "REQUESTS_CA_BUNDLE"
                | "CURL_CA_BUNDLE"
                | "NODE_EXTRA_CA_CERTS"
                | "NO_GCE_CHECK"
        )
}

fn strip_unrelated_host_secret_env(cmd: &mut Command) {
    for (k, v) in std::env::vars_os() {
        let key = k.to_string_lossy();
        if is_colab_allowed_env_key(&key) {
            continue;
        }
        if crate::secret_hygiene::is_secret_env_key(&key)
            || crate::secret_hygiene::env_value_contains_secret(&key, &v.to_string_lossy())
        {
            cmd.env_remove(&k);
        }
    }
}

fn apply_noninteractive_env(cmd: &mut Command) {
    apply_noninteractive_env_with_ws_timeout(cmd, DEFAULT_WS_REQUEST_TIMEOUT_SECS);
}

fn apply_noninteractive_env_with_ws_timeout(cmd: &mut Command, default_ws_timeout: &str) {
    strip_unrelated_host_secret_env(cmd);
    cmd.env("PYTHONUNBUFFERED", "1")
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE");
    apply_headless_linux_keyring_env(cmd);
    // Prevent 12-second hangs polling 169.254.169.254 on non-GCP hosts when ADC is unconfigured.
    let has_gac = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let no_gce_val = std::env::var_os("NO_GCE_CHECK")
        .map(|v| v.to_string_lossy().trim().to_ascii_lowercase());
    let explicitly_disabled =
        matches!(no_gce_val.as_deref(), Some("false") | Some("0") | Some("no"));
    if !has_gac && !explicitly_disabled {
        cmd.env("NO_GCE_CHECK", "True");
    }
    let has_explicit_req_timeout = cmd.get_envs().any(|(k, v)| {
        k.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("COLAB_CLI_REQUEST_TIMEOUT"))
            && v.is_some_and(|val| !val.to_string_lossy().trim().is_empty())
    });
    if !has_explicit_req_timeout
        && std::env::var_os("COLAB_CLI_REQUEST_TIMEOUT")
            .is_some_and(|v| v.to_string_lossy().trim().is_empty())
    {
        cmd.env_remove("COLAB_CLI_REQUEST_TIMEOUT");
    }
    // Give jupyter_kernel_client a WebSocket handshake timeout (`45s` for CLI commands
    // such as `colab exec`/bootstrap, `15s` for bridge subprocesses so cold-start retries
    // stay well within the bridge verification budget) unless overridden via REQUEST_TIMEOUT.
    let has_explicit_ws_timeout = cmd.get_envs().any(|(k, v)| {
        k.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("REQUEST_TIMEOUT"))
            && v.is_some_and(|val| !val.to_string_lossy().trim().is_empty())
    });
    let has_env_ws_timeout = std::env::var_os("REQUEST_TIMEOUT")
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if !has_explicit_ws_timeout && !has_env_ws_timeout {
        cmd.env("REQUEST_TIMEOUT", default_ws_timeout);
    }
}

fn tail_utf8_lossy(bytes: &[u8], max_bytes: usize) -> String {
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        bytes
    };
    strip_ansi(&String::from_utf8_lossy(slice))
}

fn looks_like_python_exception_line(trimmed: &str) -> bool {
    let head = trimmed
        .split_once(':')
        .map_or(trimmed, |(left, _)| left)
        .trim();
    if head.is_empty()
        || head.len() > 128
        || head.contains(char::is_whitespace)
        || !head
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return false;
    }
    let leaf = head.rsplit('.').next().unwrap_or(head);
    if leaf.is_empty() || !leaf.as_bytes()[0].is_ascii_uppercase() || leaf.ends_with("Warning") {
        return false;
    }
    leaf.ends_with("Error")
        || leaf.ends_with("Exception")
        || leaf.ends_with("Timeout")
        || leaf.ends_with("Interrupt")
        || leaf == "Exit"
        || leaf == "SystemExit"
}

fn is_plausible_traceback_body_line(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || is_rich_box_border_line(trimmed)
        || is_rich_box_frame_line(trimmed)
        || is_rich_code_or_location_line(trimmed)
        || trimmed.starts_with("During handling of the above exception")
        || trimmed.starts_with("The above exception was the direct cause")
        || trimmed.starts_with("[Previous line repeated")
        || trimmed.starts_with("...")
        || raw.starts_with([' ', '\t'])
    {
        return true;
    }
    looks_like_python_exception_line(trimmed)
}

fn is_terminal_connection_lost_line(trimmed: &str) -> bool {
    trimmed.contains("RuntimeError: Connection was lost")
        || trimmed.contains("WebSocketConnectionClosedException")
        || trimmed.contains("WebSocketTimeoutException")
        || trimmed.contains("Connection to remote host was lost")
        || trimmed.starts_with("[ai-personas-colab] FATAL:")
}

fn stream_ends_with_fatal_python_traceback(text: &str) -> bool {
    if text.trim().is_empty() || text.contains("AI_PERSONAS_COLAB_READY_JSON:") {
        return false;
    }
    let lines: Vec<&str> = text.lines().collect();

    // Locate the very last meaningful non-empty, non-border line in the stream.
    let mut last_meaningful_idx: Option<usize> = None;
    let mut last_meaningful_clean = String::new();
    for (idx, raw) in lines.iter().enumerate().rev() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || is_rich_box_border_line(trimmed)
            || trimmed.chars().all(|c| matches!(c, '^' | '~' | ' '))
        {
            continue;
        }
        let candidate = if is_rich_box_frame_line(trimmed) {
            trimmed
                .trim_matches(|c: char| c.is_whitespace() || is_box_drawing_char(c) || c == '|')
                .trim()
        } else {
            trimmed
        };
        if candidate.is_empty() {
            continue;
        }
        last_meaningful_idx = Some(idx);
        last_meaningful_clean = candidate.to_owned();
        break;
    }

    let Some(end_idx) = last_meaningful_idx else {
        return false;
    };

    if is_terminal_connection_lost_line(&last_meaningful_clean) {
        return true;
    }

    // Require the very last meaningful line to be a genuine Python exception line
    // (never a warning or normal log line), preceded within a bounded traceback window
    // by `Traceback (most recent call last)` with only traceback/frame lines in between.
    if !looks_like_python_exception_line(&last_meaningful_clean) {
        return false;
    }

    let scan_start = end_idx.saturating_sub(120);
    let mut tb_idx: Option<usize> = None;
    for idx in (scan_start..end_idx).rev() {
        let trimmed = lines[idx].trim();
        if trimmed.contains("Traceback (most recent call last)") {
            tb_idx = Some(idx);
            break;
        }
    }
    let Some(tb_start) = tb_idx else {
        return false;
    };

    for raw in &lines[tb_start + 1..end_idx] {
        let trimmed = raw.trim();
        if trimmed.starts_with("[ai-personas-colab]")
            && !trimmed.starts_with("[ai-personas-colab] FATAL:")
        {
            return false;
        }
        if !is_plausible_traceback_body_line(raw) {
            return false;
        }
    }

    true
}

fn has_fatal_python_traceback_tail(stderr_tail: &str, stdout_tail: &str) -> bool {
    if stdout_tail.contains("AI_PERSONAS_COLAB_READY_JSON:") {
        return false;
    }
    stream_ends_with_fatal_python_traceback(stderr_tail)
        || stream_ends_with_fatal_python_traceback(stdout_tail)
}

fn run_command_guarded(
    cmd: &mut Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    output_cap: u64,
    cancel: Option<&AtomicBool>,
    detect_traceback_hang: bool,
) -> CmdRunOutcome {
    run_command_guarded_streaming(
        cmd,
        stdin_payload,
        timeout,
        output_cap,
        cancel,
        detect_traceback_hang,
        None,
    )
}

fn run_command_guarded_streaming(
    cmd: &mut Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    output_cap: u64,
    cancel: Option<&AtomicBool>,
    detect_traceback_hang: bool,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> CmdRunOutcome {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return CmdRunOutcome::Cancelled;
    }

    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    apply_noninteractive_env(cmd);
    crate::platform::configure_process_group(cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return CmdRunOutcome::SpawnError(err),
    };

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let has_stdin_writer = stdin_payload.is_some() && stdin_pipe.is_some();

    let pipe_state = Arc::new((
        Mutex::new(GuardedPipeState {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_done: stdout_pipe.is_none(),
            stderr_done: stderr_pipe.is_none(),
            stdin_done: !has_stdin_writer,
            detached: false,
            last_activity: Instant::now(),
        }),
        Condvar::new(),
    ));

    let stdin_thread = if let (Some(payload), Some(mut stdin)) = (stdin_payload, stdin_pipe) {
        let owned = payload.to_vec();
        let shared = Arc::clone(&pipe_state);
        Some(thread::spawn(move || {
            let _ = stdin.write_all(&owned);
            let _ = stdin.flush();
            drop(stdin);
            let (lock, cvar) = &*shared;
            let mut guard = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.stdin_done = true;
            cvar.notify_all();
        }))
    } else {
        None
    };

    let cap = usize::try_from(output_cap).unwrap_or(usize::MAX);
    let stdout_thread = stdout_pipe.map(|pipe| {
        let shared = Arc::clone(&pipe_state);
        thread::spawn(move || drain_pipe_bounded(pipe, cap, shared, false))
    });
    let stderr_thread = stderr_pipe.map(|pipe| {
        let shared = Arc::clone(&pipe_state);
        thread::spawn(move || drain_pipe_bounded(pipe, cap, shared, true))
    });

    let deadline = Instant::now() + timeout;
    let mut last_hang_scan = Instant::now();
    let mut last_stdout_emitted_len: usize = 0;
    let mut fatal_traceback_seen_at: Option<Instant> = None;
    let wait_outcome = loop {
        if let Some(cb) = on_stdout_line {
            let new_lines: Vec<String> = {
                let (lock, _) = &*pipe_state;
                let guard = lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.stdout.len() > last_stdout_emitted_len {
                    let slice = &guard.stdout[last_stdout_emitted_len..];
                    if let Some(last_nl) = slice.iter().rposition(|&b| b == b'\n') {
                        let complete = &slice[..=last_nl];
                        last_stdout_emitted_len += last_nl + 1;
                        String::from_utf8_lossy(complete)
                            .lines()
                            .map(|l| strip_ansi(l).trim().to_owned())
                            .filter(|l| !l.is_empty())
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            };
            for line in new_lines {
                cb(&line);
            }
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            if child.try_wait().ok().flatten().is_none() {
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
            }
            break WaitOutcome::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => break WaitOutcome::Exited(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    crate::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break WaitOutcome::TimedOut;
                }
                if detect_traceback_hang
                    && now.saturating_duration_since(last_hang_scan) >= Duration::from_millis(250)
                {
                    last_hang_scan = now;
                    let (has_fatal_tb, silent_enough) = {
                        let (lock, _) = &*pipe_state;
                        let guard = lock
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let silent_for = now.saturating_duration_since(guard.last_activity);
                        let stderr_tail = tail_utf8_lossy(&guard.stderr_tail, 16 * 1024);
                        let stdout_tail = tail_utf8_lossy(&guard.stdout_tail, 16 * 1024);
                        let has_tb =
                            has_fatal_python_traceback_tail(&stderr_tail, &stdout_tail);
                        (has_tb, silent_for >= FATAL_TRACEBACK_HANG_GRACE)
                    };
                    if has_fatal_tb {
                        let first_seen = *fatal_traceback_seen_at.get_or_insert(now);
                        // Require BOTH total stream silence AND elapsed grace period so an
                        // actively streaming process (pip/download/bootstrap) is never killed
                        // due to a caught or logged exception earlier in output.
                        if silent_enough
                            && now.saturating_duration_since(first_seen)
                                >= FATAL_TRACEBACK_HANG_GRACE
                        {
                            crate::platform::kill_process_tree(&mut child);
                            let _ = child.wait();
                            break WaitOutcome::TracebackHang;
                        }
                    } else {
                        fatal_traceback_seen_at = None;
                    }
                }
                thread::sleep((deadline - now).min(Duration::from_millis(20)));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                break WaitOutcome::Error(err.to_string());
            }
        }
    };

    let (lock, cvar) = &*pipe_state;
    let drain_deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
    let mut guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while !(guard.stdout_done && guard.stderr_done && guard.stdin_done) {
        let now = Instant::now();
        if now >= drain_deadline {
            break;
        }
        let (next_guard, wait_res) = cvar
            .wait_timeout(guard, drain_deadline - now)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard = next_guard;
        if wait_res.timed_out() {
            break;
        }
    }
    guard.detached = true;
    let stdin_done = guard.stdin_done;
    let stdout_done = guard.stdout_done;
    let stderr_done = guard.stderr_done;
    let mut stdout = std::mem::take(&mut guard.stdout);
    let mut stderr = std::mem::take(&mut guard.stderr);
    let stdout_tail = std::mem::take(&mut guard.stdout_tail);
    let stderr_tail = std::mem::take(&mut guard.stderr_tail);
    let stdout_truncated = guard.stdout_truncated;
    let stderr_truncated = guard.stderr_truncated;
    drop(guard);

    if stdin_done {
        if let Some(handle) = stdin_thread {
            let _ = handle.join();
        }
    }
    if stdout_done {
        if let Some(handle) = stdout_thread {
            let _ = handle.join();
        }
    }
    if stderr_done {
        if let Some(handle) = stderr_thread {
            let _ = handle.join();
        }
    }

    if let Some(cb) = on_stdout_line {
        if stdout.len() > last_stdout_emitted_len {
            let remaining = &stdout[last_stdout_emitted_len..];
            for line in String::from_utf8_lossy(remaining)
                .lines()
                .map(|l| strip_ansi(l).trim().to_owned())
                .filter(|l| !l.is_empty())
            {
                cb(&line);
            }
        }
    }

    if stderr_truncated && !stderr_tail.is_empty() {
        stderr.extend_from_slice(b"\n...[truncated]...\n");
        stderr.extend_from_slice(&stderr_tail);
    }

    match wait_outcome {
        WaitOutcome::Exited(status) => CmdRunOutcome::Completed(Output {
            status,
            stdout,
            stderr,
        }),
        WaitOutcome::TimedOut => {
            if stdout_truncated && !stdout_tail.is_empty() {
                stdout.extend_from_slice(b"\n...[truncated]...\n");
                stdout.extend_from_slice(&stdout_tail);
            }
            CmdRunOutcome::TimedOut { stdout, stderr }
        }
        WaitOutcome::TracebackHang => {
            if stdout_truncated && !stdout_tail.is_empty() {
                stdout.extend_from_slice(b"\n...[truncated]...\n");
                stdout.extend_from_slice(&stdout_tail);
            }
            CmdRunOutcome::TracebackHang { stdout, stderr }
        }
        WaitOutcome::Cancelled => CmdRunOutcome::Cancelled,
        WaitOutcome::Error(err) => CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn run_colab_command_or_err(
    cmd: &mut Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    output_cap: u64,
    action: &str,
    auth_mode: ColabAuthMode,
    accelerator: Option<ColabAccelerator>,
    high_mem: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Output, String> {
    run_colab_command_or_err_streaming(
        cmd,
        stdin_payload,
        timeout,
        output_cap,
        action,
        auth_mode,
        accelerator,
        high_mem,
        cancel,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_colab_command_or_err_streaming(
    cmd: &mut Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    output_cap: u64,
    action: &str,
    auth_mode: ColabAuthMode,
    accelerator: Option<ColabAccelerator>,
    high_mem: bool,
    cancel: Option<&AtomicBool>,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<Output, String> {
    let program_display = cmd.get_program().to_string_lossy().into_owned();
    match run_command_guarded_streaming(
        cmd,
        stdin_payload,
        timeout,
        output_cap,
        cancel,
        true,
        on_stdout_line,
    ) {
        CmdRunOutcome::Completed(out) => Ok(out),
        CmdRunOutcome::SpawnError(err) => Err(format!(
            "Failed to launch `{program_display}` to {action}: {err}"
        )),
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            if tail.is_empty() || tail == "command failed with no output" {
                Err(format!(
                    "Failed waiting for `{program_display}` while trying to {action}: {err}"
                ))
            } else {
                Err(format!(
                    "Failed waiting for `{program_display}` while trying to {action}: {err} ({tail})"
                ))
            }
        }
        CmdRunOutcome::Cancelled => Err(format!("Cancelled trying to {action}.")),
        CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            Err(classify_colab_error(
                action,
                &stderr_text,
                &stdout_text,
                None,
                auth_mode,
                accelerator,
                high_mem,
            ))
        }
        CmdRunOutcome::TimedOut { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let combined = format!("{stderr_text}\n{stdout_text}");
            if is_keyring_locked_message(&combined) {
                invalidate_auth_cache();
                return Err(format!(
                    "Timed out after {}s trying to {action} because the OS keyring is locked or unavailable. Unlock your keyring or switch to --auth adc.",
                    timeout.as_secs()
                ));
            }
            if looks_like_auth_prompt(&stdout_text, &stderr_text) {
                invalidate_auth_cache();
                return Err(auth_required_message(auth_mode));
            }
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            if let Some(accel) = accelerator {
                let shape_note = if high_mem { " (high-RAM)" } else { "" };
                if accel.is_tpu() {
                    return Err(format!(
                        "Timed out after {}s waiting for Google Colab to allocate Cloud TPU {}{shape_note}. Google Cloud TPU capacity is currently limited — Studio will check for late assignments and fall back to an available GPU, or set COLAB_CLI_REQUEST_TIMEOUT (e.g. 300) for a longer wait.",
                        timeout.as_secs(),
                        accel.colab_name()
                    ));
                }
                let paid_or_high_mem_gpu = high_mem
                    || matches!(
                        accel,
                        ColabAccelerator::L4
                            | ColabAccelerator::G4
                            | ColabAccelerator::A100
                            | ColabAccelerator::H100
                    );
                if paid_or_high_mem_gpu {
                    return Err(format!(
                        "Timed out after {}s waiting for Google Colab to allocate {}{shape_note}{detail_suffix}. Capacity for this accelerator may be temporarily unavailable — Studio will check for late assignments and fall back to an available GPU (L4/T4), or check `ai-personas colab sessions` (first-time paid accounts may need to accept Colab ToS once at https://colab.research.google.com/).",
                        timeout.as_secs(),
                        accel.colab_name()
                    ));
                }
                return Err(format!(
                    "Timed out after {}s waiting for Google Colab to allocate {}{shape_note}{detail_suffix}. Run `ai-personas colab sessions` to check if an assignment succeeded on the server.",
                    timeout.as_secs(),
                    accel.colab_name()
                ));
            }
            Err(format!(
                "Timed out after {}s trying to {action}{detail_suffix}.",
                timeout.as_secs()
            ))
        }
    }
}

fn env_abs_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn require_colab_binary(override_path: Option<&str>) -> Result<PathBuf, String> {
    find_colab_binary(override_path).ok_or_else(|| {
        if let Some(raw) = override_path.map(str::trim).filter(|s| !s.is_empty()) {
            format!("Configured Google Colab CLI path '{raw}' was not found.")
        } else {
            "Google Colab CLI (`colab`) was not found. Install it with `ai-personas colab install-cli` or `uv tool install --python 3.12 --with keyrings.alt google-colab-cli` (or set `AI_PERSONAS_COLAB_BIN`).".to_owned()
        }
    })
}

fn resolve_explicit_binary(raw: &str) -> Option<PathBuf> {
    let expanded = expand_tilde(raw);
    let has_separator = raw.contains('/') || raw.contains('\\');
    if has_separator || expanded.is_absolute() {
        if crate::platform::is_executable_file(&expanded) {
            return Some(expanded);
        }
        if let (Some(parent), Some(name)) = (expanded.parent(), expanded.file_name().and_then(|s| s.to_str())) {
            for candidate in crate::platform::executable_candidates(parent, name) {
                if crate::platform::is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        return None;
    }
    find_on_path(raw)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = crate::platform::home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = crate::platform::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        for candidate in crate::platform::executable_candidates(&dir, name) {
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_uv_binary() -> Option<PathBuf> {
    if let Some(found) = find_on_path("uv") {
        return Some(found);
    }
    let mut dirs = Vec::new();
    if let Some(uv_install_dir) = env_abs_dir("UV_INSTALL_DIR") {
        dirs.push(uv_install_dir);
    }
    if let Some(xdg_bin_home) = env_abs_dir("XDG_BIN_HOME") {
        dirs.push(xdg_bin_home);
    }
    if let Some(xdg_data_home) = env_abs_dir("XDG_DATA_HOME") {
        if let Some(xdg_sibling_bin) = xdg_data_home
            .parent()
            .map(|p| p.join("bin"))
            .filter(|p| p.is_absolute())
        {
            dirs.push(xdg_sibling_bin);
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    for dir in dirs {
        for candidate in crate::platform::executable_candidates(&dir, "uv") {
            if crate::platform::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn inspect_shebang_python(colab_bin: &Path) -> Option<PathBuf> {
    let mut file = File::open(colab_bin).ok()?;
    let mut buf = [0u8; 1024];
    let n = file.read(&mut buf).ok()?;
    if n < 2 || &buf[..2] != b"#!" {
        return None;
    }
    let header = String::from_utf8_lossy(&buf[..n]);
    let mut lines = header.lines();
    let first_line = lines.next()?;
    let shebang = first_line.strip_prefix("#!")?.trim();
    if shebang.is_empty() {
        return None;
    }

    // Handle pip/uv `#!/bin/sh` trampoline scripts used when the venv path has spaces or >127 chars:
    // `'''exec' "/path/to/python" "$0" "$@"`
    if shebang == "/bin/sh" || shebang.starts_with("/bin/sh ") {
        for line in lines.take(4) {
            if let Some(idx) = line.find("exec'") {
                let after = line[idx + "exec'".len()..].trim_start();
                if let Some(extracted) = extract_quoted_or_first_token(after) {
                    let path = PathBuf::from(extracted);
                    if crate::platform::is_executable_file(&path) && looks_like_python_path(&path) {
                        return Some(path);
                    }
                }
            }
        }
        return None;
    }

    // Direct shebang path (works even if the path itself contains spaces with no args).
    let whole_path = PathBuf::from(shebang);
    if crate::platform::is_executable_file(&whole_path) && looks_like_python_path(&whole_path) {
        return Some(whole_path);
    }

    let mut tokens = shebang.split_whitespace();
    let interp = tokens.next()?;
    let interp_path = Path::new(interp);

    // Handle `#!/usr/bin/env [-S] python3`
    if interp_path.file_name().and_then(|s| s.to_str()) == Some("env") {
        for tok in tokens {
            if tok.starts_with('-') {
                continue;
            }
            if looks_like_python_name(tok) {
                return find_on_path(tok);
            }
            break;
        }
        return None;
    }

    let direct = PathBuf::from(interp);
    if crate::platform::is_executable_file(&direct) && looks_like_python_path(&direct) {
        return Some(direct);
    }

    None
}

fn extract_quoted_or_first_token(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(&rest[..end]);
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(&rest[..end]);
    }
    s.split_whitespace().next()
}

fn looks_like_python_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "python"
        || lower == "python3"
        || lower == "python.exe"
        || lower == "python3.exe"
        || lower.starts_with("python3.")
}

fn looks_like_python_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(looks_like_python_name)
}

struct ParsedWhoami {
    email: Option<String>,
    expires_in_min: Option<u64>,
    scopes: Vec<String>,
}

fn parse_whoami_output(stdout: &str) -> Option<ParsedWhoami> {
    let mut saw_provider = false;
    let mut email: Option<String> = None;
    let mut expires_in_min: Option<u64> = None;
    let mut scopes: Vec<String> = Vec::new();
    let mut in_scopes = false;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || is_colab_status_line(trimmed) {
            continue;
        }

        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "auth provider:") {
            in_scopes = false;
            if !rest.trim().is_empty() {
                saw_provider = true;
            }
        } else if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "email:") {
            in_scopes = false;
            let val = rest.trim();
            if !val.is_empty()
                && !val.starts_with('<')
                && !val.eq_ignore_ascii_case("none")
                && !val.eq_ignore_ascii_case("null")
            {
                email = Some(val.to_owned());
            }
        } else if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "expires in:") {
            in_scopes = false;
            expires_in_min = parse_expires_in_minutes(rest.trim());
        } else if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "scopes:") {
            in_scopes = true;
            let val = rest.trim();
            if !val.is_empty() && !val.starts_with('<') && !val.eq_ignore_ascii_case("none") {
                for tok in val.split_whitespace() {
                    let s = tok.trim_matches(',');
                    if !s.is_empty() {
                        scopes.push(s.to_owned());
                    }
                }
            }
        } else if strip_ascii_prefix_ignore_case(trimmed, "audience:").is_some() {
            in_scopes = false;
        } else if in_scopes {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let s = item.trim();
                if !s.is_empty() {
                    scopes.push(s.to_owned());
                }
            } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                scopes.push(trimmed.to_owned());
            } else {
                in_scopes = false;
            }
        }
    }

    if saw_provider {
        Some(ParsedWhoami {
            email,
            expires_in_min,
            scopes,
        })
    } else {
        None
    }
}

fn compute_missing_scopes(scopes: &[String]) -> Vec<String> {
    let has_scope = |required: &str, short_name: &str| -> bool {
        scopes.iter().any(|s| {
            s == required
                || s.ends_with(&format!("/{short_name}"))
                || s.eq_ignore_ascii_case(short_name)
        })
    };

    let mut missing = Vec::new();
    if !has_scope(REQUIRED_COLAB_SCOPE, "colaboratory") {
        missing.push(REQUIRED_COLAB_SCOPE.to_owned());
    }
    if !has_scope(REQUIRED_EMAIL_SCOPE, "userinfo.email") {
        missing.push(REQUIRED_EMAIL_SCOPE.to_owned());
    }
    missing
}

fn parse_expires_in_minutes(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('<') {
        return Some(0);
    }
    if let Some(mins) = s.strip_suffix('m').and_then(|v| v.trim().parse::<u64>().ok()) {
        return Some(mins);
    }
    if let Some(secs) = s.strip_suffix('s').and_then(|v| v.trim().parse::<u64>().ok()) {
        return Some(secs / 60);
    }
    if let Some(hours) = s.strip_suffix('h').and_then(|v| v.trim().parse::<u64>().ok()) {
        return Some(hours.saturating_mul(60));
    }
    // Support composite forms like "1h 15m"
    let mut total_min: u64 = 0;
    let mut matched_any = false;
    for part in s.split_whitespace() {
        if let Some(h) = part.strip_suffix('h').and_then(|v| v.parse::<u64>().ok()) {
            total_min = total_min.saturating_add(h.saturating_mul(60));
            matched_any = true;
        } else if let Some(m) = part.strip_suffix('m').and_then(|v| v.parse::<u64>().ok()) {
            total_min = total_min.saturating_add(m);
            matched_any = true;
        } else if let Some(sec) = part.strip_suffix('s').and_then(|v| v.parse::<u64>().ok()) {
            total_min = total_min.saturating_add(sec / 60);
            matched_any = true;
        }
    }
    if matched_any {
        return Some(total_min);
    }
    s.parse::<u64>().ok()
}

fn parse_session_line(line: &str) -> Option<ColabSessionEntry> {
    let rest_after_open = line.strip_prefix('[')?;
    let close_idx = rest_after_open.find(']')?;
    let name = rest_after_open[..close_idx].trim();
    if name.is_empty() || name.eq_ignore_ascii_case("colab") {
        return None;
    }

    let remainder = rest_after_open[close_idx + 1..].trim();
    if remainder.is_empty() || !remainder.contains('|') {
        return None;
    }

    let mut segments = remainder.split('|');
    let endpoint = segments.next()?.trim();
    if endpoint.is_empty() || endpoint.contains(char::is_whitespace) {
        return None;
    }

    let mut hardware: Option<String> = None;
    let mut shape: Option<String> = None;
    let mut variant: Option<String> = None;
    let mut status: Option<String> = None;

    for seg in segments {
        let Some((key, val)) = seg.split_once(':') else {
            continue;
        };
        let key_trim = key.trim();
        let val_trim = val.trim();
        if val_trim.is_empty() {
            continue;
        }
        if key_trim.eq_ignore_ascii_case("hardware") {
            hardware = Some(val_trim.to_owned());
        } else if key_trim.eq_ignore_ascii_case("shape") {
            shape = Some(val_trim.to_owned());
        } else if key_trim.eq_ignore_ascii_case("variant") {
            variant = Some(val_trim.to_owned());
        } else if key_trim.eq_ignore_ascii_case("status") {
            status = Some(val_trim.to_owned());
        }
    }

    if hardware.is_none() && variant.is_none() && shape.is_none() {
        return None;
    }

    Some(ColabSessionEntry {
        name: name.to_owned(),
        endpoint: endpoint.to_owned(),
        hardware: hardware.unwrap_or_else(|| "CPU".to_owned()),
        shape: shape.unwrap_or_else(|| "Standard".to_owned()),
        variant: variant.unwrap_or_else(|| "DEFAULT".to_owned()),
        status,
        is_orphan: name == "?",
    })
}

fn extract_oauth_url(text: &str) -> Option<String> {
    let start = text.find(OAUTH_URL_PREFIX)?;
    let tail = &text[start..];
    let end = tail
        .find(|c: char| c.is_whitespace())
        .unwrap_or(tail.len());
    let candidate = tail[..end].trim_end_matches([')', ']', '.', ',', '"', '\'']);
    if candidate.len() > OAUTH_URL_PREFIX.len() {
        Some(candidate.to_owned())
    } else {
        None
    }
}

/// Extract an OAuth URL only once its line has finished (`\n`), preventing truncated reads
/// across streaming pipe chunks during `ColabLoginSession::start`.
fn extract_complete_oauth_url_line(text: &str) -> Option<String> {
    let start = text.find(OAUTH_URL_PREFIX)?;
    let tail = &text[start..];
    let nl = tail.find('\n')?;
    extract_oauth_url(&tail[..nl])
}

fn oauth_sign_in_hint() -> String {
    "Not signed in to Google Colab. Run `ai-personas colab login` (or use the Sign In button in Studio) to authorize.".to_owned()
}

fn auth_required_message(auth_mode: ColabAuthMode) -> String {
    match auth_mode {
        ColabAuthMode::OAuth2 => {
            "Not signed in to Google Colab (OAuth2). Run `ai-personas colab login` to authenticate."
                .to_owned()
        }
        ColabAuthMode::Adc => format!(
            "No valid Google Application Default Credentials found. Run: {ADC_LOGIN_CMD}"
        ),
    }
}

fn looks_like_auth_prompt(stdout: &str, stderr: &str) -> bool {
    let lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    lower.contains("to authorize colab-cli")
        || lower.contains("enter the authorization code")
        || lower.contains("no valid default credentials found")
        || lower.contains("gcloud auth application-default login")
        || lower.contains("defaultcredentialserror")
}

fn is_keyring_locked_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.contains("keyring") && lower.contains("locked"))
        || lower.contains("could not read the oauth token from the os keyring")
        || lower.contains("could not save the oauth token to the os keyring")
        || lower.contains("no os keyring available")
        || lower.contains("nokeyringerror")
        || lower.contains("no recommended backend was available")
        || lower.contains("failed to clear oauth token")
}

fn is_colab_session_unavailable(lower: &str, action: &str) -> bool {
    if lower.contains("appears to be lost")
        || lower.contains("no active sessions found")
        || lower.contains("is no longer active")
    {
        return true;
    }
    let line_says_session_not_found = lower.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.contains("session")
            && trimmed.contains("not found")
            && !trimmed.contains("command not found")
            && !trimmed.contains("repository not found")
            && !trimmed.contains("404 client error")
    });
    if line_says_session_not_found {
        return true;
    }
    let is_session_control_action = action.starts_with("stop Colab session")
        || action.starts_with("restart Colab kernel")
        || action.starts_with("adopt active Colab session");
    is_session_control_action
        && lower
            .lines()
            .any(|line| line.trim().contains("[colab]") && line.trim().contains("not found"))
}

struct ColabErrorContext<'a> {
    action: &'a str,
    stderr: &'a str,
    stdout: &'a str,
    exit_code: Option<i32>,
    auth_mode: ColabAuthMode,
    accelerator: Option<ColabAccelerator>,
    high_mem: bool,
    req_timeout_secs: Option<u64>,
}

fn extract_read_timeout_secs(lower: &str) -> Option<u64> {
    let idx = lower.find("read timeout=")?;
    let rest = &lower[idx + "read timeout=".len()..];
    let val = parse_leading_f64(rest)?;
    if val.is_finite() && val > 0.0 {
        Some(val.ceil() as u64)
    } else {
        None
    }
}

fn classify_colab_error(
    action: &str,
    stderr: &str,
    stdout: &str,
    exit_code: Option<i32>,
    auth_mode: ColabAuthMode,
    accelerator: Option<ColabAccelerator>,
    high_mem: bool,
) -> String {
    classify_colab_error_with_ctx(ColabErrorContext {
        action,
        stderr,
        stdout,
        exit_code,
        auth_mode,
        accelerator,
        high_mem,
        req_timeout_secs: None,
    })
}

fn classify_colab_error_with_ctx(ctx: ColabErrorContext<'_>) -> String {
    let ColabErrorContext {
        action,
        stderr,
        stdout,
        exit_code,
        auth_mode,
        accelerator,
        high_mem,
        req_timeout_secs,
    } = ctx;
    let combined = format!("{stderr}\n{stdout}");
    let lower = combined.to_ascii_lowercase();

    if is_keyring_locked_message(&combined) {
        invalidate_auth_cache();
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Failed to {action}: OS keyring is locked or unavailable ({detail}). Unlock your keyring or switch to --auth adc."
        );
    }

    if looks_like_auth_prompt(stdout, stderr) {
        invalidate_auth_cache();
        return auth_required_message(auth_mode);
    }

    if lower.contains("modulenotfounderror: no module named 'colab_cli'")
        || (lower.contains("no module named") && lower.contains("'colab_cli'"))
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Google Colab CLI Python environment is missing `colab_cli` while trying to {action} ({detail}). Reinstall with `ai-personas colab install-cli` or `uv tool install --python 3.12 google-colab-cli`, or set `AI_PERSONAS_COLAB_BIN` to the `colab` binary inside its virtual environment."
        );
    }

    let is_huggingface_error = (lower.contains("huggingface.co")
        || lower.contains("gatedrepoerror")
        || lower.contains("hf_token"))
        && !lower.contains("colaboratory.googleapis.com")
        && !lower.contains("colab.pa.googleapis.com")
        && !lower.contains("invalid_grant")
        && !lower.contains("token has been expired or revoked")
        && !lower.contains("refresherror")
        && !lower.contains("insufficient_scope")
        && !lower.contains("access_token_scope_insufficient");

    if lower.contains("http 401")
        || lower.contains("status 401")
        || lower.contains("401 unauthorized")
        || lower.contains(": unauthorized")
        || lower.contains("http 403")
        || lower.contains("status 403")
        || lower.contains("403 forbidden")
        || lower.contains(": forbidden")
        || lower.contains("permission_denied")
        || lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("token has been expired or revoked")
        || lower.contains("refresherror")
        || lower.contains("insufficient_scope")
        || lower.contains("access_token_scope_insufficient")
        || lower.contains("run 'colab test-public-api' or 'colab whoami'")
        || lower.contains("access denied")
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        if is_huggingface_error {
            return format!(
                "Hugging Face authentication/access error while trying to {action} ({detail}). Verify your HF_TOKEN and accept any gated model terms on huggingface.co."
            );
        }
        invalidate_auth_cache();
        let hint = match auth_mode {
            ColabAuthMode::OAuth2 => {
                "Re-authenticate with `ai-personas colab login` and verify scopes with `ai-personas colab auth`."
            }
            ColabAuthMode::Adc => {
                "Verify ADC includes `colaboratory` and `userinfo.email` scopes via `ai-personas colab auth --auth-mode adc`."
            }
        };
        return format!("Google Colab authentication/authorization failed while trying to {action} ({detail}). {hint}");
    }

    if lower.contains("http 412")
        || lower.contains("status 412")
        || lower.contains("412 precondition")
        || lower.contains("precondition failed")
        || lower.contains("toomanyassignments")
        || lower.contains("too many active sessions")
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Google Colab refused allocation (HTTP 412 / precondition failed) while trying to {action} ({detail}): too many active sessions or temporary usage/capacity limit. Stop unused sessions (`ai-personas colab stop` / `ai-personas colab sessions`), wait and retry, or choose a different accelerator."
        );
    }

    if lower.contains("http 429")
        || lower.contains("status 429")
        || lower.contains("429 too many requests")
        || lower.contains("429 client error")
        || lower.contains("too many requests")
        || lower.contains("rate limit exceeded")
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Rate limited (HTTP 429 / too many requests) while trying to {action} ({detail}). Wait briefly and retry."
        );
    }

    if lower.contains("http 400")
        || lower.contains("status 400")
        || lower.contains("400 bad request")
        || lower.contains(": bad request")
        || lower.contains("backend rejected accelerator")
        || lower.contains("invalid_argument")
    {
        let accel_hint = accelerator
            .map(|a| {
                format!(
                    " Accelerator '{}' may require Colab Pro/Pro+ entitlement or compute units; try `--gpu T4` or CPU.",
                    a.colab_name()
                )
            })
            .unwrap_or_default();
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Google Colab rejected the request (HTTP 400) while trying to {action} ({detail}).{accel_hint}"
        );
    }

    let is_ws_proxy_blocked = lower.contains("ai_personas_ws_proxy_blocked")
        || lower.contains("websocket_upgrade_blocked_by_proxy")
        || (lower.contains("handshake status 502") && lower.contains("protocol error"))
        || (lower.contains("handshake status 400") && lower.contains("websocket"))
        || lower.contains("handshake status 501")
        || (lower.contains("websocketbadstatusexception")
            && (lower.contains("502 bad gateway")
                || lower.contains("400 bad request")
                || lower.contains("501 not implemented")));
    if is_ws_proxy_blocked {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Network/egress proxy blocked the Jupyter WebSocket upgrade (`Upgrade: websocket`) while trying to {action} ({detail}). Standard HTTPS to Google Colab succeeded, but kernel execution requires outbound `wss://` WebSocket upgrades — run from a network or proxy that allows WebSocket upgrades, or configure `HTTPS_PROXY` to a WebSocket-capable proxy."
        );
    }

    let is_grpc_unavailable = lower.contains("service is currently unavailable")
        || (lower.contains("[14,") && lower.contains("unavailable"));
    let is_http_5xx = is_grpc_unavailable
        || lower.contains("http 502")
        || lower.contains("status 502")
        || lower.contains("502 bad gateway")
        || lower.contains(": bad gateway")
        || lower.contains("http 503")
        || lower.contains("status 503")
        || lower.contains("503 service unavailable")
        || lower.contains(": service unavailable")
        || lower.contains("http 504")
        || lower.contains("status 504")
        || lower.contains("504 gateway timeout")
        || lower.contains(": gateway timeout");
    let is_colab_tos = lower.contains("terms of service")
        && (accelerator.is_some()
            || is_http_5xx
            || lower.contains("colab.research.google.com")
            || lower.contains("colaboratory.googleapis.com")
            || lower.contains("colab.pa.googleapis.com"));

    if is_http_5xx || is_colab_tos {
        let code_tag = if lower.contains("502") || lower.contains(": bad gateway") {
            "502"
        } else if is_grpc_unavailable
            || lower.contains("503")
            || lower.contains(": service unavailable")
        {
            "503"
        } else if lower.contains("504") || lower.contains(": gateway timeout") {
            "504"
        } else {
            "5xx"
        };
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        let detail_suffix = if detail.is_empty() || detail == "command failed with no output" {
            String::new()
        } else {
            format!(" ({detail})")
        };
        if let Some(accel) = accelerator {
            if accel.is_tpu() {
                if is_colab_tos && !is_http_5xx {
                    return format!(
                        "Google Colab rejected the request while trying to {action}{detail_suffix}. Open https://colab.research.google.com/ in your browser to accept Google Colab Terms of Service and retry."
                    );
                }
                return format!(
                    "Google Colab returned HTTP {code_tag} while trying to {action}{detail_suffix}. Google Cloud TPU capacity is currently limited — Studio will check for late assignments and fall back to an available GPU, or set COLAB_CLI_REQUEST_TIMEOUT (e.g. 300) for a longer wait."
                );
            }
            let shape_hint = if high_mem {
                " or disable --high-mem"
            } else {
                ""
            };
            return format!(
                "Google Colab backend returned HTTP {code_tag} while trying to {action}{detail_suffix}. Capacity for {} may be temporarily unavailable — wait and retry, pick another accelerator (e.g. L4, T4, or CPU){shape_hint}, or check `ai-personas colab sessions` (first-time paid accounts may need to accept Colab ToS once at https://colab.research.google.com/).",
                accel.colab_name()
            );
        }
        if is_colab_tos && !is_http_5xx {
            return format!(
                "Google Colab rejected the request while trying to {action} ({detail}). Open https://colab.research.google.com/ in your browser to accept Google Colab Terms of Service and retry."
            );
        }
        return format!(
            "HTTP {code_tag} error while trying to {action} ({detail}). The remote service may be temporarily unavailable — retry shortly."
        );
    }

    if lower.contains("connectionerror")
        || lower.contains("connecttimeout")
        || lower.contains("sslerror")
        || lower.contains("proxyerror")
        || lower.contains("nameresolutionerror")
        || lower.contains("getaddrinfo failed")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("certificate verify failed")
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Network/DNS/TLS error while trying to {action} ({detail}). Check your internet connection, proxy settings, and system TLS certificates, then retry."
        );
    }

    if lower.contains("runtimeerror: connection was lost")
        || lower.contains("connection to remote host was lost")
        || lower.contains("websocketconnectionclosedexception")
        || lower.contains("websockettimeoutexception")
        || (lower.contains("connection was lost") && lower.contains("kernel"))
    {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!(
            "Colab kernel connection lost while trying to {action} ({detail}). Retry the operation or restart the Colab session."
        );
    }

    if lower.contains("timed out") || lower.contains("readtimeout") {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        let detail_suffix = if detail.is_empty() || detail == "command failed with no output" {
            String::new()
        } else {
            format!(" ({detail})")
        };
        if let Some(accel) = accelerator {
            let shape_note = if high_mem { " (high-RAM)" } else { "" };
            if accel.is_tpu() {
                let after_note = extract_read_timeout_secs(&lower)
                    .or(req_timeout_secs)
                    .map(|secs| format!(" after {secs}s"))
                    .unwrap_or_default();
                return format!(
                    "Google Colab timed out{after_note} allocating Cloud TPU {}{shape_note}. Google Cloud TPU capacity is currently limited — Studio will check for late assignments and fall back to an available GPU, or set COLAB_CLI_REQUEST_TIMEOUT (e.g. 300) for a longer wait.",
                    accel.colab_name()
                );
            }
            let shape_hint = if high_mem {
                " or disable --high-mem"
            } else {
                ""
            };
            return format!(
                "Google Colab timed out while allocating {}{detail_suffix}. Capacity for this accelerator may be temporarily unavailable — Studio will check for late assignments and fall back to an available GPU (L4/T4), or pick another accelerator (e.g. T4 or CPU){shape_hint} / check `ai-personas colab sessions` (first-time paid accounts may need to accept Colab ToS once at https://colab.research.google.com/).",
                accel.colab_name()
            );
        }
        return format!("Timed out while trying to {action} ({detail}).");
    }

    if is_colab_session_unavailable(&lower, action) {
        let detail = summarize_cli_error(stderr, stdout, exit_code);
        return format!("Colab session unavailable while trying to {action}: {detail}");
    }

    let detail = summarize_cli_error(stderr, stdout, exit_code);
    format!("Failed to {action}: {detail}")
}

fn is_box_drawing_char(c: char) -> bool {
    matches!(
        c,
        '│' | '┃'
            | '║'
            | '┌'
            | '┐'
            | '└'
            | '┘'
            | '╭'
            | '╮'
            | '╰'
            | '╯'
            | '─'
            | '━'
            | '═'
            | '├'
            | '┤'
            | '┬'
            | '┴'
            | '┼'
            | '╞'
            | '╡'
            | '╟'
            | '╢'
            | '╪'
            | '╫'
            | '╒'
            | '╓'
            | '╕'
            | '╖'
            | '╘'
            | '╙'
            | '╛'
            | '╜'
    )
}

fn is_rich_box_border_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .all(|c| c.is_whitespace() || is_box_drawing_char(c))
    {
        return true;
    }
    let starts_box = trimmed
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '╭' | '╰' | '┌' | '└' | '├' | '─' | '━' | '═'));
    let ends_box = trimmed
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '╮' | '╯' | '┐' | '┘' | '┤' | '─' | '━' | '═'));
    if starts_box && ends_box && trimmed.chars().filter(|&c| is_box_drawing_char(c)).count() >= 4 {
        return true;
    }
    let ascii_dash_count = trimmed.bytes().filter(|&b| b == b'-' || b == b'=').count();
    if ascii_dash_count >= 4 {
        if trimmed.starts_with('+') && trimmed.ends_with('+') {
            return true;
        }
        if trimmed
            .bytes()
            .all(|b| matches!(b, b'-' | b'=' | b'+' | b' '))
        {
            return true;
        }
    }
    false
}

fn is_rich_box_frame_line(trimmed: &str) -> bool {
    trimmed.starts_with('│')
        || trimmed.starts_with('┃')
        || trimmed.starts_with('║')
        || trimmed.ends_with('│')
        || trimmed.ends_with('┃')
        || trimmed.ends_with('║')
        || (trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|'))
}

fn is_rich_code_or_location_line(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with('❱')
        || trimmed.starts_with("Traceback (most recent call last)")
        || (trimmed.starts_with("File \"") && trimmed.contains(", line "))
        || trimmed.chars().all(|c| matches!(c, '^' | '~' | ' '))
    {
        return true;
    }
    // Rich ASCII active-line pointer such as `> 258     raise RuntimeError(...)`
    if let Some(after_arrow) = trimmed.strip_prefix('>') {
        let rest = after_arrow.trim_start();
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0
            && rest[digits..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            return true;
        }
    }
    // Rich numbered source lines such as `258     raise RuntimeError(...)`
    let digit_prefix_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_prefix_len > 0
        && trimmed[digit_prefix_len..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
    {
        return true;
    }
    // Rich file location header inside frame: `/path/to/file.py:123 in func`
    if (trimmed.starts_with('/') || trimmed.contains(".py:")) && trimmed.contains(" in ") {
        return true;
    }
    false
}

fn clean_inline_box_chars(line: &str) -> String {
    if !line.chars().any(is_box_drawing_char) {
        return line.trim().to_owned();
    }
    let cleaned: String = line
        .chars()
        .map(|c| if is_box_drawing_char(c) { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_clean_error_lines(src: &str) -> Vec<String> {
    let mut primary = Vec::new();
    let mut in_std_traceback = false;

    for raw in src.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || is_auto_update_banner_line(trimmed) {
            continue;
        }
        if trimmed.starts_with("Traceback (most recent call last)") {
            in_std_traceback = true;
            continue;
        }
        if trimmed.starts_with("During handling of the above exception")
            || trimmed.starts_with("The above exception was the direct cause")
        {
            in_std_traceback = false;
            continue;
        }
        if is_rich_box_border_line(trimmed) || is_rich_box_frame_line(trimmed) {
            continue;
        }
        if trimmed.chars().all(|c| matches!(c, '^' | '~' | ' ')) {
            continue;
        }
        if in_std_traceback {
            if raw.starts_with([' ', '\t'])
                || (trimmed.starts_with("File \"") && trimmed.contains(", line "))
            {
                continue;
            }
            in_std_traceback = false;
        }
        let cleaned = clean_inline_box_chars(trimmed);
        if !cleaned.is_empty() {
            primary.push(redact_secrets(&cleaned));
        }
    }

    if !primary.is_empty() {
        return primary;
    }

    // Fallback for Rich Error panels whose only text is inside `│ ... │` borders.
    let mut fallback = Vec::new();
    for raw in src.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || is_auto_update_banner_line(trimmed)
            || is_rich_box_border_line(trimmed)
        {
            continue;
        }
        let inner = trimmed
            .trim_matches(|c: char| c.is_whitespace() || is_box_drawing_char(c) || c == '|')
            .trim();
        if is_rich_code_or_location_line(inner) {
            continue;
        }
        let cleaned = clean_inline_box_chars(inner);
        if !cleaned.is_empty() {
            fallback.push(redact_secrets(&cleaned));
        }
    }
    fallback
}

/// Strip ANSI escapes, Python Rich traceback box-drawing/frame noise, and secrets
/// when embedding subprocess stderr/log tails into user-facing error strings.
pub(crate) fn sanitize_colab_error_text(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    extract_clean_error_lines(&stripped).join("\n")
}

fn summarize_cli_error(stderr: &str, stdout: &str, exit_code: Option<i32>) -> String {
    let mut lines = extract_clean_error_lines(stderr);
    if lines.is_empty() {
        lines = extract_clean_error_lines(stdout);
    }
    if lines.is_empty() {
        return match exit_code {
            Some(code) => format!("exit status {code}"),
            None => "command failed with no output".to_owned(),
        };
    }

    let tail_start = lines.len().saturating_sub(4);
    let joined = lines[tail_start..].join(" | ");
    let clipped = if joined.len() > 600 {
        let mut end = 600;
        while end > 0 && !joined.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &joined[..end])
    } else {
        joined
    };

    match exit_code {
        Some(code) => format!("{clipped} (exit {code})"),
        None => clipped,
    }
}

fn redact_secrets(text: &str) -> String {
    static SECRET_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let regex = SECRET_RE.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)"#,
            // 1. Quoted key/value in JSON, escaped JSON, Python dict/tuple repr, or quoted kwargs.
            r#"((?:^|[^A-Za-z0-9_-])(?:authorization|cookie|set-cookie|x-colab-runtime-proxy-token|colab-runtime-proxy-token|x-goog-colab-token|runtime_proxy_token|xsrf_token|oauth_token|access_token|refresh_token|client_secret|id_token|proxy_token|api_key|hf_token|code_verifier|code|token)(?:\\?['"]\s*[:=,]\s*|\s*[:=]\s*)b?\\?['"](?:(?:bearer|basic)\s+)?)(?:[^'"\\\r\n]|\\[^'"\r\n])+"#,
            r#"|"#,
            // 2. Raw HTTP Cookie / Set-Cookie header (may contain spaces, semicolons, or quotes).
            r#"((?:^|[^A-Za-z0-9_-])(?:cookie|set-cookie)\s*:\s*)[^\r\n]+"#,
            r#"|"#,
            // 3. Unquoted header or key: value for token/secret fields (excluding bare `code:` / `token:` prose).
            r#"((?:^|[^A-Za-z0-9_-])(?:authorization|x-colab-runtime-proxy-token|colab-runtime-proxy-token|x-goog-colab-token|runtime_proxy_token|xsrf_token|oauth_token|access_token|refresh_token|client_secret|id_token|proxy_token|api_key|hf_token|code_verifier)\s*:\s*(?:(?:bearer|basic)\s+)?)[^\s&'",;#)}\]]+"#,
            r#"|"#,
            // 4. URL query param, form body, unquoted kwarg, or percent-/unicode-escaped (=, %3D, %253D, \u003d).
            r#"((?:^|[^A-Za-z0-9_-]|%(?:25)?[0-9a-f]{2}|\\u[0-9a-f]{4})(?:x-colab-runtime-proxy-token|colab-runtime-proxy-token|x-goog-colab-token|runtime_proxy_token|xsrf_token|oauth_token|access_token|refresh_token|client_secret|id_token|proxy_token|api_key|hf_token|code_verifier|code|token|cookie|set-cookie)(?:\s*=\s*|%(?:25)?3d|\\u003d)(?:(?:bearer|basic)\s+)?)[^\s&'",;#)}\]]+"#,
            r#"|"#,
            // 5. Standalone Bearer / Basic credential anywhere in free text.
            r#"(\b(?:bearer|basic)\s+)[A-Za-z0-9._~+/=-]{8,}"#,
        ))
        .ok()
    });

    let pass1 = match regex {
        Some(re) => re
            .replace_all(text, |caps: &regex::Captures| {
                let prefix = (1..caps.len())
                    .find_map(|i| caps.get(i))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                format!("{prefix}[REDACTED]")
            })
            .into_owned(),
        None => text.to_owned(),
    };
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    crate::secret_hygiene::redact_text(&pass1, &live).text
}

/// Validate a Google Colab session name:
/// - 1..=64 ASCII characters from `[A-Za-z0-9._-]`
/// - Must not start with `-` or `.`
/// - Must not contain `..`
/// - Must not be `"colab"` (case-insensitive, reserved by CLI status lines)
pub fn validate_session_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Colab session name cannot be empty.".to_owned());
    }
    if name.len() > 64 {
        return Err("Invalid Colab session name: must be at most 64 characters.".to_owned());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "Invalid Colab session name: only ASCII letters, digits, '.', '_', and '-' are allowed."
                .to_owned(),
        );
    }
    if name.starts_with('-') || name.starts_with('.') {
        return Err(format!(
            "Invalid Colab session name '{name}': must not start with '-' or '.'."
        ));
    }
    if name.contains("..") {
        return Err(format!(
            "Invalid Colab session name '{name}': must not contain '..'."
        ));
    }
    if name.eq_ignore_ascii_case("colab") {
        return Err(
            "Invalid Colab session name 'colab': reserved by `google-colab-cli` status output."
                .to_owned(),
        );
    }
    Ok(())
}

fn normalize_session_name(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    validate_session_name(trimmed)?;
    Ok(trimmed)
}

fn ensure_safe_config_path(config_path: &Path) -> Result<(), String> {
    ensure_config_parent_dir(config_path)?;
    validate_regular_or_missing(config_path, "Colab session config")?;
    let lock_path = append_suffix(config_path, ".lock");
    validate_regular_or_missing(&lock_path, "Colab session config lock")?;
    Ok(())
}

fn validate_regular_or_missing(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if crate::platform::is_reparse_or_symlink(&meta) {
                return Err(format!(
                    "Refusing to use symlinked {label} path: {}",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "{label} path is not a regular file: {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "Failed to inspect {label} path {}: {err}",
            path.display()
        )),
    }
}

struct ConfigPermsGuard<'a>(&'a Path);

impl Drop for ConfigPermsGuard<'_> {
    fn drop(&mut self) {
        enforce_owner_only_file_if_regular(self.0);
        let lock_path = append_suffix(self.0, ".lock");
        enforce_owner_only_file_if_regular(&lock_path);
    }
}

fn is_temp_script_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn truncate_and_remove_private_file(path: &Path) {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(file) = opts.open(path) {
        if file.metadata().is_ok_and(|m| m.is_file()) {
            let _ = file.set_len(0);
        }
    }
    let _ = fs::remove_file(path);
}

fn sweep_stale_temp_scripts_once(dir: &Path) {
    static SWEEP_ONCE: std::sync::Once = std::sync::Once::new();
    SWEEP_ONCE.call_once(|| {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(rest) = name
                .strip_prefix(".colab-exec-")
                .or_else(|| name.strip_prefix(".colab-adopt-"))
            else {
                continue;
            };
            if !rest.ends_with(".py") {
                continue;
            }
            let Some(pid) = rest.split('-').next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if is_temp_script_pid_alive(pid) {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if !crate::platform::is_reparse_or_symlink(&meta) && meta.is_file() {
                    truncate_and_remove_private_file(&path);
                }
            }
        }
    });
}

struct TempPrivateFile {
    path: PathBuf,
}

impl TempPrivateFile {
    fn create(dir: &Path, prefix: &str, suffix: &str, contents: &[u8]) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        ensure_private_directory(dir)?;
        sweep_stale_temp_scripts_once(dir);
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("{prefix}-{pid}-{}-{seq}{suffix}", unix_now_nanos()));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match opts.open(&candidate) {
                Ok(mut file) => {
                    let guard = Self { path: candidate };
                    if let Err(err) = file.write_all(contents).and_then(|()| file.flush()) {
                        return Err(format!(
                            "Failed to write temporary Colab script {}: {err}",
                            guard.path.display()
                        ));
                    }
                    drop(file);
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!(
                        "Failed to create temporary Colab script {}: {err}",
                        candidate.display()
                    ));
                }
            }
        }
        Err(format!(
            "Failed to allocate a unique temporary Colab script in {}.",
            dir.display()
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPrivateFile {
    fn drop(&mut self) {
        truncate_and_remove_private_file(&self.path);
    }
}

fn ensure_config_parent_dir(config_path: &Path) -> Result<(), String> {
    if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_directory(parent)?;
    }
    Ok(())
}

fn ensure_private_directory(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if crate::platform::is_reparse_or_symlink(&meta) {
            return Err(format!(
                "Refusing to use symlinked private directory: {}",
                dir.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "Expected directory at {}, found non-directory.",
                dir.display()
            ));
        }
    } else {
        crate::platform::create_private_dir_all(dir).map_err(|err| {
            format!(
                "Failed to create private directory {}: {err}",
                dir.display()
            )
        })?;
        let created_meta = fs::symlink_metadata(dir).map_err(|err| {
            format!(
                "Failed to inspect created private directory {}: {err}",
                dir.display()
            )
        })?;
        if crate::platform::is_reparse_or_symlink(&created_meta) || !created_meta.is_dir() {
            return Err(format!(
                "Created path {} is not a regular directory.",
                dir.display()
            ));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(dir)
            .map_err(|err| {
                format!(
                    "Failed to open private directory {} without following symlinks: {err}",
                    dir.display()
                )
            })?;
        dir_file
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| {
                format!(
                    "Failed to set 0o700 permissions on {}: {err}",
                    dir.display()
                )
            })?;
    }

    Ok(())
}

fn enforce_owner_only_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|err| {
                format!(
                    "Failed to open {} without following symlinks to enforce 0o600 permissions: {err}",
                    path.display()
                )
            })?;
        let meta = file.metadata().map_err(|err| {
            format!(
                "Failed to inspect {} before enforcing 0o600 permissions: {err}",
                path.display()
            )
        })?;
        if !meta.is_file() {
            return Err(format!(
                "Refusing to enforce 0o600 permissions on non-regular file: {}",
                path.display()
            ));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                format!(
                    "Failed to enforce 0o600 permissions on {}: {err}",
                    path.display()
                )
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn enforce_owner_only_file_if_regular(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !crate::platform::is_reparse_or_symlink(&meta) && meta.is_file() {
            let _ = enforce_owner_only_file(path);
        }
    }
}

fn remove_regular_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !crate::platform::is_reparse_or_symlink(&meta) && meta.is_file() => {
            fs::remove_file(path)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to remove non-regular or symlinked path {}",
                path.display()
            ),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn regenerate_public_key(key_path: &Path, pub_path: &Path) -> Result<(), String> {
    let ssh_keygen = find_openssh_binary("ssh-keygen").ok_or_else(|| {
        "OpenSSH `ssh-keygen` was not found on PATH or standard OS locations to regenerate missing public key.".to_owned()
    })?;
    let mut cmd = Command::new(&ssh_keygen);
    cmd.args(["-y", "-P", "", "-f"]).arg(key_path);

    let out = match run_command_guarded(
        &mut cmd,
        None,
        SSH_KEYGEN_TIMEOUT,
        SMALL_OUTPUT_CAP,
        None,
        false,
    ) {
        CmdRunOutcome::Completed(out) if out.status.success() => out,
        CmdRunOutcome::Completed(out) => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&out.stderr));
            return Err(format!(
                "Failed to derive SSH public key via `ssh-keygen -y`: {}",
                summarize_cli_error(&stderr_text, &stdout_text, out.status.code())
            ));
        }
        CmdRunOutcome::SpawnError(err) => {
            return Err(format!("Failed to launch `ssh-keygen`: {err}"));
        }
        CmdRunOutcome::WaitError {
            err,
            stdout,
            stderr,
        } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            if tail.is_empty() || tail == "command failed with no output" {
                return Err(format!("Failed waiting for `ssh-keygen -y`: {err}"));
            }
            return Err(format!(
                "Failed waiting for `ssh-keygen -y`: {err} ({tail})"
            ));
        }
        CmdRunOutcome::TimedOut { stdout, stderr }
        | CmdRunOutcome::TracebackHang { stdout, stderr } => {
            let stdout_text = strip_ansi(&String::from_utf8_lossy(&stdout));
            let stderr_text = strip_ansi(&String::from_utf8_lossy(&stderr));
            let tail = summarize_cli_error(&stderr_text, &stdout_text, None);
            let detail_suffix = if tail.is_empty() || tail == "command failed with no output" {
                String::new()
            } else {
                format!(" ({tail})")
            };
            return Err(format!(
                "Timed out deriving SSH public key via `ssh-keygen -y`{detail_suffix}."
            ));
        }
        CmdRunOutcome::Cancelled => {
            return Err("Cancelled deriving SSH public key via `ssh-keygen -y`.".to_owned());
        }
    };

    let pub_line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if pub_line.is_empty() {
        return Err("`ssh-keygen -y` produced an empty public key.".to_owned());
    }
    let content = format!("{pub_line} ai-personas-colab\n");
    write_private_file_nofollow(pub_path, content.as_bytes())
}

fn write_private_file_nofollow(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| format!("Path {} has no parent directory.", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let pid = std::process::id();

    let mut opened = None;
    for _ in 0..16 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.tmp.{pid}.{}.{seq}",
            unix_now_nanos()
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "Failed to create temporary file {}: {err}",
                    candidate.display()
                ));
            }
        }
    }

    let (tmp_path, mut file) = opened.ok_or_else(|| {
        format!(
            "Failed to allocate a unique temporary file in {}.",
            parent.display()
        )
    })?;

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed writing {}: {err}", path.display()));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        #[cfg(windows)]
        {
            let replaced = match fs::symlink_metadata(path) {
                Ok(meta) if !crate::platform::is_reparse_or_symlink(&meta) && meta.is_file() => {
                    let _ = fs::remove_file(path);
                    fs::rename(&tmp_path, path)
                }
                Ok(_) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "Refusing to replace non-regular or symlinked file {}",
                        path.display()
                    ));
                }
                Err(_) => Err(err),
            };
            if let Err(retry_err) = replaced {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "Failed to atomically place {}: {retry_err}",
                    path.display()
                ));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "Failed to atomically place {}: {err}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn read_session_endpoint_from_config(config_path: &Path, session_name: &str) -> Option<String> {
    let meta = fs::symlink_metadata(config_path).ok()?;
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
        return None;
    }
    let raw = fs::read_to_string(config_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    parsed
        .get(session_name)
        .and_then(|entry| entry.get("endpoint"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_colab_status_line(trimmed: &str) -> bool {
    strip_ascii_prefix_ignore_case(trimmed, "[colab]").is_some()
}

fn is_auto_update_banner_line(trimmed: &str) -> bool {
    let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "[colab]") else {
        return false;
    };
    let msg = rest.trim();
    msg.starts_with("A new version of Colab CLI is available:")
        || msg.starts_with("You can run 'colab update --install'")
        || (msg.starts_with("Run '") && msg.ends_with("' to update."))
        || msg.starts_with("To silence this check, set \"enable_update_check\"")
        || msg.starts_with("Notice:")
}

/// Remove any unsolicited leading auto-update / notice banner injected by `colab_cli/auto_update.py`
/// while preserving all actual command/Python stdout verbatim.
fn strip_leading_auto_update_banner(stdout: &str) -> String {
    let lines: Vec<&str> = stdout.split_inclusive('\n').collect();
    let mut idx = 0;
    let mut saw_banner = false;

    while idx < lines.len() {
        let stripped = strip_ansi(lines[idx]);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }
        if is_auto_update_banner_line(trimmed) {
            saw_banner = true;
            idx += 1;
            continue;
        }
        break;
    }

    if !saw_banner {
        return stdout.to_owned();
    }

    let mut out = String::new();
    for line in &lines[idx..] {
        out.push_str(line);
    }
    out
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    if input[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

fn parse_leading_f64(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    let val = trimmed[..end].parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn parse_leading_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<u32>().ok()
}

fn strip_ansi(input: &str) -> String {
    if !input.as_bytes().contains(&0x1b) {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: ESC [ ... final byte 0x40..=0x7E
                    i += 1;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                }
                b']' => {
                    // OSC sequence: ESC ] ... BEL (0x07) or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_exec_fallback_error_redacts_secrets_and_caps_size() {
        let secret_bearer = "ya29.super_secret_oauth_token_value_99999";
        let secret_proxy = "proxy_tok_secret_abcdef0123456789";
        let secret_hf = "hf_SuperSecretTokenValue1234567890";
        let huge_noise = "x".repeat(64 * 1024);
        let stderr = format!(
            "Authorization: Bearer {secret_bearer}\ncolab-runtime-proxy-token={secret_proxy}\nhf_token={secret_hf}\n{huge_noise}"
        );
        let stdout = format!("api_key=\"sk-secret-key-9876543210\" {}", "é".repeat(4000));

        let msg = format_https_exec_fallback_error(
            "ai-personas",
            &stderr,
            &stdout,
            Some(1),
            ColabAuthMode::OAuth2,
        );

        assert!(
            msg.len() <= HTTPS_EXEC_ERROR_MAX_BYTES,
            "error length {} exceeded cap {}",
            msg.len(),
            HTTPS_EXEC_ERROR_MAX_BYTES
        );
        assert!(!msg.contains(secret_bearer), "Bearer token leaked in error");
        assert!(!msg.contains(secret_proxy), "proxy token leaked in error");
        assert!(!msg.contains(secret_hf), "HF token leaked in error");
        assert!(!msg.contains("sk-secret-key-9876543210"), "api_key leaked in error");

        // Directly verify UTF-8 safe capping on huge multi-byte strings too.
        let capped = cap_utf8_bytes(&"é".repeat(5000), HTTPS_EXEC_ERROR_MAX_BYTES);
        assert!(capped.len() <= HTTPS_EXEC_ERROR_MAX_BYTES);
        assert!(capped.ends_with("…[truncated]"));
    }

    #[test]
    fn ws_proxy_upgrade_detection_ignores_transient_disconnects_and_recovers_after_cooldown() {
        // Transient disconnects / timeouts MUST NOT trigger WS upgrade block fallback.
        assert!(!is_ws_proxy_upgrade_blocked_text(
            "websocket._exceptions.WebSocketConnectionClosedException: Connection is already closed.",
            ""
        ));
        assert!(!is_ws_proxy_upgrade_blocked_text(
            "websocket._exceptions.WebSocketTimeoutException: timed out",
            ""
        ));
        assert!(!is_ws_proxy_upgrade_blocked_text(
            "Connection is already closed.",
            ""
        ));

        // Genuine proxy upgrade rejections MUST be detected.
        assert!(is_ws_proxy_upgrade_blocked_text(
            "Handshake status 502 Bad Gateway - protocol error",
            ""
        ));
        assert!(is_ws_proxy_upgrade_blocked_text(
            "Handshake status 501 Not Implemented",
            ""
        ));
        assert!(is_ws_proxy_upgrade_blocked_text(
            "WebSocketBadStatusException: Handshake status 400 Bad Request websocket upgrade denied",
            ""
        ));
        assert!(is_ws_proxy_upgrade_blocked_text(
            "AI_PERSONAS_WS_PROXY_BLOCKED: blocked",
            ""
        ));

        // Timed cooldown activates within window and expires cleanly for WS recovery.
        assert!(is_ws_exec_fallback_active_at(1300, 1100, false));
        assert!(!is_ws_exec_fallback_active_at(1300, 1300, false));
        assert!(!is_ws_exec_fallback_active_at(0, 1100, false));
        assert!(is_ws_exec_fallback_active_at(0, 1100, true));
    }

    #[test]
    fn private_temp_staging_dir_is_isolated_private_subdir() {
        let dir = private_temp_staging_dir().expect("private temp staging dir created");
        assert_ne!(dir, std::env::temp_dir(), "must never chmod bare /tmp");
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&dir)
                .expect("stat staging dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "staging dir must have 0o700 permissions");
        }
    }

    #[test]
    fn validate_session_name_rejects_traversal_and_flags() {
        assert!(validate_session_name("ai-personas").is_ok());
        assert!(validate_session_name("work_01.main").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("-evil").is_err());
        assert!(validate_session_name("../escape").is_err());
        assert!(validate_session_name("colab").is_err());
        assert!(validate_session_name("a/b").is_err());
    }
}

