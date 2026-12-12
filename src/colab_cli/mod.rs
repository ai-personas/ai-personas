//! Google Colab CLI provider (`AccessMode::ColabCli`):
//! accelerator/engine metadata, synthetic Colab hardware profiles and model
//! ranking, official `colab` CLI orchestration, remote OpenAI-compatible
//! server bootstrapping, and managed loopback tunnel/proxy runtime.
pub mod accelerators;
pub mod cli_bridge;
pub mod remote_server;
pub mod runtime;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use accelerators::{
    curated_tpu_vllm_models, default_preset_for_accelerator, looks_like_gguf_selector,
    looks_like_ollama_tag, merge_colab_presets, model_looks_fp8, model_looks_likely_gated,
    model_looks_mxfp4, model_looks_nvfp4, preset_compatible_with_accelerator,
    preset_from_hf_safetensors, rank_models_for_colab, rank_models_for_colab_with_running,
    ColabAccelerator, ColabAuthMode, ColabBridgeKind, ColabPresetModel, ColabServingEngine,
};
pub use cli_bridge::{
    adopt_orphan_session, configure_public_api_quota_project, create_session,
    create_session_cancellable, ensure_colab_binary, ensure_ssh_key, exec_python,
    exec_python_cancellable, find_colab_binary, find_colab_python, find_openssh_binary,
    has_openssh_client, install_colab_cli_via_uv, invalidate_auth_cache, list_sessions,
    login_interactive, login_interactive_to_stderr, logout, probe_auth, probe_auth_fresh,
    probe_cli_version, probe_public_api_status, probe_usage, restart_kernel, stop_session,
    validate_session_name, ColabAuthStatus, ColabLoginPrompt, ColabLoginSession,
    ColabPublicApiStatus, ColabSessionEntry, ColabUsageInfo,
};
pub use remote_server::{
    build_bootstrap_python_script, build_remote_stop_script, build_remote_vitals_script,
    parse_bootstrap_report, write_kernel_proxy_script, RemoteServerLaunchReport,
    RemoteServerLaunchSpec, KERNEL_PROXY_PY,
};
pub use runtime::{
    cancel_in_flight_colab_boot, default_endpoint_base, endpoint_matches_managed,
    ensure_colab_running, has_effective_hf_token, in_flight_colab_boot_status,
    is_llama_cpp_endpoint, live_receipt_metadata, load_colab_state, load_live_colab_state,
    managed_state_matches_request, normalize_colab_endpoint_base, probe_colab_server,
    probe_colab_server_blocking, resolve_colab_api_key, set_session_hf_token, stop_colab_session,
    stop_colab_session_detailed, stop_if_owned_by_pid, update_live_auto_stop_on_exit,
    ColabBenchmarkStore, ColabProgress, ColabServerStatus, ColabStartRequest, ColabStopOutcome,
    ManagedColabState, ResolvedColabApiKey,
};

pub const DEFAULT_COLAB_CLI_PORT: u16 = 18081;
pub const DEFAULT_COLAB_REMOTE_PORT: u16 = 18081;
pub const DEFAULT_COLAB_SESSION_NAME: &str = "ai-personas";
pub const DEFAULT_FALLBACK_COLAB_API_KEY: &str = "colab-cli";
pub const COLAB_CLI_API_KEY_ENV: &str = "PERSONAS_COLAB_CLI_API_KEY";
pub const COLAB_CLI_BINDING_ENV: &str = "PERSONAS_COLAB_CLI_BINDING";
pub const COLAB_CLI_BIN_ENV: &str = "AI_PERSONAS_COLAB_BIN";

fn default_auto_stop_on_exit() -> bool {
    true
}

fn default_allow_low_tier_fallback() -> bool {
    true
}

/// Workspace-level Google Colab CLI configuration stored in `config:runtime`.
/// Contains NO secrets — only loopback endpoint, Colab runtime preferences,
/// session name, and optional Hugging Face model provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceColabConfig {
    pub endpoint_base: String,
    #[serde(default)]
    pub accelerator: ColabAccelerator,
    #[serde(default)]
    pub high_mem: bool,
    #[serde(default)]
    pub engine: ColabServingEngine,
    #[serde(default)]
    pub auth_mode: ColabAuthMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colab_binary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_file: Option<String>,
    #[serde(default = "default_auto_stop_on_exit")]
    pub auto_stop_on_exit: bool,
    #[serde(default = "default_allow_low_tier_fallback")]
    pub allow_low_tier_fallback: bool,
}

impl Default for WorkspaceColabConfig {
    fn default() -> Self {
        Self {
            endpoint_base: default_endpoint_base(DEFAULT_COLAB_CLI_PORT),
            accelerator: ColabAccelerator::default(),
            high_mem: false,
            engine: ColabServingEngine::default(),
            auth_mode: ColabAuthMode::default(),
            session_name: None,
            colab_binary: None,
            hf_repo: None,
            hf_file: None,
            auto_stop_on_exit: default_auto_stop_on_exit(),
            allow_low_tier_fallback: true,
        }
    }
}

fn normalize_opt(field: &mut Option<String>) {
    *field = field
        .take()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
}

impl WorkspaceColabConfig {
    pub fn normalize(&mut self) {
        let trimmed = self.endpoint_base.trim();
        self.endpoint_base = if trimmed.is_empty() {
            default_endpoint_base(DEFAULT_COLAB_CLI_PORT)
        } else {
            trimmed.to_owned()
        };
        self.high_mem &= self.accelerator.supports_high_mem();
        normalize_opt(&mut self.session_name);
        normalize_opt(&mut self.colab_binary);
        normalize_opt(&mut self.hf_repo);
        normalize_opt(&mut self.hf_file);
    }

    pub fn chat_completions_url(&self) -> String {
        let base = self.endpoint_base.trim();
        if base.is_empty() {
            crate::local_llm::chat_completions_url_from_base(&default_endpoint_base(
                DEFAULT_COLAB_CLI_PORT,
            ))
        } else {
            crate::local_llm::chat_completions_url_from_base(base)
        }
    }

    pub fn effective_session_name(&self) -> &str {
        self.session_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_COLAB_SESSION_NAME)
    }
}

fn env_abs_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[cfg(target_os = "windows")]
fn windows_local_app_data_base() -> Option<PathBuf> {
    env_abs_path("LOCALAPPDATA")
        .or_else(|| env_abs_path("USERPROFILE").map(|p| p.join("AppData").join("Local")))
        .or_else(|| env_abs_path("APPDATA"))
}

#[cfg(target_os = "windows")]
fn windows_colab_subdir(base: PathBuf, subdir: &str, legacy_markers: &[&str]) -> PathBuf {
    let legacy = base.join("ai-personas").join("colab-cli");
    let separated = legacy.join(subdir);
    if !separated.exists() && legacy_markers.iter().any(|name| legacy.join(name).exists()) {
        return legacy;
    }
    separated
}

pub fn data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(xdg) = env_abs_path("XDG_DATA_HOME") {
            return Some(xdg.join("ai-personas").join("colab-cli"));
        }
        windows_local_app_data_base()
            .map(|b| windows_colab_subdir(b, "data", &["id_ed25519", "id_ed25519.pub"]))
    }
    #[cfg(not(target_os = "windows"))]
    {
        env_abs_path("XDG_DATA_HOME")
            .or_else(|| env_abs_path("HOME").map(|h| h.join(".local").join("share")))
            .map(|b| b.join("ai-personas").join("colab-cli"))
    }
}

pub fn state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(xdg) = env_abs_path("XDG_STATE_HOME") {
            return Some(xdg.join("ai-personas").join("colab-cli"));
        }
        windows_local_app_data_base().map(|b| {
            windows_colab_subdir(
                b,
                "state",
                &[
                    "colab-sessions.json",
                    "session.json",
                    "server.key",
                    "public-api.json",
                    "auth-cache.json",
                    "benchmarks.json",
                    "accel-cooldowns.json",
                    "ssh-blacklist.json",
                ],
            )
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        env_abs_path("XDG_STATE_HOME")
            .or_else(|| env_abs_path("HOME").map(|h| h.join(".local").join("state")))
            .map(|b| b.join("ai-personas").join("colab-cli"))
    }
}

pub fn sessions_config_path() -> Option<PathBuf> {
    state_dir().map(|d| d.join("colab-sessions.json"))
}

pub fn ssh_key_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("id_ed25519"))
}
