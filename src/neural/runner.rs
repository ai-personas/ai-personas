use super::{
    context::{self, Snapshot},
    failure, now, operations, recovery,
    protocol::*,
    store::{self, Store},
    tools, Result,
};
use crate::{
    persona_model::{FeatureContract, ModelPackage},
    provider::{self, ModelProvider},
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};
mod pdf;
mod returned_file;
use returned_file::{PreparedReturnedFile, ReturnedFile};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct AuthRoute {
    #[arg(long)]
    pub codex_executable: PathBuf,
    #[arg(long)]
    pub host_home: PathBuf,
    #[arg(long)]
    pub codex_home: PathBuf,
}
impl AuthRoute {
    pub(super) fn canonical(self) -> Result<Self> {
        Ok(Self {
            codex_executable: self.codex_executable.canonicalize()?,
            host_home: self.host_home.canonicalize()?,
            codex_home: self.codex_home.canonicalize()?,
        })
    }

    pub(super) fn settings(&self, model: &str, effort: &str) -> Result<provider::DirectSettings> {
        Ok(crate::auth::codex_adapter::configure_codex(
            &self.codex_executable, &self.host_home, &self.codex_home, model, effort,
        )?)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRemoteEndpointConfig {
    pub endpoint_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub custom_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAcpConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceProviderBinding {
    Codex(AuthRoute),
    PlatformKeyFile { path: PathBuf },
    OpenRouterKeyFile { path: PathBuf },
    AnthropicKeyFile { path: PathBuf },
    GeminiKeyFile { path: PathBuf },
    ApiKeyEnv {
        mode: provider::AccessMode,
        env: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    RemoteEndpoint(WorkspaceRemoteEndpointConfig),
    LocalLlm(crate::local_llm::WorkspaceLocalLlmConfig),
    ColabCli(crate::colab_cli::WorkspaceColabConfig),
    AcpCli(WorkspaceAcpConfig),
}

fn access_mode_privacy_tier(mode: provider::AccessMode) -> crate::fabric::PrivacyTier {
    match mode {
        provider::AccessMode::ChatgptOAuth
        | provider::AccessMode::SiwcOAuth
        | provider::AccessMode::Acp
        | provider::AccessMode::OpenCodeApiKey => crate::fabric::PrivacyTier::ConsumerPlan,
        provider::AccessMode::PlatformApiKey
        | provider::AccessMode::OpenRouterApiKey
        | provider::AccessMode::AnthropicApiKey
        | provider::AccessMode::GeminiApiKey => crate::fabric::PrivacyTier::PaidApiZeroRetention,
        provider::AccessMode::LocalLlm
        | provider::AccessMode::ColabCli
        | provider::AccessMode::RemoteEndpoint => crate::fabric::PrivacyTier::SelfHostedPrivate,
    }
}

impl WorkspaceProviderBinding {
    pub fn access_mode(&self) -> provider::AccessMode {
        match self {
            Self::Codex(_) => provider::AccessMode::ChatgptOAuth,
            Self::PlatformKeyFile { .. } => provider::AccessMode::PlatformApiKey,
            Self::OpenRouterKeyFile { .. } => provider::AccessMode::OpenRouterApiKey,
            Self::AnthropicKeyFile { .. } => provider::AccessMode::AnthropicApiKey,
            Self::GeminiKeyFile { .. } => provider::AccessMode::GeminiApiKey,
            Self::ApiKeyEnv { mode, .. } => *mode,
            Self::RemoteEndpoint(_) => provider::AccessMode::RemoteEndpoint,
            Self::LocalLlm(_) => provider::AccessMode::LocalLlm,
            Self::ColabCli(_) => provider::AccessMode::ColabCli,
            Self::AcpCli(_) => provider::AccessMode::Acp,
        }
    }

    pub fn privacy_tier(&self) -> crate::fabric::PrivacyTier {
        match self {
            Self::Codex(_) | Self::AcpCli(_) => crate::fabric::PrivacyTier::ConsumerPlan,
            Self::PlatformKeyFile { .. }
            | Self::OpenRouterKeyFile { .. }
            | Self::AnthropicKeyFile { .. }
            | Self::GeminiKeyFile { .. } => crate::fabric::PrivacyTier::PaidApiZeroRetention,
            Self::ApiKeyEnv { mode, .. } => access_mode_privacy_tier(*mode),
            Self::RemoteEndpoint(_) | Self::LocalLlm(_) | Self::ColabCli(_) => {
                crate::fabric::PrivacyTier::SelfHostedPrivate
            }
        }
    }

    pub fn is_confidential_safe(&self) -> bool {
        self.privacy_tier().is_confidential_safe()
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::RemoteEndpoint(remote)
                if remote.key_file.is_some()
                    && remote
                        .api_key_env
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty()) =>
            {
                Err(failure(
                    "Remote endpoint configuration cannot specify both key_file and api_key_env",
                ))
            }
            Self::ApiKeyEnv { mode, env, .. }
                if !matches!(
                    mode,
                    provider::AccessMode::PlatformApiKey
                        | provider::AccessMode::OpenRouterApiKey
                        | provider::AccessMode::AnthropicApiKey
                        | provider::AccessMode::GeminiApiKey
                        | provider::AccessMode::OpenCodeApiKey
                ) || env.trim().is_empty() =>
            {
                Err(failure(
                    "API key env provider binding requires a hosted API-key access mode and non-empty environment variable name",
                ))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub working_directory: PathBuf,
    pub auth_route: Option<AuthRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_endpoint: Option<WorkspaceRemoteEndpointConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_llm: Option<crate::local_llm::WorkspaceLocalLlmConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colab_cli: Option<crate::colab_cli::WorkspaceColabConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_cli: Option<WorkspaceAcpConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_local_proxy_env: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential_workspace: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_direct_wire_failover_disabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elastic_pool_routing: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub provider_bindings: std::collections::BTreeMap<String, WorkspaceProviderBinding>,
}

impl Config {
    pub fn is_multi_surface(&self) -> bool {
        self.elastic_pool_routing || !self.provider_bindings.is_empty()
    }

    pub fn validate_route_exclusivity(&self) -> Result<()> {
        let active_routes = usize::from(self.auth_route.is_some())
            + usize::from(self.platform_key_file.is_some())
            + usize::from(self.openrouter_key_file.is_some())
            + usize::from(self.anthropic_key_file.is_some())
            + usize::from(self.gemini_key_file.is_some())
            + usize::from(self.remote_endpoint.is_some())
            + usize::from(self.local_llm.is_some())
            + usize::from(self.colab_cli.is_some())
            + usize::from(self.acp_cli.is_some());
        if active_routes > 1 {
            return Err(failure(
                "Workspace runtime configuration specifies multiple mutually exclusive provider routes",
            ));
        }
        if let Some(remote) = &self.remote_endpoint {
            if remote.key_file.is_some()
                && remote
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
            {
                return Err(failure(
                    "Remote endpoint configuration cannot specify both key_file and api_key_env",
                ));
            }
        }
        if self.confidential_workspace {
            if self.auth_route.is_some() || self.acp_cli.is_some() {
                return Err(failure(
                    "Confidential workspace forbids consumer-plan provider routes",
                ));
            }
            for (key, binding) in &self.provider_bindings {
                if !binding.is_confidential_safe() {
                    return Err(failure(format!(
                        "Confidential workspace forbids consumer-plan provider binding '{key}'"
                    )));
                }
            }
        }
        if !self.is_multi_surface() {
            return Ok(());
        }
        for binding in self.provider_bindings.values() {
            binding.validate()?;
        }
        Ok(())
    }

    fn resolve_local_llm(
        &self,
        settings: &provider::DirectSettings,
    ) -> Option<&crate::local_llm::WorkspaceLocalLlmConfig> {
        let target_ep = settings
            .endpoint_url
            .as_deref()
            .and_then(|u| crate::local_llm::normalize_loopback_endpoint_base(u).ok());
        let matches_ep = |local: &crate::local_llm::WorkspaceLocalLlmConfig| -> bool {
            let Some(ref target) = target_ep else {
                return false;
            };
            let mut norm = local.clone();
            norm.normalize();
            crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base)
                .ok()
                .as_deref()
                == Some(target.as_str())
        };
        if let Some(local) = &self.local_llm {
            if target_ep.is_none() || matches_ep(local) {
                return Some(local);
            }
        }
        let mut first_binding = None;
        for binding in self.provider_bindings.values() {
            if let WorkspaceProviderBinding::LocalLlm(local) = binding {
                if matches_ep(local) {
                    return Some(local);
                }
                if first_binding.is_none() {
                    first_binding = Some(local);
                }
            }
        }
        if self.is_multi_surface()
            && (target_ep.is_some()
                || settings
                    .endpoint_url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty()))
        {
            return None;
        }
        self.local_llm.as_ref().or(first_binding)
    }

    fn resolve_colab_cli(
        &self,
        settings: &provider::DirectSettings,
    ) -> Option<&crate::colab_cli::WorkspaceColabConfig> {
        let target_ep = settings
            .endpoint_url
            .as_deref()
            .and_then(|u| crate::colab_cli::normalize_colab_endpoint_base(u).ok());
        let matches_ep = |colab: &crate::colab_cli::WorkspaceColabConfig| -> bool {
            let Some(ref target) = target_ep else {
                return false;
            };
            let mut norm = colab.clone();
            norm.normalize();
            crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                .ok()
                .as_deref()
                == Some(target.as_str())
        };
        if let Some(colab) = &self.colab_cli {
            if target_ep.is_none() || matches_ep(colab) {
                return Some(colab);
            }
        }
        let mut first_binding = None;
        for binding in self.provider_bindings.values() {
            if let WorkspaceProviderBinding::ColabCli(colab) = binding {
                if matches_ep(colab) {
                    return Some(colab);
                }
                if first_binding.is_none() {
                    first_binding = Some(colab);
                }
            }
        }
        if self.is_multi_surface()
            && (target_ep.is_some()
                || settings
                    .endpoint_url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty()))
        {
            return None;
        }
        self.colab_cli.as_ref().or(first_binding)
    }

    fn resolve_remote_endpoint(
        &self,
        settings: &provider::DirectSettings,
    ) -> Option<&WorkspaceRemoteEndpointConfig> {
        let target_ep = settings.endpoint_url.as_deref().and_then(|u| {
            crate::provider::capability_probe::normalize_remote_endpoint_base(u).ok()
        });
        let matches_ep = |remote: &WorkspaceRemoteEndpointConfig| -> bool {
            let Some(ref target) = target_ep else {
                return false;
            };
            crate::provider::capability_probe::normalize_remote_endpoint_base(
                &remote.endpoint_base,
            )
            .ok()
            .as_deref()
                == Some(target.as_str())
        };
        if let Some(remote) = &self.remote_endpoint {
            if target_ep.is_none() || matches_ep(remote) {
                return Some(remote);
            }
        }
        let mut first_binding = None;
        for binding in self.provider_bindings.values() {
            if let WorkspaceProviderBinding::RemoteEndpoint(remote) = binding {
                if matches_ep(remote) {
                    return Some(remote);
                }
                if first_binding.is_none() {
                    first_binding = Some(remote);
                }
            }
        }
        if self.is_multi_surface()
            && (target_ep.is_some()
                || settings
                    .endpoint_url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty()))
        {
            return None;
        }
        self.remote_endpoint.as_ref().or(first_binding)
    }

    fn resolve_acp_cli(&self, settings: &provider::DirectSettings) -> Option<&WorkspaceAcpConfig> {
        let target_agent = settings
            .acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let matches_agent = |acp: &WorkspaceAcpConfig| -> bool {
            match (
                acp.agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                target_agent,
            ) {
                (None, _) => true,
                (Some(cfg_a), _) if cfg_a.eq_ignore_ascii_case("auto") => true,
                (Some(cfg_a), Some(set_a)) => cfg_a.eq_ignore_ascii_case(set_a),
                (Some(_), None) => true,
            }
        };
        if let Some(acp) = &self.acp_cli {
            if matches_agent(acp) {
                return Some(acp);
            }
        }
        let mut first_binding = None;
        for binding in self.provider_bindings.values() {
            if let WorkspaceProviderBinding::AcpCli(acp) = binding {
                if matches_agent(acp) {
                    return Some(acp);
                }
                if first_binding.is_none() {
                    first_binding = Some(acp);
                }
            }
        }
        if self.is_multi_surface() && target_agent.is_some() {
            return None;
        }
        self.acp_cli.as_ref().or(first_binding)
    }

    fn resolve_codex_auth_route(&self) -> Option<&AuthRoute> {
        if let Some(route) = &self.auth_route {
            return Some(route);
        }
        self.provider_bindings.values().find_map(|b| match b {
            WorkspaceProviderBinding::Codex(route) => Some(route),
            _ => None,
        })
    }

    fn resolve_key_file(&self, mode: provider::AccessMode) -> Option<&PathBuf> {
        match mode {
            provider::AccessMode::PlatformApiKey => {
                self.platform_key_file.as_ref().or_else(|| {
                    self.provider_bindings.values().find_map(|b| match b {
                        WorkspaceProviderBinding::PlatformKeyFile { path } => Some(path),
                        _ => None,
                    })
                })
            }
            provider::AccessMode::OpenRouterApiKey => {
                self.openrouter_key_file.as_ref().or_else(|| {
                    self.provider_bindings.values().find_map(|b| match b {
                        WorkspaceProviderBinding::OpenRouterKeyFile { path } => Some(path),
                        _ => None,
                    })
                })
            }
            provider::AccessMode::AnthropicApiKey => {
                self.anthropic_key_file.as_ref().or_else(|| {
                    self.provider_bindings.values().find_map(|b| match b {
                        WorkspaceProviderBinding::AnthropicKeyFile { path } => Some(path),
                        _ => None,
                    })
                })
            }
            provider::AccessMode::GeminiApiKey => self.gemini_key_file.as_ref().or_else(|| {
                self.provider_bindings.values().find_map(|b| match b {
                    WorkspaceProviderBinding::GeminiKeyFile { path } => Some(path),
                    _ => None,
                })
            }),
            _ => None,
        }
    }
}

pub(super) fn emit_runner_jsonl(mut event: Value) {
    if let Some(obj) = event.as_object_mut() {
        obj.entry("ts_unix".to_owned())
            .or_insert_with(|| json!(now()));
    }
    eprintln!("{event}");
}

fn round_pct_2dp(pct: Option<f32>) -> Option<f64> {
    pct.filter(|v| v.is_finite()).map(|v| {
        let rounded = (f64::from(v) * 100.0).round() / 100.0;
        if rounded == 0.0 {
            0.0
        } else {
            rounded
        }
    })
}

fn is_box_drawing_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{2500}'..='\u{257F}' | '\u{2771}' | '\u{25B2}' | '\u{25BC}'
    )
}

fn strip_ansi_sequences(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\x1b') {
        return std::borrow::Cow::Borrowed(text);
    }
    static ANSI_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid ANSI regex")
    });
    re.replace_all(text, "")
}

fn contains_rich_or_traceback(text: &str) -> bool {
    if text.chars().any(is_box_drawing_char) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("traceback (most recent call last)")
        || lower.contains("log tail:")
        || lower.contains("[kernel-proxy]")
        || lower.contains("[kernel_proxy]")
        || (text.contains("File \"") && text.contains("\", line "))
    {
        return true;
    }
    static ASCII_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ASCII_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"\|\s*(?:>\s*)?\d{1,6}\s*\|").expect("valid ASCII Rich gutter regex")
    });
    re.is_match(text)
}

fn is_box_border_or_noise_segment(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| {
        c.is_whitespace()
            || is_box_drawing_char(c)
            || matches!(c, '|' | '-' | '=' | '+' | '_' | '^' | '~' | '>' | '<' | '.')
    }) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("traceback (most recent call last)")
        || (trimmed.starts_with("File \"") && trimmed.contains("\", line "))
        || lower.starts_with("=== jupyter kernel proxy")
        || lower.starts_with("openssh_")
        || lower.starts_with("debug1:")
        || lower.starts_with("debug2:")
        || lower.starts_with("debug3:")
        || lower.starts_with("warning: permanently added")
        || lower.starts_with("authenticated to ")
        || lower.starts_with("transferred: ")
    {
        return true;
    }
    static PY_LOC_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let loc_re = PY_LOC_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^\S*\.py:\d+\s+in\s+\S+").expect("valid python location regex")
    });
    loc_re.is_match(trimmed)
}

fn is_routine_proxy_startup_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    let is_proxy_line = lower.starts_with("[kernel-proxy]")
        || lower.starts_with("[kernel_proxy]")
        || lower.starts_with("kernel-proxy:")
        || lower.starts_with("starting jupyter kernel")
        || lower.starts_with("listening on http://127.0.0.1")
        || lower.starts_with("proxy listening");
    if !is_proxy_line {
        return false;
    }
    let has_error_signal = lower.contains("error")
        || lower.contains("failed")
        || lower.contains("exception")
        || lower.contains("lost")
        || lower.contains("closed")
        || lower.contains("refused")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("kernel slot")
        || lower.contains("exited")
        || lower.contains("prematurely")
        || lower.contains("unreachable")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("429")
        || lower.contains("408")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("cannot")
        || lower.contains("unable")
        || lower.contains("denied")
        || lower.contains("unavailable")
        || lower.contains("killed")
        || lower.contains("abort")
        || lower.contains("died")
        || lower.contains("broken")
        || lower.contains("eof")
        || lower.contains("reset")
        || lower.contains("disconnected")
        || lower.contains("rejected")
        || lower.contains("not found");
    !has_error_signal
}

fn looks_like_error_diagnostic_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("\"error\"")
        || lower.contains("exception:")
        || lower.contains("connection was lost")
        || lower.contains("connection reset")
        || lower.contains("connection refused")
        || lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("kernel slot")
        || lower.contains("exited prematurely")
        || lower.contains("exited during")
        || lower.contains("/health returned")
        || lower.contains("unreachable")
        || lower.contains("failed")
        || lower.contains("unavailable")
        || lower.contains("bad gateway")
        || lower.contains("http 500")
        || lower.contains("http 429")
        || lower.contains("http 408")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("kernel died")
        || lower.contains("kernel busy")
        || lower.contains("channel closed")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("rejected")
        || lower.contains("not found")
        || lower.contains("refused")
        || lower.contains("disconnected")
}

fn strip_kernel_proxy_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    trimmed
        .strip_prefix("[kernel-proxy]")
        .or_else(|| trimmed.strip_prefix("[kernel_proxy]"))
        .or_else(|| trimmed.strip_prefix("kernel-proxy:"))
        .map(str::trim)
        .unwrap_or(trimmed)
}

fn strip_rich_inline(text: &str) -> String {
    static UNICODE_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let unicode_gutter_re = UNICODE_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"[│┃]\s*(?:[❱>]\s*)?\d{1,6}\s*[│┃][^│┃\n]*[│┃]?")
            .expect("valid Unicode Rich gutter regex")
    });
    static ASCII_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ascii_gutter_re = ASCII_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"\|\s*(?:>\s*)?\d{1,6}\s*\|[^|\n]*\|?")
            .expect("valid ASCII Rich gutter regex")
    });
    static BOX_LINE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let box_line_re = BOX_LINE_RE.get_or_init(|| {
        regex::Regex::new(r"[│┃][^│┃\n]*[│┃]").expect("valid Rich box line regex")
    });
    static BORDER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let border_re = BORDER_RE.get_or_init(|| {
        regex::Regex::new(r"[┌└├╭╰][^\n]*?[┐┘┤╮╯]|[┌└├╭╰][─━═\-_= ]+|[─━═]{3,}")
            .expect("valid Rich border regex")
    });

    let step1 = unicode_gutter_re.replace_all(text, " ");
    let step2 = ascii_gutter_re.replace_all(&step1, " ");
    let step3 = box_line_re.replace_all(&step2, |caps: &regex::Captures<'_>| {
        let inner = caps
            .get(0)
            .map_or("", |m| m.as_str())
            .trim_matches(|c| matches!(c, '│' | '┃'))
            .trim();
        if !inner.is_empty()
            && !is_box_border_or_noise_segment(inner)
            && looks_like_error_diagnostic_line(inner)
        {
            format!(" {inner} ")
        } else {
            " ".to_owned()
        }
    });
    let step4 = border_re.replace_all(&step3, " ");
    let mut out = String::with_capacity(step4.len());
    for ch in step4.chars() {
        if is_box_drawing_char(ch) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn clean_rich_fragment(text: &str) -> String {
    let stripped = strip_rich_inline(text);
    let mut kept: Vec<String> = Vec::new();
    let mut skip_next_py_code_line = false;
    for raw_line in stripped.lines() {
        let line_trimmed = raw_line.trim();
        if line_trimmed.is_empty() {
            skip_next_py_code_line = false;
            continue;
        }
        if line_trimmed.starts_with("File \"") && line_trimmed.contains("\", line ") {
            skip_next_py_code_line = true;
            continue;
        }
        if skip_next_py_code_line {
            skip_next_py_code_line = false;
            if raw_line.starts_with("    ") && !looks_like_error_diagnostic_line(line_trimmed) {
                continue;
            }
        }
        for raw_piece in raw_line.split(" | ") {
            let mut trimmed = raw_piece.trim().trim_matches('|').trim();
            if let Some(tb_idx) = trimmed
                .to_ascii_lowercase()
                .find("traceback (most recent call last)")
            {
                if tb_idx > 0 {
                    trimmed = trimmed[..tb_idx].trim();
                } else {
                    continue;
                }
            }
            if trimmed.is_empty()
                || is_box_border_or_noise_segment(trimmed)
                || is_routine_proxy_startup_line(trimmed)
            {
                continue;
            }
            let cleaned = strip_kernel_proxy_prefix(trimmed);
            if cleaned.is_empty() || is_box_border_or_noise_segment(cleaned) {
                continue;
            }
            let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty()
                && kept.last().map(String::as_str) != Some(normalized.as_str())
            {
                kept.push(normalized);
            }
        }
    }
    let mut joined = String::new();
    for part in kept {
        if joined.is_empty()
            || joined.ends_with('(')
            || part.starts_with(')')
            || part.starts_with('.')
            || part.starts_with(',')
        {
            joined.push_str(&part);
        } else if joined.ends_with(':') {
            if part.starts_with("(exit ") {
                joined.pop();
            }
            joined.push(' ');
            joined.push_str(&part);
        } else {
            joined.push_str("; ");
            joined.push_str(&part);
        }
    }
    let joined = joined
        .replace(" ()", "")
        .replace("()", "")
        .replace("( ", "(")
        .replace(" )", ")");
    let mut collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    while collapsed.ends_with(':') || collapsed.ends_with(';') || collapsed.ends_with('(') {
        collapsed.pop();
        collapsed = collapsed.trim_end().to_owned();
    }
    collapsed
}

fn find_log_tail_split(text: &str) -> Option<(&str, &str)> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("log tail:")?;
    let before = text.get(..idx)?;
    let after = text.get(idx + "log tail:".len()..)?;
    Some((before, after))
}

fn extract_tail_diagnostic(tail: &str) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut skip_next_py_code_line = false;
    for raw_line in tail.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            skip_next_py_code_line = false;
            continue;
        }
        if trimmed.starts_with("File \"") && trimmed.contains("\", line ") {
            skip_next_py_code_line = true;
            continue;
        }
        if skip_next_py_code_line {
            skip_next_py_code_line = false;
            if raw_line.starts_with("    ") && !looks_like_error_diagnostic_line(trimmed) {
                continue;
            }
        }
        if is_box_border_or_noise_segment(trimmed) || is_routine_proxy_startup_line(trimmed) {
            continue;
        }
        let cleaned = clean_rich_fragment(trimmed);
        if cleaned.is_empty()
            || is_box_border_or_noise_segment(&cleaned)
            || is_routine_proxy_startup_line(&cleaned)
        {
            continue;
        }
        if candidates.last().map(String::as_str) != Some(cleaned.as_str()) {
            candidates.push(cleaned);
        }
    }
    let best = candidates
        .iter()
        .rev()
        .find(|line| looks_like_error_diagnostic_line(line))
        .or_else(|| candidates.last())?;
    Some(clip_reason(best, 180))
}

fn extract_fallback_diagnostic(text: &str) -> Option<String> {
    let mut best_diag: Option<String> = None;
    let mut last_meaningful: Option<String> = None;
    for raw_line in text.lines() {
        let mut stripped = String::with_capacity(raw_line.len());
        for ch in raw_line.chars() {
            if is_box_drawing_char(ch) {
                stripped.push(' ');
            } else {
                stripped.push(ch);
            }
        }
        let cleaned = strip_kernel_proxy_prefix(stripped.trim())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.is_empty() || is_box_border_or_noise_segment(&cleaned) {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower == "log tail:" || lower == "log tail" {
            continue;
        }
        if looks_like_error_diagnostic_line(&cleaned) {
            best_diag = Some(cleaned);
        } else if !is_routine_proxy_startup_line(raw_line) {
            last_meaningful = Some(cleaned);
        }
    }
    best_diag
        .or(last_meaningful)
        .map(|s| clip_reason(&s, 220))
}

fn sanitize_user_facing_error_with_live(
    raw: &str,
    live: &crate::secret_hygiene::LiveSecretSet,
) -> String {
    let de_ansi = strip_ansi_sequences(raw);
    let trimmed = de_ansi.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Redact before any Rich/traceback extraction or clipping so secrets spanning
    // truncation boundaries can never leak partially.
    let redacted = crate::secret_hygiene::redact_text(trimmed, live).text;
    let text = redacted.trim();
    if text.is_empty() {
        return String::new();
    }
    if !contains_rich_or_traceback(text) {
        return text.to_owned();
    }
    let result = if let Some((headline_raw, tail_raw)) = find_log_tail_split(text) {
        let headline = clean_rich_fragment(headline_raw);
        let diag = extract_tail_diagnostic(tail_raw);
        match (headline.is_empty(), diag) {
            (false, Some(d))
                if !headline
                    .to_ascii_lowercase()
                    .contains(&d.to_ascii_lowercase()) =>
            {
                let head_clean = clip_reason(headline.trim_end_matches('.'), 220);
                format!("{head_clean} — {d}")
            }
            (false, _) => headline,
            (true, Some(d)) => d,
            (true, None) => extract_fallback_diagnostic(headline_raw)
                .or_else(|| extract_fallback_diagnostic(tail_raw))
                .unwrap_or_else(|| "Colab loopback bridge failed".to_owned()),
        }
    } else {
        let cleaned = clean_rich_fragment(text);
        if cleaned.is_empty() {
            extract_fallback_diagnostic(text)
                .unwrap_or_else(|| "Runtime execution failed".to_owned())
        } else {
            cleaned
        }
    };
    clip_reason(&result, 420)
}

pub(super) fn sanitize_user_facing_error(raw: &str) -> String {
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    sanitize_user_facing_error_with_live(raw, &live)
}

pub(super) fn sanitize_user_facing_error_for_db(
    db: &rusqlite::Connection,
    raw: &str,
) -> String {
    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    sanitize_user_facing_error_with_live(raw, &live)
}

fn canonical_state_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn snapshot_work_reference(data: &Value) -> Option<&str> {
    data["work"]["reference"]
        .as_str()
        .or_else(|| data["commission"]["work"]["reference"].as_str())
}

const CONSTRAINED_GPU_HEAVY_PROMPT_BYTES: usize = 64_000;
const ENDPOINT_HEALTH_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const CONTROL_STOP_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(500);
const DISPATCH_WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

const DISPATCH_TIER_DIRECT_OPERATOR: u8 = 0;
const DISPATCH_TIER_URGENT_OR_BROADCAST: u8 = 1;
const DISPATCH_TIER_READY: u8 = 2;
const DISPATCH_TIER_BACKGROUND: u8 = 3;

struct PriorityWaiter {
    actor: Option<String>,
    current_tier: std::sync::atomic::AtomicU8,
    wave: u64,
    completed_turns: u64,
    seq: u64,
    notify: tokio::sync::Notify,
    granted: std::sync::atomic::AtomicBool,
    granted_slot: std::sync::atomic::AtomicI32,
    canceled: std::sync::atomic::AtomicBool,
}

struct PrioritySemState {
    max_permits: usize,
    free_slots: Vec<i32>,
    in_flight_slots: BTreeSet<i32>,
    slot_last_actor: Vec<Option<String>>,
    next_seq: u64,
    waiters: std::collections::BTreeMap<u64, Arc<PriorityWaiter>>,
    tier1_streak: u8,
    tier2_streak: u8,
}

impl PrioritySemState {
    fn sync_free_slots_for_max(&mut self) {
        if self.slot_last_actor.len() < self.max_permits {
            self.slot_last_actor.resize(self.max_permits, None);
        }
        let max_i32 = self.max_permits as i32;
        self.free_slots
            .retain(|&s| s >= 0 && s < max_i32 && !self.in_flight_slots.contains(&s));
        for s in 0..max_i32 {
            if !self.in_flight_slots.contains(&s) && !self.free_slots.contains(&s) {
                self.free_slots.push(s);
            }
        }
    }

    fn take_immediate_slot(&mut self, actor: Option<&str>) -> Option<i32> {
        if self.in_flight_slots.len() >= self.max_permits {
            return None;
        }
        if self.free_slots.is_empty() {
            self.sync_free_slots_for_max();
        }
        if self.free_slots.is_empty() {
            return None;
        }
        // Prefer a free slot whose last_actor matches this actor (KV cache hit),
        // then an unused slot (preserving other actors' cached slots), then lowest slot id.
        let chosen_idx = actor
            .and_then(|a| {
                self.free_slots.iter().position(|&s| {
                    self.slot_last_actor
                        .get(s as usize)
                        .and_then(|last| last.as_deref())
                        == Some(a)
                })
            })
            .or_else(|| {
                self.free_slots.iter().position(|&s| {
                    self.slot_last_actor
                        .get(s as usize)
                        .is_none_or(Option::is_none)
                })
            })
            .unwrap_or(0);
        let slot_id = self.free_slots.remove(chosen_idx);
        self.in_flight_slots.insert(slot_id);
        Some(slot_id)
    }

    fn pop_next_waiter(&mut self, freed_slot_id: i32) -> Option<Arc<PriorityWaiter>> {
        self.waiters
            .retain(|_, w| !w.canceled.load(std::sync::atomic::Ordering::Acquire));
        if self.waiters.is_empty() {
            return None;
        }
        let slot_actor = self
            .slot_last_actor
            .get(freed_slot_id as usize)
            .and_then(|a| a.as_deref());
        let min_tier = self
            .waiters
            .values()
            .map(|w| w.current_tier.load(std::sync::atomic::Ordering::Acquire))
            .min()?;

        let has_tier2 = self.waiters.values().any(|w| {
            w.current_tier.load(std::sync::atomic::Ordering::Acquire) == DISPATCH_TIER_READY
        });
        let has_tier3 = self.waiters.values().any(|w| {
            w.current_tier.load(std::sync::atomic::Ordering::Acquire) == DISPATCH_TIER_BACKGROUND
        });

        let target_tier = if min_tier == DISPATCH_TIER_DIRECT_OPERATOR {
            Some(DISPATCH_TIER_DIRECT_OPERATOR)
        } else if min_tier == DISPATCH_TIER_URGENT_OR_BROADCAST {
            if self.tier1_streak >= 2 {
                if self.tier2_streak >= 2 && has_tier3 {
                    self.tier1_streak = 0;
                    self.tier2_streak = 0;
                    Some(DISPATCH_TIER_BACKGROUND)
                } else if has_tier2 {
                    self.tier1_streak = 0;
                    if has_tier3 {
                        self.tier2_streak = self.tier2_streak.saturating_add(1);
                    } else {
                        self.tier2_streak = 0;
                    }
                    Some(DISPATCH_TIER_READY)
                } else if has_tier3 {
                    self.tier1_streak = 0;
                    self.tier2_streak = 0;
                    Some(DISPATCH_TIER_BACKGROUND)
                } else {
                    self.tier1_streak = self.tier1_streak.saturating_add(1);
                    Some(DISPATCH_TIER_URGENT_OR_BROADCAST)
                }
            } else {
                self.tier1_streak = self.tier1_streak.saturating_add(1);
                Some(DISPATCH_TIER_URGENT_OR_BROADCAST)
            }
        } else if min_tier == DISPATCH_TIER_READY {
            self.tier1_streak = 0;
            if self.tier2_streak >= 2 && has_tier3 {
                self.tier2_streak = 0;
                Some(DISPATCH_TIER_BACKGROUND)
            } else {
                if has_tier3 {
                    self.tier2_streak = self.tier2_streak.saturating_add(1);
                } else {
                    self.tier2_streak = 0;
                }
                Some(DISPATCH_TIER_READY)
            }
        } else {
            self.tier1_streak = 0;
            self.tier2_streak = 0;
            None
        };

        let chosen_seq = self
            .waiters
            .iter()
            .filter(|(_, w)| {
                let t = w.current_tier.load(std::sync::atomic::Ordering::Acquire);
                target_tier.is_none_or(|want| t == want)
            })
            .min_by_key(|(_, w)| {
                let tier = w.current_tier.load(std::sync::atomic::Ordering::Acquire);
                let slot_affinity_hit =
                    slot_actor.is_some() && w.actor.as_deref() == slot_actor;
                let slot_affinity_miss = u8::from(!slot_affinity_hit);
                (tier, w.wave, slot_affinity_miss, w.completed_turns, w.seq)
            })
            .map(|(&seq, _)| seq)?;

        self.waiters.remove(&chosen_seq)
    }

    fn release_slot(&mut self, slot_id: i32, actor: Option<&str>) -> Option<Arc<PriorityWaiter>> {
        self.in_flight_slots.remove(&slot_id);
        if let Some(actor_name) = actor {
            if slot_id >= 0 {
                let idx = slot_id as usize;
                if idx >= self.slot_last_actor.len() {
                    self.slot_last_actor.resize(idx + 1, None);
                }
                self.slot_last_actor[idx] = Some(actor_name.to_owned());
            }
        }
        if slot_id >= 0 && (slot_id as usize) < self.max_permits && !self.free_slots.contains(&slot_id)
        {
            self.free_slots.push(slot_id);
        }
        if self.in_flight_slots.len() >= self.max_permits {
            return None;
        }
        if self.free_slots.is_empty() {
            self.sync_free_slots_for_max();
        }
        let candidate_idx = self
            .free_slots
            .iter()
            .position(|&s| s == slot_id)
            .unwrap_or(0);
        let candidate_slot = *self.free_slots.get(candidate_idx)?;
        let waiter = self.pop_next_waiter(candidate_slot)?;
        self.free_slots.remove(candidate_idx);
        self.in_flight_slots.insert(candidate_slot);
        waiter
            .granted_slot
            .store(candidate_slot, std::sync::atomic::Ordering::Release);
        waiter
            .granted
            .store(true, std::sync::atomic::Ordering::Release);
        Some(waiter)
    }
}

struct PrioritySemaphore {
    state: std::sync::Mutex<PrioritySemState>,
}

struct PriorityPermit<'a> {
    sem: &'a PrioritySemaphore,
    slot_id: i32,
    actor: Option<String>,
}

impl PriorityPermit<'_> {
    pub(super) fn slot_id(&self) -> i32 {
        self.slot_id
    }
}

impl Drop for PriorityPermit<'_> {
    fn drop(&mut self) {
        let to_wake = {
            let mut state = self
                .sem
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.release_slot(self.slot_id, self.actor.as_deref())
        };
        if let Some(waiter) = to_wake {
            waiter.notify.notify_one();
        }
    }
}

struct PriorityWaiterGuard<'a> {
    sem: &'a PrioritySemaphore,
    seq: u64,
    waiter: Arc<PriorityWaiter>,
    consumed: bool,
}

impl Drop for PriorityWaiterGuard<'_> {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        let to_wake = {
            let mut state = self
                .sem
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.waiter
                .canceled
                .store(true, std::sync::atomic::Ordering::Release);
            if state.waiters.remove(&self.seq).is_some() {
                None
            } else if self
                .waiter
                .granted
                .load(std::sync::atomic::Ordering::Acquire)
            {
                let slot_id = self
                    .waiter
                    .granted_slot
                    .load(std::sync::atomic::Ordering::Acquire);
                state.release_slot(slot_id, None)
            } else {
                None
            }
        };
        if let Some(waiter) = to_wake {
            waiter.notify.notify_one();
        }
    }
}

impl PrioritySemaphore {
    fn new(permits: usize) -> Self {
        let max_permits = permits.clamp(1, 16);
        Self {
            state: std::sync::Mutex::new(PrioritySemState {
                max_permits,
                free_slots: (0..max_permits as i32).collect(),
                in_flight_slots: BTreeSet::new(),
                slot_last_actor: vec![None; max_permits],
                next_seq: 0,
                waiters: std::collections::BTreeMap::new(),
                tier1_streak: 0,
                tier2_streak: 0,
            }),
        }
    }

    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .waiters
            .len()
    }

    fn utilization(&self) -> (usize, usize) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.in_flight_slots.len(), state.max_permits)
    }

    fn free_slot_actors(&self) -> Vec<(i32, Option<String>)> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.in_flight_slots.len() >= state.max_permits {
            return Vec::new();
        }
        state
            .free_slots
            .iter()
            .map(|&s| {
                (
                    s,
                    state
                        .slot_last_actor
                        .get(s as usize)
                        .cloned()
                        .flatten(),
                )
            })
            .collect()
    }

    fn resize(&self, new_permits: usize) {
        let new_max = new_permits.clamp(1, 16);
        let mut to_wake = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.max_permits = new_max;
            state.sync_free_slots_for_max();
            while state.in_flight_slots.len() < state.max_permits && !state.free_slots.is_empty() {
                let candidate_slot = state.free_slots[0];
                let Some(waiter) = state.pop_next_waiter(candidate_slot) else {
                    break;
                };
                state.free_slots.remove(0);
                state.in_flight_slots.insert(candidate_slot);
                waiter
                    .granted_slot
                    .store(candidate_slot, std::sync::atomic::Ordering::Release);
                waiter
                    .granted
                    .store(true, std::sync::atomic::Ordering::Release);
                to_wake.push(waiter);
            }
        }
        for waiter in to_wake {
            waiter.notify.notify_one();
        }
    }

    fn sync_permits(&self, new_max: usize) {
        self.resize(new_max);
    }

    fn promote_actor(&self, actor: &str, new_tier: u8) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for waiter in state.waiters.values() {
            if waiter.actor.as_deref() == Some(actor) {
                waiter
                    .current_tier
                    .fetch_min(new_tier, std::sync::atomic::Ordering::AcqRel);
            }
        }
    }

    async fn acquire_fair(
        &self,
        tier: u8,
        wave: u64,
        completed_turns: u64,
        actor: Option<&str>,
    ) -> PriorityPermit<'_> {
        let immediate_or_waiter = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.waiters.is_empty() {
                if let Some(slot_id) = state.take_immediate_slot(actor) {
                    if tier >= DISPATCH_TIER_READY {
                        state.tier1_streak = 0;
                    }
                    Ok(slot_id)
                } else {
                    let seq = state.next_seq;
                    state.next_seq = state.next_seq.wrapping_add(1);
                    let waiter = Arc::new(PriorityWaiter {
                        actor: actor.map(ToOwned::to_owned),
                        current_tier: std::sync::atomic::AtomicU8::new(tier),
                        wave,
                        completed_turns,
                        seq,
                        notify: tokio::sync::Notify::new(),
                        granted: std::sync::atomic::AtomicBool::new(false),
                        granted_slot: std::sync::atomic::AtomicI32::new(-1),
                        canceled: std::sync::atomic::AtomicBool::new(false),
                    });
                    state.waiters.insert(seq, Arc::clone(&waiter));
                    Err((seq, waiter))
                }
            } else {
                let seq = state.next_seq;
                state.next_seq = state.next_seq.wrapping_add(1);
                let waiter = Arc::new(PriorityWaiter {
                    actor: actor.map(ToOwned::to_owned),
                    current_tier: std::sync::atomic::AtomicU8::new(tier),
                    wave,
                    completed_turns,
                    seq,
                    notify: tokio::sync::Notify::new(),
                    granted: std::sync::atomic::AtomicBool::new(false),
                    granted_slot: std::sync::atomic::AtomicI32::new(-1),
                    canceled: std::sync::atomic::AtomicBool::new(false),
                });
                state.waiters.insert(seq, Arc::clone(&waiter));
                Err((seq, waiter))
            }
        };
        let (seq, waiter) = match immediate_or_waiter {
            Ok(slot_id) => {
                return PriorityPermit {
                    sem: self,
                    slot_id,
                    actor: actor.map(ToOwned::to_owned),
                };
            }
            Err(pair) => pair,
        };
        let mut guard = PriorityWaiterGuard {
            sem: self,
            seq,
            waiter,
            consumed: false,
        };
        loop {
            let notified = guard.waiter.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if guard
                .waiter
                .granted
                .load(std::sync::atomic::Ordering::Acquire)
            {
                guard.consumed = true;
                let slot_id = guard
                    .waiter
                    .granted_slot
                    .load(std::sync::atomic::Ordering::Acquire);
                return PriorityPermit {
                    sem: self,
                    slot_id,
                    actor: actor.map(ToOwned::to_owned),
                };
            }
            notified.await;
        }
    }

    #[allow(dead_code)]
    async fn acquire(&self, tier: u8, actor: Option<&str>) -> PriorityPermit<'_> {
        self.acquire_fair(tier, 0, 0, actor).await
    }
}

struct LocalLlmDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: PrioritySemaphore,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct LocalLlmDispatchGuard {
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: PriorityPermit<'static>,
    endpoint_key: Option<String>,
    model_id: String,
}

impl LocalLlmDispatchGuard {
    fn release_heavy(&mut self) {
        self.heavy = None;
    }

    pub(super) fn slot_id(&self) -> i32 {
        self._permit.slot_id()
    }
}

static LOCAL_LLM_DISPATCH_GATE: std::sync::OnceLock<LocalLlmDispatchGate> =
    std::sync::OnceLock::new();

static RECENT_HEALTHY_ENDPOINTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

fn endpoint_recently_probed_healthy(key: &str, max_age: std::time::Duration) -> bool {
    let lock = RECENT_HEALTHY_ENDPOINTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.get(key).is_some_and(|t| t.elapsed() <= max_age)
}

fn mark_endpoint_probed_healthy(key: String) {
    let lock = RECENT_HEALTHY_ENDPOINTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(key, std::time::Instant::now());
}

fn invalidate_endpoint_probed_healthy(prefix: &str) {
    if let Some(lock) = RECENT_HEALTHY_ENDPOINTS.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| !k.starts_with(prefix));
    }
}

fn resolve_local_endpoint_for_gate(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Option<String> {
    settings
        .endpoint_url
        .as_deref()
        .and_then(|u| crate::local_llm::normalize_loopback_endpoint_base(u).ok())
        .or_else(|| {
            cfg.resolve_local_llm(settings).and_then(|l| {
                let mut norm = l.clone();
                norm.normalize();
                crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok()
            })
        })
}

fn local_llm_is_constrained_gpu(endpoint_base: Option<&str>) -> bool {
    if crate::local_llm::runtime::is_vllm_or_sglang_endpoint(endpoint_base) {
        return false;
    }
    if let Some(state) = crate::local_llm::load_live_server_state() {
        let matches_managed = endpoint_base
            .is_none_or(|target| crate::local_llm::endpoint_matches_managed(&state, target));
        if matches_managed {
            return state.parallel_slots <= 1;
        }
        // External unmanaged endpoint (e.g. Ollama, vLLM, SGLang, LM Studio) batches natively.
        return false;
    }
    if endpoint_base.is_some_and(|ep| {
        !ep.contains(&format!(":{}", crate::local_llm::DEFAULT_LOCAL_LLM_PORT))
    }) {
        return false;
    }
    let hw = crate::local_llm::LocalHardwareProfile::detect_cached();
    if hw.has_gpu() && hw.total_vram_gb >= 14.5 {
        return false;
    }
    !(hw.physical_cores >= 8 && hw.ram_available_gb >= 12.0)
}

fn desired_local_llm_permits(endpoint_base: Option<&str>) -> usize {
    if crate::local_llm::runtime::is_vllm_or_sglang_endpoint(endpoint_base) {
        // Give external continuous-batching servers (vLLM / SGLang) queueing headroom
        // so the next persona's request is prefetched/queued with zero inter-turn gap.
        return 10;
    }
    if let Some(state) = crate::local_llm::load_live_server_state() {
        let matches_managed = endpoint_base
            .is_none_or(|target| crate::local_llm::endpoint_matches_managed(&state, target));
        if matches_managed {
            if state.parallel_slots >= 1 {
                let slots = state.parallel_slots as usize;
                // Managed local_llm runs llama-server (`--cont-batching`): grant +1
                // queueing headroom when multi-slot (>= 2), keeping 1-slot setups
                // conservative so queued HTTP requests never time out waiting.
                return if slots >= 2 {
                    (slots + 1).clamp(2, 16)
                } else {
                    1
                };
            }
        } else {
            return 4;
        }
    } else if endpoint_base.is_some_and(|ep| {
        !ep.contains(&format!(":{}", crate::local_llm::DEFAULT_LOCAL_LLM_PORT))
    }) {
        return 4;
    }
    let hw = crate::local_llm::LocalHardwareProfile::detect_cached();
    let base = if hw.has_gpu() && hw.total_vram_gb >= 45.0 {
        8
    } else if hw.has_gpu() && hw.total_vram_gb >= 20.0 {
        4
    } else if (hw.has_gpu() && hw.total_vram_gb >= 14.5)
        || (hw.physical_cores >= 8 && hw.ram_available_gb >= 12.0)
    {
        2
    } else {
        1
    };
    if base >= 2 {
        (base + 1).clamp(2, 16)
    } else {
        1
    }
}

impl LocalLlmDispatchGate {
    fn global(endpoint_base: Option<&str>) -> &'static Self {
        LOCAL_LLM_DISPATCH_GATE.get_or_init(|| {
            let permits = desired_local_llm_permits(endpoint_base);
            Self {
                heavy_dispatch: tokio::sync::Mutex::new(()),
                semaphore: PrioritySemaphore::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        self.semaphore.sync_permits(desired);
    }
}

fn resolve_local_llm_checked<'a>(
    cfg: &'a Config,
    settings: &provider::DirectSettings,
) -> Result<Option<&'a crate::local_llm::WorkspaceLocalLlmConfig>> {
    if settings.mode != provider::AccessMode::LocalLlm {
        return Ok(None);
    }
    if !cfg.is_multi_surface() {
        let Some(local) = &cfg.local_llm else {
            return Ok(None);
        };
        if cfg.auth_route.is_some()
            || cfg.platform_key_file.is_some()
            || cfg.openrouter_key_file.is_some()
            || cfg.anthropic_key_file.is_some()
            || cfg.gemini_key_file.is_some()
            || cfg.remote_endpoint.is_some()
            || cfg.colab_cli.is_some()
            || cfg.acp_cli.is_some()
        {
            return Err(failure(
                "The saved Local LLM configuration does not match this provider configuration",
            ));
        }
        return Ok(Some(local));
    }
    cfg.validate_route_exclusivity()?;
    Ok(cfg.resolve_local_llm(settings))
}

async fn local_llm_needs_start(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Result<bool> {
    let Some(local) = resolve_local_llm_checked(cfg, settings)? else {
        return Ok(false);
    };
    let mut local_norm = local.clone();
    local_norm.normalize();
    let base = crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
        .map_err(failure)?;
    let probe_cache_key = format!("local:{base}:{}", settings.model);
    if endpoint_recently_probed_healthy(&probe_cache_key, ENDPOINT_HEALTH_PROBE_TTL) {
        return Ok(false);
    }
    let status = crate::local_llm::probe_server(&base).await;
    let needs = !status.healthy
        || (status.managed && status.state.as_ref().is_some_and(|s| !s.auth_enabled))
        || (status.managed && status.active_model.as_deref() != Some(settings.model.as_str()));
    if !needs {
        mark_endpoint_probed_healthy(probe_cache_key);
    }
    Ok(needs)
}

fn is_transient_sqlite_busy(err: &super::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>().is_some_and(|sql_err| {
        matches!(
            sql_err,
            rusqlite::Error::SqliteFailure(inner, _)
                if matches!(
                    inner.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

#[derive(Clone, Copy)]
enum DispatchWaitCancel<'a> {
    StoppedOnly,
    PrePrepare { session: Option<&'a str> },
}

#[derive(Clone)]
struct CachedWorkspaceStopState {
    refreshed_at: std::time::Instant,
    global_stopped: bool,
    admission_paused: bool,
    dissolved_works: std::collections::HashSet<String>,
    stopped_works: std::collections::HashSet<String>,
    stopped_personas: std::collections::HashSet<String>,
    finish_sessions: std::collections::HashSet<String>,
    global_control_rev: i64,
    work_control_revs: std::collections::HashMap<String, i64>,
    persona_control_revs: std::collections::HashMap<String, i64>,
}

impl CachedWorkspaceStopState {
    fn is_stopped(&self, work: &str, actor: &str) -> bool {
        self.global_stopped
            || self.dissolved_works.contains(work)
            || self.stopped_works.contains(work)
            || self.stopped_personas.contains(actor)
    }

    fn control_versions_changed(
        &self,
        work: &str,
        actor: &str,
        anchor: &DecisionFreshnessAnchor,
    ) -> bool {
        match anchor.expected_control_revs {
            Some(expected) => {
                self.global_control_rev > expected.global
                    || self.work_control_revs.get(work).copied().unwrap_or(0) > expected.work
                    || self.persona_control_revs.get(actor).copied().unwrap_or(0)
                        > expected.persona
            }
            None => false,
        }
    }

    fn matches_cancel(&self, work: &str, actor: &str, policy: DispatchWaitCancel<'_>) -> bool {
        if self.is_stopped(work, actor) {
            return true;
        }
        match policy {
            DispatchWaitCancel::StoppedOnly => false,
            DispatchWaitCancel::PrePrepare { session } => {
                self.admission_paused
                    || session.is_some_and(|s| self.finish_sessions.contains(s))
            }
        }
    }
}

struct WorkspaceControlCache {
    state: std::sync::Mutex<Option<CachedWorkspaceStopState>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl WorkspaceControlCache {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }
}

static WORKSPACE_CONTROL_CACHES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<WorkspaceControlCache>>>,
> = std::sync::OnceLock::new();

fn workspace_control_cache(root: &Path) -> Arc<WorkspaceControlCache> {
    let map = WORKSPACE_CONTROL_CACHES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    let entry = Arc::new(WorkspaceControlCache::new());
    guard.insert(key, Arc::clone(&entry));
    entry
}

fn snapshot_workspace_controls(db: &rusqlite::Connection) -> Result<CachedWorkspaceStopState> {
    let mut global_stopped = false;
    let mut admission_paused = false;
    let mut stopped_works = std::collections::HashSet::new();
    let mut stopped_personas = std::collections::HashSet::new();
    let mut global_control_rev = 0_i64;
    let mut work_control_revs = std::collections::HashMap::new();
    let mut persona_control_revs = std::collections::HashMap::new();
    {
        let mut stmt = db.prepare_cached("SELECT scope, state, revision FROM controls")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let scope: String = row.get(0)?;
            let state: String = row.get(1)?;
            let revision: i64 = row.get(2)?;
            let stopped = state != "running";
            if scope == "global" {
                global_stopped = stopped;
                global_control_rev = revision;
            } else if scope == "admission" {
                admission_paused = stopped;
            } else if let Some(work_id) = scope.strip_prefix("work:") {
                if revision != 0 {
                    work_control_revs.insert(work_id.to_owned(), revision);
                }
                if stopped {
                    stopped_works.insert(work_id.to_owned());
                }
            } else if let Some(persona_id) = scope.strip_prefix("persona:") {
                if revision != 0 {
                    persona_control_revs.insert(persona_id.to_owned(), revision);
                }
                if stopped {
                    stopped_personas.insert(persona_id.to_owned());
                }
            }
        }
    }
    let mut dissolved_works = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached(
            "SELECT h.id FROM heads h JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'work'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.phase') = 'dissolved'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            dissolved_works.insert(row.get::<_, String>(0)?);
        }
    }
    let mut finish_sessions = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached("SELECT id FROM heads WHERE kind = 'run_finish'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            finish_sessions.insert(row.get::<_, String>(0)?);
        }
    }
    Ok(CachedWorkspaceStopState {
        refreshed_at: std::time::Instant::now(),
        global_stopped,
        admission_paused,
        dissolved_works,
        stopped_works,
        stopped_personas,
        finish_sessions,
        global_control_rev,
        work_control_revs,
        persona_control_revs,
    })
}

fn update_workspace_control_cache(root: &Path, snapshot: CachedWorkspaceStopState) {
    let cache = workspace_control_cache(root);
    let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(snapshot);
}

fn invalidate_workspace_control_cache(root: &Path) {
    let cache = workspace_control_cache(root);
    let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

pub(crate) fn notify_control_change(root: &Path) {
    invalidate_workspace_control_cache(root);
    notify_workspace_wakeup(root);
}

async fn wait_shutdown_signal(rx: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match rx {
        Some(rx) => {
            if *rx.borrow_and_update() {
                return;
            }
            loop {
                if rx.changed().await.is_err() || *rx.borrow_and_update() {
                    return;
                }
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn cached_workspace_controls(root: &Path) -> Option<CachedWorkspaceStopState> {
    let cache = workspace_control_cache(root);
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return Some(cached.clone());
            }
        }
    }
    // Singleflight refresh per workspace so concurrent waiting/streaming personas
    // share one inspection read per TTL instead of issuing 20x duplicate SQL queries.
    let _refresh_guard = cache.refresh_lock.lock().await;
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return Some(cached.clone());
            }
        }
    }
    let root_owned = root.to_path_buf();
    let refreshed = tokio::task::spawn_blocking(move || {
        for attempt in 0..3 {
            match store::open_inspection(&root_owned)
                .and_then(|db| snapshot_workspace_controls(&db))
            {
                Ok(snapshot) => return Ok(Some(snapshot)),
                Err(ref err) if is_transient_sqlite_busy(err) => {
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                        continue;
                    }
                    // Transient SQLite lock contention is NOT an operator stop command.
                    return Ok(None);
                }
                Err(_) => return Err(()),
            }
        }
        Ok(None)
    })
    .await;
    match refreshed {
        Ok(Ok(Some(snapshot))) => {
            let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(snapshot.clone());
            Some(snapshot)
        }
        Ok(Ok(None)) => {
            // Busy: fall back to last known cached stop status (or None if none).
            let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        Ok(Err(())) => None,
        Err(_) => None,
    }
}

async fn dispatch_wait_canceled_async(
    root: &Path,
    work: &str,
    actor: &str,
    policy: DispatchWaitCancel<'_>,
) -> bool {
    if crate::process_control::signal().is_some() {
        return true;
    }
    cached_workspace_controls(root)
        .await
        .is_some_and(|c| c.matches_cancel(work, actor, policy))
}

async fn control_stopped_async(root: &Path, work: &str, actor: &str) -> bool {
    dispatch_wait_canceled_async(root, work, actor, DispatchWaitCancel::StoppedOnly).await
}

#[allow(clippy::too_many_arguments)]
async fn acquire_local_llm_guard_base(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    urgency_tier: u8,
    wave: u64,
    completed_turns: u64,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<LocalLlmDispatchGuard> {
    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(Box::new(InvocationCanceled(
            "control stopped before provider dispatch".into(),
        )));
    }
    let endpoint_for_init = resolve_local_endpoint_for_gate(cfg, settings);
    let ep_for_guard = endpoint_for_init.clone();
    let gate = tokio::task::spawn_blocking(move || {
        let ep = endpoint_for_init.as_deref();
        let gate = LocalLlmDispatchGate::global(ep);
        gate.sync_permits(desired_local_llm_permits(ep));
        gate
    })
    .await
    .map_err(|e| failure(format!("local LLM semaphore init failed: {e}")))?;

    // Strict lock ordering: semaphore -> startup -> lifecycle -> heavy_dispatch.
    let acquire = gate
        .semaphore
        .acquire_fair(urgency_tier, wave, completed_turns, Some(actor));
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => break p,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let needs_start = {
        let probe_fut = local_llm_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => break res?,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
        }
    };
    if !needs_start {
        return Ok(LocalLlmDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            endpoint_key: ep_for_guard,
            model_id: settings.model.clone(),
        });
    }

    // Serialize cold-start/model-switch attempts behind `startup` so concurrent
    // callers never queue on `lifecycle.write()` and serialize 60-150s inference
    // turns behind a downgraded write lock.
    drop(read_guard);
    let startup_fut = gate.startup.lock();
    tokio::pin!(startup_fut);
    let startup_guard = loop {
        tokio::select! {
            g = &mut startup_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let still_needs_start = {
        let probe_fut = local_llm_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => break res?,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
        }
    };
    if !still_needs_start {
        let read_guard = gate.lifecycle.read().await;
        drop(startup_guard);
        return Ok(LocalLlmDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            endpoint_key: ep_for_guard,
            model_id: settings.model.clone(),
        });
    }

    // Drain all in-flight local streams via the exclusive lifecycle lock before
    // starting or switching llama-server so concurrent personas are never killed mid-stream.
    let write_fut = gate.lifecycle.write();
    tokio::pin!(write_fut);
    let write_guard = loop {
        tokio::select! {
            g = &mut write_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("local:");
    ensure_local_llm_ready(
        root,
        work,
        actor,
        invocation,
        cfg,
        settings,
        cancel_policy,
        shutdown_rx.clone(),
    )
    .await?;

    let ep_after = resolve_local_endpoint_for_gate(cfg, settings);
    let _ = tokio::task::spawn_blocking(move || {
        gate.sync_permits(desired_local_llm_permits(ep_after.as_deref()));
    })
    .await;

    // Drop write_guard before re-acquiring read_guard while still holding
    // startup_guard (so no other writer can queue on lifecycle), then release startup_guard.
    drop(write_guard);
    let read_guard = gate.lifecycle.read().await;
    drop(startup_guard);

    Ok(LocalLlmDispatchGuard {
        heavy: None,
        _lifecycle: read_guard,
        _permit: permit,
        endpoint_key: ep_for_guard,
        model_id: settings.model.clone(),
    })
}

async fn attach_local_llm_heavy_guard(
    guard: &mut LocalLlmDispatchGuard,
    root: &Path,
    work: &str,
    actor: &str,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
) -> Result<()> {
    if guard.heavy.is_some() || prompt_bytes < CONSTRAINED_GPU_HEAVY_PROMPT_BYTES {
        return Ok(());
    }
    let ep = resolve_local_endpoint_for_gate(cfg, settings);
    let (gate, needs_heavy) = tokio::task::spawn_blocking(move || {
        let ep_ref = ep.as_deref();
        let gate = LocalLlmDispatchGate::global(ep_ref);
        (gate, local_llm_is_constrained_gpu(ep_ref))
    })
    .await
    .map_err(|e| failure(format!("local LLM heavy gate init failed: {e}")))?;
    if !needs_heavy {
        return Ok(());
    }
    let heavy_fut = gate.heavy_dispatch.lock();
    tokio::pin!(heavy_fut);
    let heavy_guard = loop {
        tokio::select! {
            g = &mut heavy_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };
    guard.heavy = Some(heavy_guard);
    Ok(())
}

struct CancelBridgeGuard {
    done: Arc<std::sync::atomic::AtomicBool>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    disarmed: bool,
}

impl CancelBridgeGuard {
    fn new(
        done: Arc<std::sync::atomic::AtomicBool>,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            done,
            cancel,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
        self.done.store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for CancelBridgeGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.cancel
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.done.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
async fn ensure_local_llm_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    cancel_policy: DispatchWaitCancel<'_>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let Some(local) = resolve_local_llm_checked(cfg, settings)? else {
        return Ok(());
    };
    let mut local_norm = local.clone();
    local_norm.normalize();
    let base = crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
        .map_err(failure)?;
    let status = crate::local_llm::probe_server(&base).await;
    let needs_start = !status.healthy
        || (status.managed && status.state.as_ref().is_some_and(|s| !s.auth_enabled))
        || (status.managed && status.active_model.as_deref() != Some(settings.model.as_str()));
    if !needs_start {
        return Ok(());
    }
    let (Some(hf_repo), Some(hf_file)) = (
        local_norm
            .hf_repo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        local_norm
            .hf_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) else {
        return Ok(());
    };
    let spec = crate::local_llm::find_curated_model(&settings.model)
        .filter(|s| s.hf_repo == hf_repo && s.hf_file == hf_file)
        .unwrap_or_else(|| {
            crate::local_llm::LocalModelSpec::custom_hf(
                Some(&settings.model),
                hf_repo,
                hf_file,
                "Configured workspace local model",
            )
        });
    let port = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::local_llm::DEFAULT_LOCAL_LLM_PORT);
    let hw = tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect_cached)
        .await
        .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut done_guard = CancelBridgeGuard::new(done.clone(), cancel.clone());
    let cancel_watch = cancel.clone();
    let done_watch = done.clone();
    let watch_root = root.to_owned();
    let watch_work = work.to_owned();
    let watch_actor = actor.to_owned();
    let watch_pre_prepare = matches!(cancel_policy, DispatchWaitCancel::PrePrepare { .. });
    let watch_session = match cancel_policy {
        DispatchWaitCancel::PrePrepare { session } => session.map(str::to_owned),
        DispatchWaitCancel::StoppedOnly => None,
    };
    let watch_shutdown = shutdown_rx;
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_shutdown.as_ref().is_some_and(|rx| *rx.borrow())
                || watch_store.as_ref().is_some_and(|s| {
                    control_observation(s, &watch_work, &watch_actor).is_some()
                        || (watch_pre_prepare
                            && (admission_paused(&s.db).unwrap_or(false)
                                || super::live::finish_requested(&s.db, watch_session.as_deref())
                                    .unwrap_or(false)))
                })
            {
                cancel_watch.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    let result = crate::local_llm::ensure_model_running(
        &spec,
        &hw,
        port,
        &|p| {
            let mut payload = json!({
                "event": "local_llm_setup",
                "actor": actor,
                "phase": p.phase,
                "message": sanitize_user_facing_error(&p.message),
            });
            if let Some(inv) = invocation {
                payload["invocation"] = json!(inv);
            }
            emit_runner_jsonl(payload);
        },
        Some(cancel.clone()),
    )
    .await;
    done_guard.disarm();
    let _ = watcher.await;
    if let Err(err_msg) = result {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Box::new(InvocationCanceled(err_msg)));
        }
        return Err(failure(err_msg));
    }
    Ok(())
}

struct ColabCliDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: PrioritySemaphore,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct ColabCliDispatchGuard {
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: PriorityPermit<'static>,
    target_key: Option<(String, String)>,
}

impl ColabCliDispatchGuard {
    fn release_heavy(&mut self) {
        self.heavy = None;
    }

    pub(super) fn slot_id(&self) -> i32 {
        self._permit.slot_id()
    }
}

struct AcpCliDispatchGate {
    semaphore: PrioritySemaphore,
}

struct AcpCliDispatchGuard {
    _permit: PriorityPermit<'static>,
    agent_key: Option<String>,
}

static ACP_CLI_DISPATCH_GATE: std::sync::OnceLock<AcpCliDispatchGate> =
    std::sync::OnceLock::new();

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or_else(|| u64::try_from(now()).unwrap_or(0).saturating_mul(1000))
}

fn direct_wire_lease_surface(mode: provider::AccessMode) -> Option<crate::fabric::PoolSurfaceKind> {
    use crate::fabric::PoolSurfaceKind;
    match mode {
        provider::AccessMode::ChatgptOAuth => Some(PoolSurfaceKind::ChatgptCodexResponses),
        provider::AccessMode::PlatformApiKey => Some(PoolSurfaceKind::PlatformApi),
        provider::AccessMode::OpenRouterApiKey => Some(PoolSurfaceKind::OpenRouterApi),
        provider::AccessMode::AnthropicApiKey => Some(PoolSurfaceKind::AnthropicApiKey),
        provider::AccessMode::GeminiApiKey => Some(PoolSurfaceKind::GeminiApiCredits),
        provider::AccessMode::RemoteEndpoint => Some(PoolSurfaceKind::RemoteEndpoint),
        _ => None,
    }
}

fn is_surface_snapshot_locally_velocity_paced(
    snap: &crate::fabric::SurfaceSafetySnapshot,
) -> bool {
    snap.envelope
        .max_requests_per_minute
        .is_some_and(|lim| snap.used_last_minute >= lim)
        || snap
            .envelope
            .max_requests_per_hour
            .is_some_and(|lim| snap.used_last_hour >= lim)
}

fn is_surface_snapshot_unavailable(
    snap: &crate::fabric::SurfaceSafetySnapshot,
    now_unix: u64,
) -> bool {
    snap.explicitly_disabled
        || snap.circuit_breaker.is_some()
        || !snap.health.is_routable_at(now_unix)
        || snap.health.active_limit_until(now_unix).is_some()
        || snap
            .envelope
            .max_requests_per_day
            .is_some_and(|lim| snap.used_last_day >= lim)
        || snap
            .effective_headroom_at(now_unix)
            .is_some_and(|h| h <= 0.01)
}

fn is_surface_snapshot_momentarily_busy(
    snap: &crate::fabric::SurfaceSafetySnapshot,
    now_unix: u64,
) -> bool {
    !is_surface_snapshot_unavailable(snap, now_unix)
        && (snap.active_inflight >= snap.envelope.max_concurrent_inflight
            || snap.spacing_wait_ms > 0
            || is_surface_snapshot_locally_velocity_paced(snap))
}

fn active_workcell_inflight_for_surface(
    registry: &crate::fabric::FabricRegistry,
    kind: crate::fabric::PoolSurfaceKind,
    now_ms: u64,
) -> u32 {
    registry
        .db
        .query_row(
            "SELECT COUNT(*) FROM surface_leases
             WHERE surface = ?1 AND lane_kind = ?2 AND expires_unix_ms > ?3",
            params![
                kind.surface_slug(),
                crate::fabric::SurfaceLaneKind::WorkcellAcp.as_str(),
                i64::try_from(now_ms).unwrap_or(i64::MAX),
            ],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .and_then(|c| u32::try_from(c.max(0)).ok())
        .unwrap_or(0)
}

fn healthy_acp_cli_permits_raw(
    registry: Option<&crate::fabric::FabricRegistry>,
    safety_map: &std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    >,
    now_ms: u64,
) -> usize {
    let installed = provider::acp::list_installed_acp_brain_agents();
    let installed_ids: Vec<&str> = installed.iter().map(|d| d.id.as_str()).collect();
    healthy_acp_cli_permits_raw_for_installed(registry, safety_map, now_ms, &installed_ids)
}

fn healthy_acp_cli_permits_raw_for_installed(
    registry: Option<&crate::fabric::FabricRegistry>,
    safety_map: &std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    >,
    now_ms: u64,
    installed_ids: &[&str],
) -> usize {
    let explicit_cap = std::env::var("AI_PERSONAS_ACP_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok());
    let now_unix = now_ms / 1000;

    let mut total = 0usize;
    let mut seen_surfaces = BTreeSet::new();

    let snap_blocked = |snap: &crate::fabric::SurfaceSafetySnapshot| -> bool {
        is_surface_snapshot_unavailable(snap, now_unix)
            || is_surface_snapshot_locally_velocity_paced(snap)
    };

    if let Some(registry) = registry {
        let pools = registry.list_pools().unwrap_or_default();
        for id in installed_ids {
            if let Some(kind) = crate::fabric::parse_installed_cli_acp_surface(id) {
                if !seen_surfaces.insert(kind) {
                    continue;
                }
                let matching_pools: Vec<&crate::fabric::EnrolledPool> = pools
                    .iter()
                    .filter(|p| crate::fabric::parse_surface_kind(&p.surface) == Some(kind))
                    .collect();
                if !matching_pools.is_empty() && !matching_pools.iter().any(|p| p.enabled) {
                    continue;
                }
                let snap = safety_map
                    .get(&kind)
                    .cloned()
                    .or_else(|| registry.surface_safety_snapshot(kind, None, now_ms).ok());
                if let Some(snap) = snap {
                    if snap_blocked(&snap) {
                        continue;
                    }
                    let workcell_inflight =
                        active_workcell_inflight_for_surface(registry, kind, now_ms);
                    total = total.saturating_add(
                        snap.envelope
                            .max_concurrent_inflight
                            .saturating_sub(workcell_inflight) as usize,
                    );
                } else if !registry.is_surface_explicitly_disabled(kind.surface_slug()) {
                    let env = crate::fabric::SurfaceSafetyEnvelope::resolve(kind, None);
                    let workcell_inflight =
                        active_workcell_inflight_for_surface(registry, kind, now_ms);
                    total = total.saturating_add(
                        env.max_concurrent_inflight
                            .saturating_sub(workcell_inflight) as usize,
                    );
                }
            } else {
                total = total.saturating_add(2);
            }
        }
    } else {
        for id in installed_ids {
            if let Some(kind) = crate::fabric::parse_installed_cli_acp_surface(id) {
                if !seen_surfaces.insert(kind) {
                    continue;
                }
                if let Some(snap) = safety_map.get(&kind) {
                    if snap_blocked(snap) {
                        continue;
                    }
                    total = total.saturating_add(snap.envelope.max_concurrent_inflight as usize);
                } else {
                    let env = crate::fabric::SurfaceSafetyEnvelope::resolve(kind, None);
                    total = total.saturating_add(env.max_concurrent_inflight as usize);
                }
            } else {
                total = total.saturating_add(2);
            }
        }
    }

    let mut permits = total.min(16);
    if let Some(cap) = explicit_cap {
        permits = permits.min(cap);
    }
    permits
}

fn desired_acp_cli_permits_dynamic() -> usize {
    let now_ms = now_unix_ms();
    match crate::fabric::FabricRegistry::open_default() {
        Ok(registry) => {
            let safety_map: std::collections::BTreeMap<
                crate::fabric::PoolSurfaceKind,
                crate::fabric::SurfaceSafetySnapshot,
            > = registry
                .list_surface_safety(now_ms)
                .unwrap_or_default()
                .into_iter()
                .map(|snap| (snap.surface, snap))
                .collect();
            healthy_acp_cli_permits_raw(Some(&registry), &safety_map, now_ms)
                .max(1)
                .clamp(1, 16)
        }
        Err(_) => {
            let empty = std::collections::BTreeMap::new();
            healthy_acp_cli_permits_raw(None, &empty, now_ms)
                .max(1)
                .clamp(1, 16)
        }
    }
}

impl AcpCliDispatchGate {
    fn global() -> &'static Self {
        ACP_CLI_DISPATCH_GATE.get_or_init(|| Self {
            semaphore: PrioritySemaphore::new(desired_acp_cli_permits_dynamic()),
        })
    }

    fn sync_permits(&self, desired: usize) {
        self.semaphore.sync_permits(desired);
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_acp_cli_guard_base(
    root: &Path,
    work: &str,
    actor: &str,
    cfg: &Config,
    settings: &provider::DirectSettings,
    urgency_tier: u8,
    wave: u64,
    completed_turns: u64,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<AcpCliDispatchGuard> {
    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(Box::new(InvocationCanceled(
            "control stopped before provider dispatch".into(),
        )));
    }
    let gate = tokio::task::spawn_blocking(|| {
        let desired = desired_acp_cli_permits_dynamic();
        let gate = AcpCliDispatchGate::global();
        gate.sync_permits(desired);
        gate
    })
    .await
    .map_err(|e| failure(format!("ACP CLI dispatch gate init failed: {e}")))?;
    let acquire = gate
        .semaphore
        .acquire_fair(urgency_tier, wave, completed_turns, Some(actor));
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => break p,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };
    let agent_key = settings
        .acp_agent
        .clone()
        .or_else(|| cfg.resolve_acp_cli(settings).and_then(|c| c.agent.clone()));
    Ok(AcpCliDispatchGuard {
        _permit: permit,
        agent_key,
    })
}

const DIRECT_WIRE_LEASE_TTL_SECS: u64 = 900;
const DIRECT_WIRE_LEASE_HEARTBEAT_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(180);

async fn release_direct_wire_guard_async(guard: Option<crate::fabric::SurfaceLeaseGuard>) {
    if let Some(dw_guard) = guard {
        let _ = tokio::task::spawn_blocking(move || drop(dw_guard)).await;
    }
}

async fn release_pre_dispatch_guard_async(guard: PreDispatchGuard) {
    if let PreDispatchGuard::DirectWire(dw_guard) = guard {
        let _ = tokio::task::spawn_blocking(move || drop(dw_guard)).await;
    }
}

enum DirectWireLeaseOutcome {
    Acquired(Option<crate::fabric::SurfaceLeaseGuard>),
    Deferred {
        retry_at_unix: u64,
        reason: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn acquire_direct_wire_surface_lease(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    surface: crate::fabric::PoolSurfaceKind,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<DirectWireLeaseOutcome> {
    use crate::fabric::{SurfaceLaneKind, SurfaceLeaseDenied};

    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(Box::new(InvocationCanceled(
            "control stopped before provider dispatch".into(),
        )));
    }
    let Some(db_path) = crate::fabric::default_fabric_registry_path() else {
        return Ok(DirectWireLeaseOutcome::Acquired(None));
    };
    let owner_label = match invocation {
        Some(inv) => format!("brain:{work}:{actor}:{inv}"),
        None => format!("brain:{work}:{actor}"),
    };
    const MAX_SHORT_VELOCITY_WAIT_MS: u64 = 65_000;
    const MAX_SHORT_COOLDOWN_WAIT_SECS: u64 = 15;

    loop {
        if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
            || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
        {
            return Err(Box::new(InvocationCanceled(
                "control stopped before provider dispatch".into(),
            )));
        }
        let db_path_c = db_path.clone();
        let owner_c = owner_label.clone();
        let attempt = tokio::select! {
            res = tokio::task::spawn_blocking(move || {
                let reg = crate::fabric::FabricRegistry::open(&db_path_c)
                    .map_err(SurfaceLeaseDenied::RegistryError)?;
                reg.try_acquire_surface_lease(
                    surface,
                    SurfaceLaneKind::BrainDirectWire,
                    &owner_c,
                    DIRECT_WIRE_LEASE_TTL_SECS,
                )
            }) => match res {
                Ok(inner) => inner,
                Err(join_err) => Err(SurfaceLeaseDenied::RegistryError(join_err.to_string())),
            },
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
        };
        match attempt {
            Ok(guard) => return Ok(DirectWireLeaseOutcome::Acquired(Some(guard))),
            Err(SurfaceLeaseDenied::LaunchSpacingWait { wait_ms, .. }) => {
                let sleep_ms = wait_ms.clamp(25, 500);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                    _ = wait_shutdown_signal(&mut shutdown_rx) => {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
            Err(SurfaceLeaseDenied::ConcurrencyFull { .. }) => {
                tokio::select! {
                    _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {}
                    _ = wait_shutdown_signal(&mut shutdown_rx) => {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
            Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                surface,
                window,
                used,
                limit,
                retry_after_ms,
            }) => {
                if retry_after_ms <= MAX_SHORT_VELOCITY_WAIT_MS {
                    let sleep_ms = retry_after_ms.clamp(50, 500);
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                        _ = wait_shutdown_signal(&mut shutdown_rx) => {
                            return Err(Box::new(InvocationCanceled(
                                "control stopped before provider dispatch".into(),
                            )));
                        }
                    }
                } else {
                    let wait_secs = (retry_after_ms.saturating_add(999) / 1000).max(1);
                    let now_u64 = u64::try_from(now()).unwrap_or(0);
                    return Ok(DirectWireLeaseOutcome::Deferred {
                        retry_at_unix: now_u64.saturating_add(wait_secs),
                        reason: format!(
                            "Provider surface '{}' {window} velocity budget exhausted ({used}/{limit}); retry after {wait_secs}s",
                            surface.surface_slug(),
                        ),
                    });
                }
            }
            Err(SurfaceLeaseDenied::Cooldown {
                surface,
                reset_at_unix,
                reason,
            }) => {
                let now_u64 = u64::try_from(now()).unwrap_or(0);
                let rem_secs = reset_at_unix.saturating_sub(now_u64);
                if rem_secs <= MAX_SHORT_COOLDOWN_WAIT_SECS {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                        _ = wait_shutdown_signal(&mut shutdown_rx) => {
                            return Err(Box::new(InvocationCanceled(
                                "control stopped before provider dispatch".into(),
                            )));
                        }
                    }
                } else {
                    return Ok(DirectWireLeaseOutcome::Deferred {
                        retry_at_unix: reset_at_unix.max(now_u64.saturating_add(1)),
                        reason: format!(
                            "Provider surface '{}' is cooling down until {reset_at_unix} ({reason})",
                            surface.surface_slug()
                        ),
                    });
                }
            }
            Err(SurfaceLeaseDenied::Disabled { surface }) => {
                return Err(failure(format!(
                    "Provider surface '{}' is disabled in fabric safety policy",
                    surface.surface_slug()
                )));
            }
            Err(SurfaceLeaseDenied::CircuitOpen {
                surface,
                reset_at_unix,
                requires_manual_reset,
                reason,
            }) => {
                if requires_manual_reset {
                    return Err(failure(format!(
                        "Provider surface '{}' circuit breaker is open until {reset_at_unix} ({reason})",
                        surface.surface_slug()
                    )));
                }
                let now_u64 = u64::try_from(now()).unwrap_or(0);
                let rem_secs = reset_at_unix.saturating_sub(now_u64);
                if rem_secs <= MAX_SHORT_COOLDOWN_WAIT_SECS {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                        _ = wait_shutdown_signal(&mut shutdown_rx) => {
                            return Err(Box::new(InvocationCanceled(
                                "control stopped before provider dispatch".into(),
                            )));
                        }
                    }
                } else {
                    return Ok(DirectWireLeaseOutcome::Deferred {
                        retry_at_unix: reset_at_unix.max(now_u64.saturating_add(1)),
                        reason: format!(
                            "Provider surface '{}' circuit breaker is open until {reset_at_unix} ({reason})",
                            surface.surface_slug()
                        ),
                    });
                }
            }
            Err(SurfaceLeaseDenied::RegistryError(_)) => {
                return Ok(DirectWireLeaseOutcome::Acquired(None));
            }
        }
    }
}

enum PreDispatchGuard {
    None,
    LocalLlm(LocalLlmDispatchGuard),
    ColabCli(ColabCliDispatchGuard),
    Acp(AcpCliDispatchGuard),
    DirectWire(crate::fabric::SurfaceLeaseGuard),
}

impl PreDispatchGuard {
    fn matches(&self, cfg: &Config, settings: &provider::DirectSettings) -> bool {
        match self {
            Self::None => {
                !matches!(
                    settings.mode,
                    provider::AccessMode::LocalLlm
                        | provider::AccessMode::ColabCli
                        | provider::AccessMode::Acp
                ) && direct_wire_lease_surface(settings.mode).is_none()
            }
            Self::LocalLlm(g) => {
                settings.mode == provider::AccessMode::LocalLlm
                    && g.model_id == settings.model
                    && g.endpoint_key == resolve_local_endpoint_for_gate(cfg, settings)
            }
            Self::ColabCli(g) => {
                if settings.mode != provider::AccessMode::ColabCli {
                    return false;
                }
                let cur_key = resolve_colab_target(cfg, settings)
                    .ok()
                    .flatten()
                    .map(|(base, req)| (base, req.model_id));
                g.target_key == cur_key
            }
            Self::Acp(g) => {
                if settings.mode != provider::AccessMode::Acp {
                    return false;
                }
                let cur_key = settings
                    .acp_agent
                    .clone()
                    .or_else(|| cfg.resolve_acp_cli(settings).and_then(|c| c.agent.clone()));
                g.agent_key == cur_key
            }
            Self::DirectWire(g) => direct_wire_lease_surface(settings.mode) == Some(g.surface()),
        }
    }
}

static COLAB_CLI_DISPATCH_GATE: std::sync::OnceLock<ColabCliDispatchGate> =
    std::sync::OnceLock::new();

fn colab_is_constrained_gpu(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> bool {
    if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
        let matches_endpoint = colab.is_none_or(|c| {
            let mut norm = c.clone();
            norm.normalize();
            crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                .ok()
                .is_some_and(|base| {
                    crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                })
        });
        if matches_endpoint {
            if state.accelerator.is_cpu() || state.parallel_slots <= 1 {
                return true;
            }
            // Any live multi-slot GPU/TPU server (vLLM, SGLang, or multi-slot llama-server)
            // handles concurrent personas natively without client-side heavy-prompt mutexing.
            return false;
        }
    }
    if let Some(cfg) = colab {
        if cfg.accelerator.is_cpu() {
            return true;
        }
        if cfg.engine.is_vllm_or_sglang()
            || (cfg.engine == crate::colab_cli::ColabServingEngine::Auto
                && (cfg.accelerator.is_tpu() || cfg.accelerator.is_gpu()))
        {
            return false;
        }
        return cfg.accelerator.usable_accelerator_memory_gb(cfg.high_mem) < 14.5;
    }
    true
}

fn default_colab_accelerator_permits(
    accelerator: crate::colab_cli::ColabAccelerator,
    high_mem: bool,
) -> usize {
    match accelerator {
        crate::colab_cli::ColabAccelerator::TpuV6e1 => 4,
        crate::colab_cli::ColabAccelerator::TpuV5e1 => 2,
        accel if accel.is_gpu() => {
            let vram_gb = accel.accelerator_memory_gb(high_mem);
            if vram_gb >= 64.0 {
                12
            } else if vram_gb >= 36.0 {
                8
            } else if vram_gb >= 20.0 {
                6
            } else if vram_gb >= 14.5 {
                2
            } else {
                1
            }
        }
        _ => 1,
    }
}

fn effective_colab_permits(
    engine: crate::colab_cli::ColabServingEngine,
    parallel_slots: usize,
) -> usize {
    let slots = parallel_slots.max(1);
    if engine.is_vllm_or_sglang() {
        // Keep 1-slot JAX vLLM-TPU at 1 permit so requests don't pile up behind a single sequence slot.
        if slots <= 1 {
            1
        } else {
            (slots + 2).min(slots * 2).clamp(2, 16)
        }
    } else if engine == crate::colab_cli::ColabServingEngine::LlamaServer {
        // Match active permits strictly to llama-server parallel slots so extra requests
        // never queue inside 2-vCPU Colab T4 burning bridge polls and HTTP timeouts.
        slots.clamp(1, 16)
    } else {
        slots.clamp(1, 16)
    }
}

fn desired_colab_cli_permits(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> usize {
    if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
        let matches_endpoint = colab.is_none_or(|c| {
            let mut norm = c.clone();
            norm.normalize();
            crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                .ok()
                .is_some_and(|base| {
                    crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                })
        });
        if matches_endpoint {
            let base_slots = if state.parallel_slots >= 1 {
                state.parallel_slots as usize
            } else {
                default_colab_accelerator_permits(state.accelerator, state.high_mem)
            };
            return effective_colab_permits(state.engine, base_slots);
        }
    }
    if let Some(cfg) = colab {
        let base_slots = default_colab_accelerator_permits(cfg.accelerator, cfg.high_mem);
        let engine = if cfg.engine == crate::colab_cli::ColabServingEngine::Auto
            && cfg.accelerator.is_tpu()
        {
            crate::colab_cli::ColabServingEngine::VllmTpu
        } else {
            cfg.engine
        };
        return effective_colab_permits(engine, base_slots);
    }
    1
}

impl ColabCliDispatchGate {
    fn global(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> &'static Self {
        COLAB_CLI_DISPATCH_GATE.get_or_init(|| {
            let permits = desired_colab_cli_permits(colab);
            Self {
                heavy_dispatch: tokio::sync::Mutex::new(()),
                semaphore: PrioritySemaphore::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        self.semaphore.sync_permits(desired);
    }
}

fn build_colab_start_request(
    colab_norm: &crate::colab_cli::WorkspaceColabConfig,
    port: u16,
    model_id: &str,
    hf_repo: Option<&str>,
) -> crate::colab_cli::runtime::ColabStartRequest {
    crate::colab_cli::runtime::ColabStartRequest {
        model_id: model_id.to_owned(),
        hf_repo: hf_repo
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        hf_file: colab_norm
            .hf_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        accelerator: colab_norm.accelerator,
        high_mem: colab_norm.high_mem,
        engine: colab_norm.engine,
        auth_mode: colab_norm.auth_mode,
        session_name: colab_norm.effective_session_name().to_owned(),
        colab_binary: colab_norm
            .colab_binary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        port,
        auto_stop_on_exit: colab_norm.auto_stop_on_exit,
        allow_low_tier_fallback: colab_norm.allow_low_tier_fallback,
        allow_fallback_model_reselect: false,
    }
}

#[derive(Clone, Debug)]
struct ColabAcceptedFallback {
    endpoint_base: String,
    session_name: String,
    requested_accelerator: crate::colab_cli::ColabAccelerator,
    requested_model_id: String,
    effective_accelerator: crate::colab_cli::ColabAccelerator,
    effective_high_mem: bool,
    effective_engine: crate::colab_cli::ColabServingEngine,
}

static COLAB_ACCEPTED_FALLBACK: std::sync::OnceLock<
    std::sync::Mutex<Option<ColabAcceptedFallback>>,
> = std::sync::OnceLock::new();

fn colab_accepted_fallback() -> &'static std::sync::Mutex<Option<ColabAcceptedFallback>> {
    COLAB_ACCEPTED_FALLBACK.get_or_init(|| std::sync::Mutex::new(None))
}

pub(crate) fn record_colab_accepted_fallback(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    live: &crate::colab_cli::ManagedColabState,
) {
    let mut guard = colab_accepted_fallback()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let req_high_mem = req.high_mem && req.accelerator.supports_high_mem();
    let differed = live.accelerator != req.accelerator
        || live.high_mem != req_high_mem
        || (req.engine != crate::colab_cli::ColabServingEngine::Auto
            && live.engine != req.engine);
    if differed {
        *guard = Some(ColabAcceptedFallback {
            endpoint_base: endpoint_base.to_owned(),
            session_name: req.session_name.clone(),
            requested_accelerator: req.accelerator,
            requested_model_id: req.model_id.clone(),
            effective_accelerator: live.accelerator,
            effective_high_mem: live.high_mem,
            effective_engine: live.engine,
        });
    } else {
        *guard = None;
    }
}

fn colab_fallback_matches(
    state: &crate::colab_cli::ManagedColabState,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    endpoint_base: &str,
) -> bool {
    let guard = colab_accepted_fallback()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(fb) = guard.as_ref() else {
        return false;
    };
    fb.endpoint_base == endpoint_base
        && fb.session_name == req.session_name
        && fb.requested_accelerator == req.accelerator
        && fb.requested_model_id == req.model_id
        && state.accelerator == fb.effective_accelerator
        && state.high_mem == fb.effective_high_mem
        && state.engine == fb.effective_engine
}

fn colab_state_satisfies_request(
    state: &crate::colab_cli::ManagedColabState,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    endpoint_base: &str,
) -> bool {
    if !req.allow_low_tier_fallback
        && req.accelerator.is_high_end()
        && !state.accelerator.is_high_end()
    {
        return false;
    }
    if crate::colab_cli::managed_state_matches_request(state, req) {
        return true;
    }
    // Accept a fallback runtime when this session explicitly recorded that
    // fallback for the exact requested accelerator/model/session/endpoint, OR
    // when a freshly booted detached fallback VM reports running with matching
    // requested accelerator / fallback metadata (strict accelerator policy
    // still rejects low-tier T4/CPU fallbacks above).
    let live_fallback_matches = req.allow_low_tier_fallback
        && state.status.eq_ignore_ascii_case("running")
        && (state.requested_accelerator == Some(req.accelerator)
            || (state
                .fallback_note
                .as_deref()
                .is_some_and(|note| !note.trim().is_empty())
                && state.endpoint_base.trim_end_matches('/') == endpoint_base.trim_end_matches('/')
                && state.model_id.trim().eq_ignore_ascii_case(req.model_id.trim())));
    let accepted_fallback =
        colab_fallback_matches(state, req, endpoint_base) || live_fallback_matches;
    if accepted_fallback {
        let mut fallback_req = req.clone();
        fallback_req.accelerator = state.accelerator;
        fallback_req.high_mem = state.high_mem;
        if req.engine == crate::colab_cli::ColabServingEngine::Auto
            || req.engine.is_tpu_native()
            || (req.engine.is_vllm_or_sglang()
                && !req.engine.supports_accelerator(state.accelerator))
        {
            fallback_req.engine = state.engine;
        }
        return crate::colab_cli::managed_state_matches_request(state, &fallback_req);
    }
    false
}

fn resolve_colab_target(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> std::result::Result<Option<(String, crate::colab_cli::runtime::ColabStartRequest)>, ColabSetupFailure>
{
    if settings.mode != provider::AccessMode::ColabCli {
        return Ok(None);
    }
    let colab = if !cfg.is_multi_surface() {
        let Some(colab) = &cfg.colab_cli else {
            return Ok(None);
        };
        if cfg.auth_route.is_some()
            || cfg.platform_key_file.is_some()
            || cfg.openrouter_key_file.is_some()
            || cfg.anthropic_key_file.is_some()
            || cfg.gemini_key_file.is_some()
            || cfg.remote_endpoint.is_some()
            || cfg.local_llm.is_some()
            || cfg.acp_cli.is_some()
        {
            return Err(ColabSetupFailure::plain(
                "The saved Google Colab CLI configuration does not match this provider configuration",
            ));
        }
        colab
    } else {
        cfg.validate_route_exclusivity()
            .map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
        let Some(colab) = cfg.resolve_colab_cli(settings) else {
            return Ok(None);
        };
        colab
    };
    let mut colab_norm = colab.clone();
    colab_norm.normalize();
    let base = crate::colab_cli::normalize_colab_endpoint_base(&colab_norm.endpoint_base)
        .map_err(ColabSetupFailure::plain)?;
    let model_id = settings.model.trim();
    if model_id.is_empty() {
        return Ok(None);
    }
    let hf_repo = colab_norm
        .hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let port = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::colab_cli::DEFAULT_COLAB_CLI_PORT);
    let req = build_colab_start_request(&colab_norm, port, model_id, hf_repo);
    Ok(Some((base, req)))
}

async fn colab_cli_needs_start(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Result<bool> {
    let Some((base, req)) = resolve_colab_target(cfg, settings)
        .map_err(|e| failure(e.raw_error))?
    else {
        return Ok(false);
    };
    let probe_cache_key = format!("colab:{base}:{}", req.model_id);
    if endpoint_recently_probed_healthy(&probe_cache_key, ENDPOINT_HEALTH_PROBE_TTL) {
        return Ok(false);
    }
    let status = crate::colab_cli::runtime::probe_colab_server(&base).await;
    let needs = !(status.healthy || status.busy_but_alive)
        || status
            .managed_state
            .as_ref()
            .is_some_and(|s| !colab_state_satisfies_request(s, &req, &base));
    if !needs {
        mark_endpoint_probed_healthy(probe_cache_key);
    }
    Ok(needs)
}

const COLAB_PRE_DISPATCH_BACKOFF_SECONDS: &[i64] = &[5, 15, 30, 60, 120];
const MAX_COLAB_PRE_DISPATCH_RETRIES: u64 = 5;
const COLAB_SETUP_COOLDOWN_TRANSIENT: std::time::Duration = std::time::Duration::from_secs(4);
const COLAB_SETUP_COOLDOWN_DEAD_SESSION: std::time::Duration = std::time::Duration::from_secs(29);
const COLAB_SETUP_COOLDOWN_PERMANENT: std::time::Duration = std::time::Duration::from_secs(4);

#[derive(Clone, Debug)]
struct ColabSetupFailureRecord {
    failed_at: std::time::Instant,
    failed_at_unix: u64,
    cooldown: std::time::Duration,
    endpoint_base: String,
    session_name: String,
    accelerator: crate::colab_cli::ColabAccelerator,
    allow_low_tier_fallback: bool,
    model_id: String,
    raw_error: String,
}

static COLAB_SETUP_FAILURE_BREAKER: std::sync::OnceLock<
    std::sync::Mutex<Option<ColabSetupFailureRecord>>,
> = std::sync::OnceLock::new();

struct ColabSetupFailure {
    raw_error: String,
    cooldown_remaining: std::time::Duration,
}

impl ColabSetupFailure {
    fn plain(msg: impl Into<String>) -> Self {
        Self {
            raw_error: msg.into(),
            cooldown_remaining: std::time::Duration::ZERO,
        }
    }
}

fn colab_setup_breaker() -> &'static std::sync::Mutex<Option<ColabSetupFailureRecord>> {
    COLAB_SETUP_FAILURE_BREAKER.get_or_init(|| std::sync::Mutex::new(None))
}

fn clear_colab_setup_failure() {
    let mut guard = colab_setup_breaker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

fn active_colab_setup_failure(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
) -> Option<(String, std::time::Duration)> {
    let record = {
        let mut guard = colab_setup_breaker()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = guard.as_ref()?;
        if record.failed_at.elapsed() >= record.cooldown {
            *guard = None;
            return None;
        }
        if record.endpoint_base != endpoint_base
            || record.session_name != req.session_name
            || record.accelerator != req.accelerator
            || record.allow_low_tier_fallback != req.allow_low_tier_fallback
            || record.model_id != req.model_id
        {
            // Configuration changed (e.g. switched accelerator from TPU v6e-1 to T4/L4/A100
            // or changed model); clear the stale breaker immediately so recovery proceeds.
            *guard = None;
            return None;
        }
        record.clone()
    };
    // If another process (e.g. Persona Studio UI or CLI) launched a fresh bridge after
    // our failure, clear the breaker immediately so we probe and recover without waiting.
    if let Some(live) = crate::colab_cli::runtime::load_live_colab_state() {
        if live.started_unix > record.failed_at_unix
            && crate::colab_cli::runtime::endpoint_matches_managed(&live, endpoint_base)
            && colab_state_satisfies_request(&live, req, endpoint_base)
        {
            clear_colab_setup_failure();
            return None;
        }
    }
    let elapsed = record.failed_at.elapsed();
    if elapsed >= record.cooldown {
        clear_colab_setup_failure();
        return None;
    }
    Some((
        record.raw_error,
        record.cooldown.saturating_sub(elapsed),
    ))
}

fn record_colab_setup_failure(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    raw_error: &str,
    cooldown: std::time::Duration,
) {
    let failed_at_unix = u64::try_from(now()).unwrap_or(0);
    let mut guard = colab_setup_breaker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(ColabSetupFailureRecord {
        failed_at: std::time::Instant::now(),
        failed_at_unix,
        cooldown,
        endpoint_base: endpoint_base.to_owned(),
        session_name: req.session_name.clone(),
        accelerator: req.accelerator,
        allow_low_tier_fallback: req.allow_low_tier_fallback,
        model_id: req.model_id.clone(),
        raw_error: raw_error.to_owned(),
    });
}

fn emit_colab_cooldown_event(
    actor: &str,
    invocation: Option<&str>,
    remaining: std::time::Duration,
) {
    let secs = remaining.as_secs().max(1);
    let mut payload = json!({
        "event": "colab_cli_setup",
        "actor": actor,
        "stage": "cooldown",
        "message": format!(
            "Skipping Colab setup during {secs}s failure cooldown after recent setup error"
        ),
        "pct": Value::Null,
        "cooldown_remaining_secs": secs,
    });
    if let Some(inv) = invocation {
        payload["invocation"] = json!(inv);
    }
    emit_runner_jsonl(payload);
}

fn is_colab_setup_cancelled(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("control stopped before provider dispatch")
        || lower.starts_with("cancelled ")
        || lower.starts_with("canceled ")
        || lower.contains("cancelled trying to ")
        || lower.contains("cancelled waiting for colab")
        || lower.contains("cancelled starting ")
        || lower.contains("cancelled verifying ")
}

fn is_colab_heavy_timeout_or_dead_session(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("timed out after ")
        || lower.contains("colab session unavailable")
        || lower.contains("appears to be lost")
        || lower.contains("is no longer active")
        || lower.contains("no active sessions found")
        || (lower.contains("session")
            && lower.contains("not found")
            && !lower.contains("command not found"))
}

fn is_transient_colab_setup_error(msg: &str) -> bool {
    if is_colab_setup_cancelled(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    let primary_lower = find_log_tail_split(msg)
        .map_or(msg, |(head, _)| head)
        .to_ascii_lowercase();
    // Fail-closed on permanent configuration, auth, quota, invalid-model, and missing-CLI errors.
    let is_alloc_timeout =
        lower.contains("timed out after ") && lower.contains("waiting for google colab to allocate");
    let permanent_anywhere = lower.contains("does not match this provider configuration")
        || lower.contains("cannot be auto-started")
        || lower.contains("invalid google colab cli loopback endpoint")
        || lower.contains("invalid session name")
        || lower.contains("invalid colab session name")
        || lower.contains("colab session name cannot be empty")
        || lower.contains("google colab cli ('colab') was not found")
        || lower.contains("google colab cli (`colab`) not found")
        || lower.contains("could not locate python interpreter")
        || lower.contains("colab cli is missing")
        || lower.contains("missing `colab_cli`")
        || lower.contains("modulenotfounderror")
        || lower.contains("not signed in to google colab")
        || lower.contains("authentication/authorization failed")
        || lower.contains("authentication check failed")
        || lower.contains("authorization was denied")
        || lower.contains("missing required scopes")
        || lower.contains("keyring is locked")
        || lower.contains("no os keyring available")
        || lower.contains("nokeyringerror")
        || lower.contains("no valid default credentials")
        || lower.contains("no valid google application default credentials")
        || lower.contains("defaultcredentialserror")
        || lower.contains("to authorize colab-cli")
        || lower.contains("enter the authorization code")
        || lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("reauthentication is needed")
        || lower.contains("token has been expired or revoked")
        || lower.contains("google colab rejected the request")
        || lower.contains("backend rejected accelerator")
        || lower.contains("requires colab pro")
        || lower.contains("compute units exhausted")
        || lower.contains("compute_units_exhausted")
        || lower.contains("out of compute units")
        || lower.contains("insufficient compute units")
        || lower.contains("zero compute units")
        || lower.contains("0 compute units")
        || lower.contains("0.00 cu")
        || lower.contains("no compute units remaining")
        || lower.contains("compute unit balance is 0")
        || lower.contains("insufficient credits")
        || lower.contains("insufficient_quota")
        || lower.contains("does not support google colab")
        || lower.contains("no curated gguf model fits")
        || lower.contains("requires a hugging face repository")
        || lower.contains("invalid hugging face")
        || lower.contains("invalid hf ")
        || lower.contains("invalid model")
        || lower.contains("model not found")
        || lower.contains("repository not found")
        || lower.contains("gated repo")
        || lower.contains("gated model")
        || lower.contains("requires hf_token")
        || lower.contains("no gguf files")
        || lower.contains("does not support fp8")
        || (lower.contains("fp8") && lower.contains("not supported"))
        || lower.contains("refusing unsafe file")
        || lower.contains("refusing to write")
        || lower.contains("exceeds maximum size")
        || lower.contains("semaphore closed")
        || lower.contains("semaphore init failed")
        || lower.contains("http 412")
        || lower.contains("toomanyassignments")
        || lower.contains("too many active sessions")
        || (!is_alloc_timeout
            && (lower.contains("terms of service") || lower.contains("terms and conditions")));
    let permanent_primary = primary_lower.contains("401 unauthorized")
        || primary_lower.contains("401 client error")
        || primary_lower.contains("http 401")
        || primary_lower.contains("403 forbidden")
        || primary_lower.contains("403 client error")
        || primary_lower.contains("http 403")
        || primary_lower.contains("404 client error")
        || primary_lower.contains("permission_denied")
        || primary_lower.contains("rejected generated api key")
        || primary_lower.contains("cuda out of memory")
        || primary_lower.contains("out of memory");
    if permanent_anywhere || permanent_primary {
        return false;
    }

    // Transient Colab bridge, gateway 5xx/429/408, WebSocket/session loss, timeout, and network errors.
    lower.contains("/health returned http 502")
        || lower.contains("/health returned http 503")
        || lower.contains("/health returned http 504")
        || lower.contains("/health returned http 500")
        || lower.contains("/health returned http 429")
        || lower.contains("/health returned http 408")
        || lower.contains("/health probe failed")
        || lower.contains("timed out waiting for an available colab kernel slot")
        || lower.contains("timed out waiting for colab loopback bridge")
        || lower.contains("failed launching colab loopback bridge")
        || lower.contains("colab loopback bridge")
        || lower.contains("exited prematurely")
        || lower.contains("exited during readiness check")
        || lower.contains("connection was lost")
        || lower.contains("connection reset")
        || lower.contains("reset by peer")
        || lower.contains("connection refused")
        || lower.contains("connection aborted")
        || lower.contains("connection closed")
        || lower.contains("server disconnected")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("remotedisconnected")
        || lower.contains("remote inference server unreachable")
        || lower.contains("proxy_error")
        || lower.contains("kernel died")
        || lower.contains("kernel restarted")
        || lower.contains("kernel busy")
        || lower.contains("channel closed")
        || (lower.contains("websocket")
            && (lower.contains("closed")
                || lower.contains("lost")
                || lower.contains("error")
                || lower.contains("timed out")
                || lower.contains("failed")
                || lower.contains("disconnected")))
        || lower.contains("http 502")
        || lower.contains("status 502")
        || lower.contains("502 bad gateway")
        || lower.contains("bad gateway")
        || lower.contains("http 503")
        || lower.contains("status 503")
        || lower.contains("503 service unavailable")
        || lower.contains("service unavailable")
        || lower.contains("temporarily unavailable")
        || lower.contains("http 504")
        || lower.contains("status 504")
        || lower.contains("504 gateway timeout")
        || lower.contains("gateway timeout")
        || lower.contains("http 500")
        || lower.contains("status 500")
        || lower.contains("internal server error")
        || lower.contains("http 429")
        || lower.contains("rate limited")
        || lower.contains("too many requests")
        || lower.contains("http 408")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("readtimeout")
        || lower.contains("connecttimeout")
        || lower.contains("network/dns/tls error")
        || lower.contains("connectionerror")
        || lower.contains("proxyerror")
        || lower.contains("nameresolutionerror")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("colab session unavailable")
        || lower.contains("assignment not found")
        || lower.contains("appears to be lost")
        || lower.contains("is no longer active")
        || lower.contains("no active sessions found")
}

fn extract_colab_http_status(msg: &str) -> Option<u16> {
    let lower = msg.to_ascii_lowercase();
    for code in [502u16, 503, 504, 500, 429, 408] {
        if lower.contains(&format!("http {code}"))
            || lower.contains(&format!("status {code}"))
            || lower.contains(&format!(" {code} "))
        {
            return Some(code);
        }
    }
    if lower.contains("bad gateway") {
        Some(502)
    } else if lower.contains("service unavailable") {
        Some(503)
    } else if lower.contains("gateway timeout") {
        Some(504)
    } else {
        None
    }
}

enum ColabRecoveryOutcome {
    Scheduled,
    Exhausted,
    NotEligible,
}

async fn schedule_colab_pre_dispatch_recovery_async(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: Option<&str>,
    raw_error: &str,
    cooldown_remaining: std::time::Duration,
    probe: bool,
) -> Result<(ColabRecoveryOutcome, String)> {
    let clean_error = {
        let raw = raw_error.to_owned();
        store
            .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
            .await?
    };
    if probe || !is_transient_colab_setup_error(raw_error) {
        return Ok((ColabRecoveryOutcome::NotEligible, clean_error));
    }
    let http_status = extract_colab_http_status(raw_error);
    let min_cooldown_wait = if cooldown_remaining.is_zero() {
        0_i64
    } else {
        i64::try_from(cooldown_remaining.as_millis().saturating_add(999) / 1000)
            .unwrap_or(60)
            .saturating_add(1)
    };
    let work_owned = work.to_owned();
    let actor_owned = actor.to_owned();
    let call_owned = call_id.map(str::to_owned);
    let clean_for_tx = clean_error.clone();
    let scheduled_meta = store
        .retry_busy_tx(move |db| {
            if crate::process_control::signal().is_some()
                || store::stopped(db, &work_owned, &actor_owned)?.is_some()
            {
                return Ok(None);
            }
            let (latest_inv_rowid, cutoff_rowid): (i64, i64) = if let Some(cid) = call_owned.as_deref() {
                let untouched: bool = db.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM invocations
                        WHERE id=?1 AND work=?2 AND actor=?3 AND state='prepared' AND response IS NULL
                     )
                     AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1)
                     AND NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)",
                    params![cid, &work_owned, &actor_owned],
                    |row| row.get(0),
                )?;
                if !untouched {
                    return Ok(None);
                }
                let cur_rowid: i64 = db.query_row(
                    "SELECT COALESCE((SELECT rowid FROM invocations WHERE id=?1), 0)",
                    [cid],
                    |r| r.get(0),
                )?;
                let prev_actor_rowid: i64 = db.query_row(
                    "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                     WHERE actor=?1
                       AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                       AND state NOT GLOB 'probe_*'
                       AND state NOT IN ('abandoned_preparation', 'canceled_response')
                       AND rowid < ?2",
                    params![&actor_owned, cur_rowid],
                    |r| r.get(0),
                )?;
                (cur_rowid, prev_actor_rowid)
            } else {
                let has_inflight: bool = db.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM invocations
                        WHERE actor=?1 AND state IN ('prepared','dispatched','responded')
                     )",
                    [&actor_owned],
                    |r| r.get(0),
                )?;
                if has_inflight {
                    return Ok(None);
                }
                let latest: i64 = db.query_row(
                    "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                     WHERE actor=?1
                       AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                       AND state NOT GLOB 'probe_*'
                       AND state NOT IN ('abandoned_preparation', 'canceled_response')",
                    [&actor_owned],
                    |r| r.get(0),
                )?;
                (latest, latest)
            };

            // Determine prior consecutive & pre-dispatch failure counts from either a
            // standalone pre-prepare event or the previous non-abandoned invocation.
            let (prev_consecutive, prev_pre_dispatch) = {
                let standalone: Option<(i64, String, String)> = db
                    .query_row(
                        "SELECT seq, work, digest FROM events
                         WHERE actor='runtime' AND target=?1
                           AND kind='inference_recovery_scheduled' AND invocation IS NULL
                         ORDER BY seq DESC LIMIT 1",
                        [&actor_owned],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let standalone_counts = match standalone {
                    Some((seq, prev_work, digest)) => {
                        let val: Value = store::object(db, &digest)?;
                        let anchored = val["after_invocation_rowid"].as_i64().unwrap_or(-1);
                        if anchored >= cutoff_rowid {
                            let reset_prev =
                                recovery::operator_reset_seq(db, &prev_work, &actor_owned)?;
                            let reset_cur = if prev_work == work_owned {
                                reset_prev
                            } else {
                                recovery::operator_reset_seq(db, &work_owned, &actor_owned)?
                            };
                            if seq > reset_prev.max(reset_cur) {
                                Some((
                                    val["consecutive_failures"].as_u64().unwrap_or(0),
                                    val["pre_dispatch_failures"].as_u64().unwrap_or(0),
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                if let Some(counts) = standalone_counts {
                    counts
                } else {
                    let prev_inv: Option<(String, String)> =
                        if let Some(cid) = call_owned.as_deref() {
                            db.query_row(
                                "SELECT id, work FROM invocations
                                 WHERE actor=?1
                                   AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                                   AND state NOT GLOB 'probe_*'
                                   AND state NOT IN ('abandoned_preparation', 'canceled_response')
                                   AND rowid < (SELECT rowid FROM invocations WHERE id=?2)
                                 ORDER BY rowid DESC LIMIT 1",
                                params![&actor_owned, cid],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?
                        } else {
                            db.query_row(
                                "SELECT id, work FROM invocations
                                 WHERE actor=?1
                                   AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                                   AND state NOT GLOB 'probe_*'
                                   AND state NOT IN ('abandoned_preparation', 'canceled_response')
                                 ORDER BY rowid DESC LIMIT 1",
                                [&actor_owned],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?
                        };
                    match prev_inv {
                        Some((prev_id, prev_work)) => {
                            let previous_recovery: Option<(i64, Value)> = db
                                .query_row(
                                    "SELECT seq, digest FROM events
                                     WHERE invocation=?1 AND kind='inference_recovery_scheduled'
                                     ORDER BY seq DESC LIMIT 1",
                                    [&prev_id],
                                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                                )
                                .optional()?
                                .map(|(seq, digest)| {
                                    Ok::<_, super::Error>((seq, store::object::<Value>(db, &digest)?))
                                })
                                .transpose()?;
                            match previous_recovery {
                                Some((seq, value)) => {
                                    let reset_prev = recovery::operator_reset_seq(
                                        db,
                                        &prev_work,
                                        &actor_owned,
                                    )?;
                                    let reset_cur = if prev_work == work_owned {
                                        reset_prev
                                    } else {
                                        recovery::operator_reset_seq(
                                            db,
                                            &work_owned,
                                            &actor_owned,
                                        )?
                                    };
                                    if seq > reset_prev.max(reset_cur) {
                                        (
                                            value["consecutive_failures"].as_u64().unwrap_or(0),
                                            value["pre_dispatch_failures"].as_u64().unwrap_or(0),
                                        )
                                    } else {
                                        (0, 0)
                                    }
                                }
                                None => (0, 0),
                            }
                        }
                        None => (0, 0),
                    }
                }
            };

            let pre_dispatch_failures = prev_pre_dispatch.saturating_add(1);
            if pre_dispatch_failures > MAX_COLAB_PRE_DISPATCH_RETRIES {
                return Ok(Some(Err(ColabRecoveryOutcome::Exhausted)));
            }
            let consecutive_failures = prev_consecutive.saturating_add(1);
            let idx = usize::try_from(consecutive_failures - 1)
                .unwrap_or(COLAB_PRE_DISPATCH_BACKOFF_SECONDS.len() - 1)
                .min(COLAB_PRE_DISPATCH_BACKOFF_SECONDS.len() - 1);
            let base_delay = COLAB_PRE_DISPATCH_BACKOFF_SECONDS[idx].max(min_cooldown_wait);
            let seed_id = call_owned.as_deref().unwrap_or("pre_prepare");
            let delay_seconds = super::recovery::apply_deterministic_jitter(
                base_delay,
                &actor_owned,
                seed_id,
                consecutive_failures,
            );
            let current_unix = now();
            let not_before_unix = current_unix
                .checked_add(delay_seconds)
                .ok_or_else(|| failure("inference recovery time overflow"))?;

            let receipt = store::put(
                db,
                &json!({
                    "error": clean_for_tx,
                    "dispatch_observation": "Colab bridge setup failed before provider dispatch; fresh inference scheduled after backoff",
                    "http_status": http_status,
                }),
            )?;
            if let Some(cid) = call_owned.as_deref() {
                let changed = db.execute(
                    "UPDATE invocations SET state='provider_failed', receipt=?2, updated=?3
                     WHERE id=?1 AND state='prepared'",
                    params![cid, receipt, current_unix],
                )?;
                if changed != 1 {
                    return Ok(None);
                }
            }
            let mut recovery_body = json!({
                "failed_invocation": call_owned,
                "failed_receipt": format!("object:{receipt}"),
                "cause": "colab_bridge_setup",
                "http_status": http_status,
                "consecutive_failures": consecutive_failures,
                "pre_dispatch_failures": pre_dispatch_failures,
                "max_pre_dispatch_retries": MAX_COLAB_PRE_DISPATCH_RETRIES,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
                "fresh_inference": true,
                "prior_response_adopted": false,
                "external_operations_replayed": false,
                "remote_stop_confirmed": true,
                "remote_effects_and_charges_may_remain": false,
                "meaning": "A transient Google Colab bridge or runtime setup failure occurred before provider dispatch and adopted no state or operations. Fresh inference may be scheduled after this time using current state and selected context. All controls, explicit stops and current authority still apply."
            });
            if call_owned.is_none() {
                recovery_body["after_invocation_rowid"] = json!(latest_inv_rowid);
            }
            store::event(
                db,
                &work_owned,
                "runtime",
                &actor_owned,
                "inference_recovery_scheduled",
                &recovery_body,
                call_owned.as_deref(),
            )?;
            store::event(
                db,
                &work_owned,
                "runtime",
                &actor_owned,
                "provider_failure",
                &json!({
                    "invocation": call_owned,
                    "error": clean_for_tx,
                    "receipt": format!("object:{receipt}"),
                    "automatic_retry": true,
                    "fresh_inference_scheduled": true,
                    "stage": "colab_pre_dispatch",
                }),
                call_owned.as_deref(),
            )?;
            Ok(Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))))
        })
        .await?;

    match scheduled_meta {
        None => Ok((ColabRecoveryOutcome::NotEligible, clean_error)),
        Some(Err(outcome)) => Ok((outcome, clean_error)),
        Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))) => {
            let mut payload = json!({
                "event": "colab_cli_setup",
                "actor": actor,
                "stage": "retry_scheduled",
                "message": format!(
                    "Transient Colab setup failure (attempt {pre_dispatch_failures}/{MAX_COLAB_PRE_DISPATCH_RETRIES}); retrying in {delay_seconds}s: {clean_error}"
                ),
                "pct": Value::Null,
                "attempt": pre_dispatch_failures,
                "max_attempts": MAX_COLAB_PRE_DISPATCH_RETRIES,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
            });
            if let Some(cid) = call_id {
                payload["invocation"] = json!(cid);
            }
            emit_runner_jsonl(payload);
            Ok((ColabRecoveryOutcome::Scheduled, clean_error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn schedule_direct_wire_pre_dispatch_deferral_async(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: Option<&str>,
    surface: crate::fabric::PoolSurfaceKind,
    retry_at_unix: u64,
    reason: &str,
    probe: bool,
) -> Result<bool> {
    if probe {
        return Ok(false);
    }
    let clean_reason = {
        let raw = reason.to_owned();
        store
            .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
            .await?
    };
    let work_owned = work.to_owned();
    let actor_owned = actor.to_owned();
    let call_owned = call_id.map(str::to_owned);
    let clean_for_tx = clean_reason.clone();
    let scheduled_meta = store
        .retry_busy_tx(move |db| {
            if crate::process_control::signal().is_some()
                || store::stopped(db, &work_owned, &actor_owned)?.is_some()
            {
                return Ok(None);
            }
            let (latest_inv_rowid, cutoff_rowid): (i64, i64) =
                if let Some(cid) = call_owned.as_deref() {
                    let untouched: bool = db.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM invocations
                            WHERE id=?1 AND work=?2 AND actor=?3 AND state='prepared' AND response IS NULL
                         )
                         AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1)
                         AND NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)",
                        params![cid, &work_owned, &actor_owned],
                        |row| row.get(0),
                    )?;
                    if !untouched {
                        return Ok(None);
                    }
                    let cur_rowid: i64 = db.query_row(
                        "SELECT COALESCE((SELECT rowid FROM invocations WHERE id=?1), 0)",
                        [cid],
                        |r| r.get(0),
                    )?;
                    let prev_actor_rowid: i64 = db.query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                         WHERE actor=?1
                           AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                           AND state NOT GLOB 'probe_*'
                           AND state NOT IN ('abandoned_preparation', 'canceled_response')
                           AND rowid < ?2",
                        params![&actor_owned, cur_rowid],
                        |r| r.get(0),
                    )?;
                    (cur_rowid, prev_actor_rowid)
                } else {
                    let has_inflight: bool = db.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM invocations
                            WHERE actor=?1 AND state IN ('prepared','dispatched','responded')
                         )",
                        [&actor_owned],
                        |row| row.get(0),
                    )?;
                    if has_inflight {
                        return Ok(None);
                    }
                    let latest: i64 = db.query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                         WHERE actor=?1
                           AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                           AND state NOT GLOB 'probe_*'
                           AND state NOT IN ('abandoned_preparation', 'canceled_response')",
                        [&actor_owned],
                        |r| r.get(0),
                    )?;
                    (latest, latest)
                };

            let (prev_consecutive, prev_deferrals) = if let Some((_, _, val)) =
                recovery::latest_standalone_pre_prepare_recovery(
                    db,
                    Some(&work_owned),
                    &actor_owned,
                    cutoff_rowid,
                )? {
                (
                    val["consecutive_failures"].as_u64().unwrap_or(0),
                    val["pre_dispatch_deferrals"].as_u64().unwrap_or(0),
                )
            } else {
                let prev_inv: Option<(String, String)> = if let Some(cid) = call_owned.as_deref() {
                    db.query_row(
                        "SELECT id, work FROM invocations
                         WHERE actor=?1
                           AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                           AND state NOT GLOB 'probe_*'
                           AND state NOT IN ('abandoned_preparation', 'canceled_response')
                           AND rowid < (SELECT rowid FROM invocations WHERE id=?2)
                         ORDER BY rowid DESC LIMIT 1",
                        params![&actor_owned, cid],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                } else {
                    db.query_row(
                        "SELECT id, work FROM invocations
                         WHERE actor=?1
                           AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                           AND state NOT GLOB 'probe_*'
                           AND state NOT IN ('abandoned_preparation', 'canceled_response')
                         ORDER BY rowid DESC LIMIT 1",
                        [&actor_owned],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                };
                match prev_inv {
                    Some((prev_id, prev_work)) => {
                        let prev_rec: Option<(i64, Value)> = db
                            .query_row(
                                "SELECT seq, digest FROM events
                                 WHERE invocation=?1 AND kind='inference_recovery_scheduled'
                                 ORDER BY seq DESC LIMIT 1",
                                [&prev_id],
                                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                            )
                            .optional()?
                            .map(|(seq, digest)| {
                                Ok::<_, super::Error>((seq, store::object::<Value>(db, &digest)?))
                            })
                            .transpose()?;
                        match prev_rec {
                            Some((seq, value)) => {
                                let reset_prev = recovery::operator_reset_seq(
                                    db,
                                    &prev_work,
                                    &actor_owned,
                                )?;
                                let reset_cur = if prev_work == work_owned {
                                    reset_prev
                                } else {
                                    recovery::operator_reset_seq(db, &work_owned, &actor_owned)?
                                };
                                if seq > reset_prev.max(reset_cur) {
                                    (value["consecutive_failures"].as_u64().unwrap_or(0), 0)
                                } else {
                                    (0, 0)
                                }
                            }
                            None => (0, 0),
                        }
                    }
                    None => (0, 0),
                }
            };

            let deferral_count = prev_deferrals.saturating_add(1);
            let current_unix = now();
            let target_unix =
                i64::try_from(retry_at_unix).unwrap_or_else(|_| current_unix.saturating_add(60));
            let base_wait = target_unix.saturating_sub(current_unix).clamp(1, 86_400);
            let max_stagger = if base_wait < 30 { 15 } else { 30 };
            let seed_id = call_owned.as_deref().unwrap_or("direct_wire_pre_prepare");
            let stagger = recovery::deterministic_persona_stagger_secs(
                &actor_owned,
                seed_id,
                deferral_count,
                max_stagger,
            );
            let delay_seconds = base_wait.saturating_add(stagger);
            let not_before_unix = current_unix
                .checked_add(delay_seconds)
                .ok_or_else(|| failure("inference recovery time overflow"))?;

            let receipt = store::put(
                db,
                &json!({
                    "error": clean_for_tx,
                    "dispatch_observation": "DirectWire provider surface is cooling down or locally velocity-paced before provider dispatch; fresh inference deferred until retry window",
                    "surface": surface.surface_slug(),
                    "retry_at_unix": retry_at_unix,
                }),
            )?;
            if let Some(cid) = call_owned.as_deref() {
                let changed = db.execute(
                    "UPDATE invocations SET state='provider_failed', receipt=?2, updated=?3
                     WHERE id=?1 AND state='prepared'",
                    params![cid, receipt, current_unix],
                )?;
                if changed != 1 {
                    return Ok(None);
                }
            }
            let mut recovery_body = json!({
                "failed_invocation": call_owned,
                "failed_receipt": format!("object:{receipt}"),
                "cause": "direct_wire_surface_cooldown",
                "surface": surface.surface_slug(),
                "earliest_retry_unix": target_unix,
                "stagger_seconds": stagger,
                "consecutive_failures": prev_consecutive,
                "pre_dispatch_deferrals": deferral_count,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
                "fresh_inference": true,
                "prior_response_adopted": false,
                "external_operations_replayed": false,
                "remote_stop_confirmed": true,
                "remote_effects_and_charges_may_remain": false,
                "meaning": "The provider surface is cooling down or locally velocity-paced before provider dispatch and adopted no state or operations. Fresh inference is deferred until the surface retry window with bounded persona stagger. All controls, explicit stops and current authority still apply."
            });
            if call_owned.is_none() {
                recovery_body["after_invocation_rowid"] = json!(latest_inv_rowid);
            }
            store::event(
                db,
                &work_owned,
                "runtime",
                &actor_owned,
                "inference_recovery_scheduled",
                &recovery_body,
                call_owned.as_deref(),
            )?;
            Ok(Some((
                target_unix,
                stagger,
                delay_seconds,
                not_before_unix,
            )))
        })
        .await?;

    match scheduled_meta {
        None => Ok(false),
        Some((target_unix, stagger, delay_seconds, not_before_unix)) => {
            if call_id.is_none() {
                emit_runner_jsonl(json!({
                    "event": "inference_recovery_scheduled",
                    "work": work,
                    "actor": actor,
                    "invocation": Value::Null,
                    "cause": "direct_wire_surface_cooldown",
                    "surface": surface.surface_slug(),
                    "earliest_retry_unix": target_unix,
                    "stagger_seconds": stagger,
                    "delay_seconds": delay_seconds,
                    "not_before_unix": not_before_unix,
                    "reason": clean_reason,
                }));
            }
            Ok(true)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_colab_cli_guard_base(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    urgency_tier: u8,
    wave: u64,
    completed_turns: u64,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> std::result::Result<ColabCliDispatchGuard, ColabSetupFailure> {
    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(ColabSetupFailure::plain(
            "control stopped before provider dispatch",
        ));
    }
    let colab_target = resolve_colab_target(cfg, settings)?;
    let target_key = colab_target
        .as_ref()
        .map(|(b, r)| (b.clone(), r.model_id.clone()));
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }
    let colab_cfg = cfg.resolve_colab_cli(settings).cloned();
    let gate = tokio::task::spawn_blocking(move || {
        let gate = ColabCliDispatchGate::global(colab_cfg.as_ref());
        gate.sync_permits(desired_colab_cli_permits(colab_cfg.as_ref()));
        gate
    })
    .await
    .map_err(|e| {
        ColabSetupFailure::plain(format!("Google Colab CLI semaphore init failed: {e}"))
    })?;

    // Strict lock ordering: semaphore -> startup -> lifecycle -> heavy_dispatch.
    let acquire = gate
        .semaphore
        .acquire_fair(urgency_tier, wave, completed_turns, Some(actor));
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => break p,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain(
                        "control stopped before provider dispatch",
                    ));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !needs_start {
        clear_colab_setup_failure();
        return Ok(ColabCliDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            target_key,
        });
    }

    // Serialize cold-start/recovery behind `startup` so concurrent personas
    // never queue on `lifecycle.write()` and serialize 60-150s inference turns
    // behind a downgraded write guard.
    drop(read_guard);
    let startup_fut = gate.startup.lock();
    tokio::pin!(startup_fut);
    let startup_guard = loop {
        tokio::select! {
            g = &mut startup_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let still_needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain(
                        "control stopped before provider dispatch",
                    ));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !still_needs_start {
        clear_colab_setup_failure();
        let read_guard = gate.lifecycle.read().await;
        drop(startup_guard);
        return Ok(ColabCliDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            target_key,
        });
    }

    // Drain all in-flight Colab streams via the exclusive lifecycle lock before
    // starting or switching the remote Colab runtime/bridge so concurrent personas
    // are never killed mid-stream (singleflight recovery gate).
    let write_fut = gate.lifecycle.write();
    tokio::pin!(write_fut);
    let write_guard = loop {
        tokio::select! {
            g = &mut write_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("colab:");
    ensure_colab_cli_ready(
        root,
        work,
        actor,
        invocation,
        cfg,
        settings,
        cancel_policy,
        shutdown_rx.clone(),
    )
    .await?;
    clear_colab_setup_failure();

    let colab_cfg_after = cfg.resolve_colab_cli(settings).cloned();
    let _ = tokio::task::spawn_blocking(move || {
        gate.sync_permits(desired_colab_cli_permits(colab_cfg_after.as_ref()));
    })
    .await;

    // Drop write_guard and acquire read_guard while still holding startup_guard
    // so no other writer can queue on lifecycle, then release startup_guard.
    drop(write_guard);
    let read_guard = gate.lifecycle.read().await;
    drop(startup_guard);

    Ok(ColabCliDispatchGuard {
        heavy: None,
        _lifecycle: read_guard,
        _permit: permit,
        target_key,
    })
}

#[allow(clippy::too_many_arguments)]
async fn attach_colab_cli_heavy_guard(
    guard: &mut ColabCliDispatchGuard,
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
) -> std::result::Result<(), ColabSetupFailure> {
    if guard.heavy.is_some() || prompt_bytes < CONSTRAINED_GPU_HEAVY_PROMPT_BYTES {
        return Ok(());
    }
    let colab_target = resolve_colab_target(cfg, settings)?;
    let colab_cfg = cfg.resolve_colab_cli(settings).cloned();
    let (gate, needs_heavy) = tokio::task::spawn_blocking(move || {
        let gate = ColabCliDispatchGate::global(colab_cfg.as_ref());
        (gate, colab_is_constrained_gpu(colab_cfg.as_ref()))
    })
    .await
    .map_err(|e| {
        ColabSetupFailure::plain(format!("Google Colab CLI heavy gate init failed: {e}"))
    })?;
    if !needs_heavy {
        return Ok(());
    }
    // On constrained single-GPU backends (e.g. T4 16GB), serialize heavy prompts
    // (>= 64 KiB / ~16K+ tokens) during initial prefill so multiple 30K-token
    // prefills never collide and trigger bridge/proxy 502s.
    let heavy_fut = gate.heavy_dispatch.lock();
    tokio::pin!(heavy_fut);
    let heavy_guard = loop {
        tokio::select! {
            g = &mut heavy_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }
    guard.heavy = Some(heavy_guard);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_colab_cli_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> std::result::Result<(), ColabSetupFailure> {
    let Some((base, req)) = resolve_colab_target(cfg, settings)? else {
        return Ok(());
    };
    let parsed_base = url::Url::parse(&base).map_err(|_| {
        ColabSetupFailure::plain(format!(
            "Invalid Google Colab CLI loopback endpoint '{base}'. Use http://127.0.0.1:<port>/v1."
        ))
    })?;
    let port = parsed_base
        .port_or_known_default()
        .unwrap_or(crate::colab_cli::DEFAULT_COLAB_CLI_PORT);
    let host_is_ipv4_loopback = parsed_base.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("127.0.0.1") || h.eq_ignore_ascii_case("localhost")
    });
    if !host_is_ipv4_loopback || parsed_base.scheme() != "http" {
        return Err(ColabSetupFailure::plain(format!(
            "Managed Google Colab CLI bridge only binds to IPv4 loopback (http://127.0.0.1:<port>/v1); endpoint '{base}' cannot be auto-started. Configure http://127.0.0.1:{port}/v1 instead."
        )));
    }
    if let Some((cached_error, remaining)) = active_colab_setup_failure(&base, &req) {
        emit_colab_cooldown_event(actor, invocation, remaining);
        return Err(ColabSetupFailure {
            raw_error: cached_error,
            cooldown_remaining: remaining,
        });
    }
    let status = {
        let probe_fut = crate::colab_cli::runtime::probe_colab_server(&base);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                s = &mut probe_fut => break s,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    let needs_start = !status.healthy
        || status
            .managed_state
            .as_ref()
            .is_some_and(|s| !colab_state_satisfies_request(s, &req, &base));
    if !needs_start {
        if let Some(live) = status.managed_state.as_ref() {
            record_colab_accepted_fallback(&base, &req, live);
        }
        clear_colab_setup_failure();
        return Ok(());
    }
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut done_guard = CancelBridgeGuard::new(done.clone(), cancel.clone());
    let cancel_watch = cancel.clone();
    let done_watch = done.clone();
    let watch_root = root.to_owned();
    let watch_work = work.to_owned();
    let watch_actor = actor.to_owned();
    let watch_pre_prepare = matches!(cancel_policy, DispatchWaitCancel::PrePrepare { .. });
    let watch_session = match cancel_policy {
        DispatchWaitCancel::PrePrepare { session } => session.map(str::to_owned),
        DispatchWaitCancel::StoppedOnly => None,
    };
    let watch_shutdown = shutdown_rx;
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_shutdown.as_ref().is_some_and(|rx| *rx.borrow())
                || watch_store.as_ref().is_some_and(|s| {
                    control_observation(s, &watch_work, &watch_actor).is_some()
                        || (watch_pre_prepare
                            && (admission_paused(&s.db).unwrap_or(false)
                                || super::live::finish_requested(&s.db, watch_session.as_deref())
                                    .unwrap_or(false)))
                })
            {
                cancel_watch.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    let setup_actor = actor.to_owned();
    let setup_invocation = invocation.map(str::to_owned);
    let setup_started = std::time::Instant::now();
    let result = crate::colab_cli::runtime::ensure_colab_running(
        &req,
        move |p| {
            let mut payload = json!({
                "event": "colab_cli_setup",
                "actor": setup_actor,
                "stage": p.stage,
                "message": sanitize_user_facing_error(&p.message),
                "pct": round_pct_2dp(p.pct),
            });
            if let Some(inv) = setup_invocation.as_deref() {
                payload["invocation"] = json!(inv);
            }
            emit_runner_jsonl(payload);
        },
        cancel.clone(),
    )
    .await;
    done_guard.disarm();
    let _ = watcher.await;
    match result {
        Ok(live_state) => {
            clear_colab_setup_failure();
            record_colab_accepted_fallback(&base, &req, &live_state);
            if live_state.accelerator != req.accelerator {
                let mut payload = json!({
                    "event": "colab_cli_setup",
                    "actor": actor,
                    "stage": "fallback_active",
                    "message": format!(
                        "Colab runtime recovered on fallback accelerator {} (requested {})",
                        live_state.accelerator.short_label(live_state.high_mem),
                        req.accelerator.short_label(req.high_mem),
                    ),
                    "pct": round_pct_2dp(Some(1.0)),
                });
                if let Some(inv) = invocation {
                    payload["invocation"] = json!(inv);
                }
                emit_runner_jsonl(payload);
            }
            Ok(())
        }
        Err(raw_error) => {
            let cancelled = cancel.load(std::sync::atomic::Ordering::Acquire)
                || is_colab_setup_cancelled(&raw_error);
            if cancelled {
                let cancel_msg = if is_colab_setup_cancelled(&raw_error) {
                    raw_error
                } else {
                    format!("cancelled waiting for colab: {raw_error}")
                };
                return Err(ColabSetupFailure {
                    raw_error: cancel_msg,
                    cooldown_remaining: std::time::Duration::ZERO,
                });
            }
            let cooldown = if is_colab_heavy_timeout_or_dead_session(&raw_error)
                || setup_started.elapsed() >= std::time::Duration::from_secs(120)
            {
                COLAB_SETUP_COOLDOWN_DEAD_SESSION
            } else if is_transient_colab_setup_error(&raw_error) {
                COLAB_SETUP_COOLDOWN_TRANSIENT
            } else {
                COLAB_SETUP_COOLDOWN_PERMANENT
            };
            record_colab_setup_failure(&base, &req, &raw_error, cooldown);
            Err(ColabSetupFailure {
                raw_error,
                cooldown_remaining: cooldown,
            })
        }
    }
}

type SharedCodexSource = crate::auth::codex_adapter::CodexCredentialSource<
    crate::auth::codex_jsonrpc::AuthOnlyJsonRpc<
        crate::auth::codex_jsonrpc::ProcessJsonRpcPeerFactory,
    >,
>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodexSourceCacheKey {
    codex_executable: PathBuf,
    host_home: PathBuf,
    codex_home: PathBuf,
    expected_account_sha256: String,
}

/// Serializes cold/expired Codex app-server fetches per route so concurrent
/// personas share a single subprocess refresh and reuse the 45s credential cache.
struct SingleflightCodexSource {
    inner: SharedCodexSource,
    acquire_gate: std::sync::Mutex<()>,
}

impl provider::CredentialSource for SingleflightCodexSource {
    fn load(
        &self,
        reference: &provider::CredentialReference,
        evidence_account: &provider::SecretReference,
    ) -> std::result::Result<provider::CredentialBundle, provider::Failure> {
        let _gate = self.acquire_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.load(reference, evidence_account)
    }

    fn load_ephemeral(
        &self,
        reference: &provider::CredentialReference,
        expected_account_sha256: &str,
    ) -> std::result::Result<provider::CredentialBundle, provider::Failure> {
        let _gate = self.acquire_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.load_ephemeral(reference, expected_account_sha256)
    }
}

static SHARED_CODEX_SOURCES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<CodexSourceCacheKey, Arc<SingleflightCodexSource>>>,
> = std::sync::OnceLock::new();

fn shared_codex_credential_source(
    route: &AuthRoute,
    expected_account_sha256: &str,
) -> Result<Arc<SingleflightCodexSource>> {
    let key = CodexSourceCacheKey {
        codex_executable: route.codex_executable.clone(),
        host_home: route.host_home.clone(),
        codex_home: route.codex_home.clone(),
        expected_account_sha256: expected_account_sha256.to_owned(),
    };
    let cache = SHARED_CODEX_SOURCES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            return Ok(Arc::clone(existing));
        }
    }
    let factory = crate::auth::codex_jsonrpc::ProcessJsonRpcPeerFactory::new(
        route.codex_executable.clone(),
        vec!["app-server".into()],
        route.host_home.clone(),
        route.codex_home.clone(),
    );
    let auth = crate::auth::codex_jsonrpc::AuthOnlyJsonRpc::new(factory);
    let source = crate::auth::codex_adapter::CodexCredentialSource::new(
        auth,
        expected_account_sha256.to_owned(),
    )
    .map_err(provider::ProviderError::Rejected)?;
    let wrapped = Arc::new(SingleflightCodexSource {
        inner: source,
        acquire_gate: std::sync::Mutex::new(()),
    });
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 32 {
        guard.clear();
    }
    Ok(Arc::clone(guard.entry(key).or_insert(wrapped)))
}

pub fn connect(
    settings: provider::DirectSettings,
    config: &Config,
) -> Result<provider::DirectProvider> {
    if !config.is_multi_surface() {
        if config.acp_cli.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || settings.mode != provider::AccessMode::Acp
            {
                return Err(failure(
                    "The saved ACP CLI configuration does not match this provider configuration",
                ));
            }
        } else if config.colab_cli.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::ColabCli
            {
                return Err(failure("The saved Google Colab CLI configuration does not match this provider configuration"));
            }
        } else if config.local_llm.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::LocalLlm
            {
                return Err(failure("The saved Local LLM configuration does not match this provider configuration"));
            }
        } else if config.remote_endpoint.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::RemoteEndpoint
            {
                return Err(failure("The saved remote endpoint configuration does not match this provider configuration"));
            }
        } else if config.anthropic_key_file.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::AnthropicApiKey
            {
                return Err(failure("The saved Anthropic key file does not match this provider configuration"));
            }
        } else if config.gemini_key_file.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::GeminiApiKey
            {
                return Err(failure("The saved Gemini key file does not match this provider configuration"));
            }
        } else if config.openrouter_key_file.is_some() {
            if config.auth_route.is_some()
                || config.platform_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::OpenRouterApiKey
            {
                return Err(failure("The saved OpenRouter key file does not match this provider configuration"));
            }
        } else if config.platform_key_file.is_some() {
            if config.auth_route.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::PlatformApiKey
            {
                return Err(failure("The saved key file does not match this provider configuration"));
            }
        } else if config.auth_route.is_some()
            && (config.platform_key_file.is_some()
                || config.openrouter_key_file.is_some()
                || config.anthropic_key_file.is_some()
                || config.gemini_key_file.is_some()
                || config.remote_endpoint.is_some()
                || config.local_llm.is_some()
                || config.colab_cli.is_some()
                || config.acp_cli.is_some()
                || settings.mode != provider::AccessMode::ChatgptOAuth)
        {
            return Err(failure(
                "The saved Codex auth route does not match this provider configuration",
            ));
        }
    } else {
        config.validate_route_exclusivity()?;
    }

    let is_consumer_plan_mode = matches!(
        settings.mode,
        provider::AccessMode::ChatgptOAuth
            | provider::AccessMode::SiwcOAuth
            | provider::AccessMode::Acp
            | provider::AccessMode::OpenCodeApiKey
    );
    if is_consumer_plan_mode {
        let strict_zero_retention = if config.confidential_workspace {
            true
        } else if let Some(env_strategy) = env_routing_strategy_override() {
            env_strategy == crate::fabric::RoutingStrategy::StrictZeroRetention
        } else {
            let reg = crate::fabric::FabricRegistry::open_default().ok();
            effective_strict_zero_retention(config, reg.as_ref())
        };
        if strict_zero_retention {
            let msg = if config.confidential_workspace {
                "Confidential workspace forbids consumer-plan provider dispatch"
            } else {
                "Strict Zero-Retention routing strategy forbids consumer-plan provider dispatch"
            };
            return Err(failure(msg));
        }
    }

    match settings.mode {
        provider::AccessMode::Acp => {
            if let Some(acp) = config.resolve_acp_cli(&settings) {
                if let Some(cfg_agent) = acp
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                {
                    if let Some(set_agent) = settings
                        .acp_agent
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if !set_agent.eq_ignore_ascii_case(cfg_agent) {
                            return Err(failure(
                                "The saved ACP CLI agent does not match this provider configuration",
                            ));
                        }
                    }
                }
            }
            Ok(settings
                .connect()?
                .with_working_directory(config.working_directory.clone()))
        }
        provider::AccessMode::ColabCli => {
            if let Some(colab) = config.resolve_colab_cli(&settings) {
                let mut colab_norm = colab.clone();
                colab_norm.normalize();
                let endpoint_base =
                    crate::colab_cli::normalize_colab_endpoint_base(&colab_norm.endpoint_base)
                        .map_err(failure)?;
                return Ok(provider::DirectProvider::new(
                    settings,
                    Arc::new(provider::ColabCliCredentialSource::new(
                        endpoint_base.as_str(),
                    )),
                    provider::ReqwestTransport::shared()?,
                    Arc::new(provider::SystemClock),
                )?);
            }
            Ok(settings.connect()?)
        }
        provider::AccessMode::LocalLlm => {
            if let Some(local) = config.resolve_local_llm(&settings) {
                let mut local_norm = local.clone();
                local_norm.normalize();
                let endpoint_base =
                    crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
                        .map_err(failure)?;
                return Ok(provider::DirectProvider::new(
                    settings,
                    Arc::new(provider::LocalLlmCredentialSource::new(&endpoint_base)),
                    provider::ReqwestTransport::shared()?,
                    Arc::new(provider::SystemClock),
                )?);
            }
            Ok(settings.connect()?)
        }
        provider::AccessMode::RemoteEndpoint => {
            if let Some(remote) = config.resolve_remote_endpoint(&settings) {
                let api_key_env = remote
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if remote.key_file.is_some() && api_key_env.is_some() {
                    return Err(failure(
                        "The saved remote endpoint configuration cannot specify both key_file and api_key_env",
                    ));
                }
                let normalized_base =
                    crate::provider::capability_probe::normalize_remote_endpoint_base(
                        &remote.endpoint_base,
                    )
                    .map_err(failure)?;
                if settings.endpoint_url.as_deref() != Some(normalized_base.as_str()) {
                    return Err(failure(
                        "The saved remote endpoint URL does not match this provider configuration",
                    ));
                }
                if let Some(path) = &remote.key_file {
                    return Ok(provider::DirectProvider::new(
                        settings,
                        Arc::new(super::platform_key::FileSource::for_mode(
                            path.clone(),
                            provider::AccessMode::RemoteEndpoint,
                        )),
                        provider::ReqwestTransport::shared()?,
                        Arc::new(provider::SystemClock),
                    )?);
                }
                if let Some(env_name) = api_key_env {
                    match &settings.credentials {
                        provider::CredentialReference::ApiKey { key_env, .. }
                            if key_env.env == env_name => {}
                        _ => {
                            return Err(failure(
                                "The saved remote endpoint API key environment variable does not match this provider configuration",
                            ));
                        }
                    }
                    return Ok(provider::DirectProvider::new(
                        settings,
                        Arc::new(provider::EnvironmentCredentialSource),
                        provider::ReqwestTransport::shared()?,
                        Arc::new(provider::SystemClock),
                    )?);
                }
                return Ok(settings.connect()?);
            }
            Ok(settings.connect()?)
        }
        provider::AccessMode::AnthropicApiKey
        | provider::AccessMode::GeminiApiKey
        | provider::AccessMode::OpenRouterApiKey
        | provider::AccessMode::PlatformApiKey => {
            if super::platform_key::uses_key_file_binding(&settings) {
                if let Some(path) = config.resolve_key_file(settings.mode) {
                    let mode = settings.mode;
                    return Ok(provider::DirectProvider::new(
                        settings,
                        Arc::new(super::platform_key::FileSource::for_mode(
                            path.clone(),
                            mode,
                        )),
                        provider::ReqwestTransport::shared()?,
                        Arc::new(provider::SystemClock),
                    )?);
                }
            }
            Ok(settings.connect()?)
        }
        provider::AccessMode::ChatgptOAuth => {
            if let Some(route) = config.resolve_codex_auth_route() {
                let source =
                    shared_codex_credential_source(route, &settings.evidence.account_sha256)?;
                return Ok(provider::DirectProvider::new(
                    settings,
                    source,
                    provider::ReqwestTransport::shared()?,
                    Arc::new(provider::SystemClock),
                )?);
            }
            Ok(settings.connect()?)
        }
        provider::AccessMode::SiwcOAuth | provider::AccessMode::OpenCodeApiKey => {
            Ok(settings.connect()?)
        }
    }
}

/// Advisory process lock guards recovery and dispatch ownership, not the whole
/// database. Controls, inspection and user messages remain independently usable.
pub struct RunnerLock {
    file: std::fs::File,
    acquiring_pid: u32,
}
impl RunnerLock {
    pub fn acquire(root: &Path) -> Result<Self> {
        let lock_path = root.join("runner.lock");
        #[cfg(windows)]
        {
            if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
                if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
                    return Err(failure(
                        "runner.lock must be a regular file, not a symlink or reparse point",
                    ));
                }
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        }
        let file = opts.open(&lock_path)?;
        let opened_meta = file.metadata()?;
        #[cfg(windows)]
        {
            if crate::platform::is_reparse_or_symlink(&opened_meta) || !opened_meta.is_file() {
                return Err(failure(
                    "runner.lock must be a regular file, not a symlink or reparse point",
                ));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !opened_meta.is_file() || opened_meta.nlink() != 1 {
                return Err(failure(
                    "runner.lock must be a regular file with a single link",
                ));
            }
        }
        if !crate::platform::try_lock_exclusive(&file)? {
            return Err(failure(
                "another runner owns this state; inspect or control it instead",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path_meta = match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) => meta,
                Err(err) => {
                    crate::platform::unlock_file(&file);
                    return Err(err.into());
                }
            };
            if !path_meta.is_file()
                || path_meta.nlink() != 1
                || path_meta.dev() != opened_meta.dev()
                || path_meta.ino() != opened_meta.ino()
            {
                crate::platform::unlock_file(&file);
                return Err(failure(
                    "runner.lock changed concurrently during lock acquisition",
                ));
            }
        }
        #[cfg(windows)]
        {
            let path_meta = match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) => meta,
                Err(err) => {
                    crate::platform::unlock_file(&file);
                    return Err(err.into());
                }
            };
            if crate::platform::is_reparse_or_symlink(&path_meta) || !path_meta.is_file() {
                crate::platform::unlock_file(&file);
                return Err(failure(
                    "runner.lock changed concurrently during lock acquisition",
                ));
            }
        }
        Ok(Self {
            file,
            acquiring_pid: std::process::id(),
        })
    }
}
impl Drop for RunnerLock {
    fn drop(&mut self) {
        if std::process::id() == self.acquiring_pid {
            crate::platform::unlock_file(&self.file);
        }
    }
}

fn config(store: &Store) -> Result<Config> {
    Ok(serde_json::from_value(
        store::required(&store.db, "config", "runtime")?.body,
    )?)
}

fn source_persona(db: &rusqlite::Connection, snapshot: &Snapshot) -> Result<Persona> {
    let reference = format!("persona:{}@{}", snapshot.actor, snapshot.persona_revision);
    Ok(serde_json::from_value(store::exact(db, &reference)?.body)?)
}

fn source_snapshot(db: &rusqlite::Connection, invocation: &str) -> Result<Snapshot> {
    let digest: String = db.query_row("SELECT snapshot FROM invocations WHERE id=?1", [invocation], |r| r.get(0))?;
    store::object(db, &digest)
}
fn control_observation(store: &Store, work: &str, actor: &str) -> Option<Value> {
    if let Some(signal) = crate::process_control::signal() {
        return Some(json!({"signal":signal}));
    }
    for attempt in 0..3 {
        match store::stopped(&store.db, work, actor) {
            Ok(value) => return value,
            Err(ref err) if is_transient_sqlite_busy(err) =>
            {
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(12));
                    continue;
                }
                return None;
            }
            Err(e) => return Some(json!({"control_read_failed":e.to_string()})),
        }
    }
    None
}

fn sqlite_busy_backoff_duration(attempt: usize, min_ms: u64, max_ms: u64) -> std::time::Duration {
    static JITTER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = JITTER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let mut mix = nanos
        ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (attempt as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    mix ^= mix >> 30;
    mix = mix.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mix ^= mix >> 27;
    let hi = max_ms.max(min_ms);
    let cap = min_ms
        .saturating_mul((attempt as u64).saturating_add(1))
        .min(hi);
    let span = cap.saturating_sub(min_ms).saturating_add(1);
    std::time::Duration::from_millis(min_ms.saturating_add(mix % span))
}

fn retry_busy_store<T>(
    store: &mut Store,
    mut f: impl FnMut(&mut Store) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        match f(store) {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                std::thread::sleep(sqlite_busy_backoff_duration(attempt, 40, 250));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

fn retry_busy_transaction<T>(
    store: &mut Store,
    mut f: impl FnMut(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        match store.transaction(|db| f(db)) {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                std::thread::sleep(sqlite_busy_backoff_duration(attempt, 40, 250));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

static WORKSPACE_DB_WRITE_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

fn workspace_db_write_lock(root: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let map = WORKSPACE_DB_WRITE_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(key, Arc::clone(&lock));
    lock
}

/// Owns a `Store` across `.await` points and offloads every blocking SQLite call
/// onto Tokio's blocking pool (`spawn_blocking`). Write transactions serialize
/// in-process via a per-workspace FIFO async mutex before claiming a blocking thread.
pub(super) struct AsyncStore {
    root: PathBuf,
    inner: Option<Store>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AsyncStore {
    async fn open(root: &Path) -> Result<Self> {
        let root_owned = root.to_path_buf();
        let (store, write_lock) = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = Store::open(&root_owned)?;
            let write_lock = workspace_db_write_lock(&store.root);
            Ok((store, write_lock))
        })
        .await
        .map_err(|e| failure(format!("blocking Store::open task failed: {e}")))??;
        let canonical_root = store.root.clone();
        Ok(Self {
            root: canonical_root,
            inner: Some(store),
            write_lock,
        })
    }

    fn take_for_blocking(&mut self) -> Option<Store> {
        self.inner.take()
    }

    fn restore_from_blocking(&mut self, store: Store) {
        self.inner = Some(store);
    }

    async fn ensure_open(&mut self) -> Result<()> {
        if self.inner.is_none() {
            let root_owned = self.root.clone();
            let store = tokio::task::spawn_blocking(move || Store::open(&root_owned))
                .await
                .map_err(|e| failure(format!("blocking Store::open task failed: {e}")))??;
            self.inner = Some(store);
        }
        Ok(())
    }

    /// Run a read-only or mixed `Store` closure on the blocking pool (no write mutex).
    async fn run<T, F>(&mut self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
    {
        self.ensure_open().await?;
        let mut store = self.inner.take().expect("ensure_open populated inner");
        let (store, res) = tokio::task::spawn_blocking(move || {
            let res = f(&mut store);
            (store, res)
        })
        .await
        .map_err(|e| failure(format!("blocking store task panicked: {e}")))?;
        self.inner = Some(store);
        res
    }

    /// Retry a read-only or lock-free Phase-1 `Store` operation off the Tokio worker thread.
    async fn retry_busy<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&mut Store) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        for attempt in 1..=MAX_ATTEMPTS {
            self.ensure_open().await?;
            let mut store = self.inner.take().expect("ensure_open populated inner");
            let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                let res = f(&mut store);
                (store, f, res)
            })
            .await
            .map_err(|e| failure(format!("blocking store task panicked: {e}")))?;
            self.inner = Some(store);
            f = f_back;
            match res {
                Ok(value) => return Ok(value),
                Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }

    /// Run any `Store` write operation off the Tokio worker thread, FIFO-serialized
    /// in-process via `self.write_lock` (dropped before backoff sleep on transient busy).
    pub(super) async fn retry_busy_write<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&mut Store) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        for attempt in 1..=MAX_ATTEMPTS {
            let res = {
                let write_lock = self.write_lock.clone();
                let _write_guard = write_lock.lock().await;
                self.ensure_open().await?;
                let mut store = self.inner.take().expect("ensure_open populated inner");
                let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                    let res = f(&mut store);
                    (store, f, res)
                })
                .await
                .map_err(|e| failure(format!("blocking write task panicked: {e}")))?;
                self.inner = Some(store);
                f = f_back;
                res
            };
            match res {
                Ok(value) => return Ok(value),
                Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }

    /// Run an exclusive `BEGIN IMMEDIATE` write transaction serialized via `retry_busy_write`.
    async fn retry_busy_tx<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
    {
        self.retry_busy_write(move |store| store.transaction(|db| f(db)))
            .await
    }

    /// Like `retry_busy_tx`, carrying caller-owned `state` across retries and returning
    /// it on commit without cloning or requiring `Sync`.
    async fn retry_busy_tx_with<S, T, F>(&mut self, state: S, mut f: F) -> Result<(S, T)>
    where
        S: Send + 'static,
        T: Send + 'static,
        F: FnMut(&rusqlite::Transaction<'_>, &mut S) -> Result<T> + Send + 'static,
    {
        let mut state = Some(state);
        self.retry_busy_write(move |store| {
            let value = store.transaction(|db| {
                f(db, state.as_mut().expect("state retained across retries"))
            })?;
            Ok((state.take().expect("state present on commit"), value))
        })
        .await
    }

    /// Like `retry_busy_tx` for move-only `FnOnce` payloads (such as `PreparedCommit`);
    /// retries `BEGIN IMMEDIATE` safely without panicking if `tx.commit()` returns busy.
    async fn retry_busy_tx_once<T, F>(&mut self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        let mut f_opt = Some(f);
        for attempt in 1..=MAX_ATTEMPTS {
            let res = {
                let write_lock = self.write_lock.clone();
                let _write_guard = write_lock.lock().await;
                self.ensure_open().await?;
                let mut store = self.inner.take().expect("ensure_open populated inner");
                let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                    let res = match store
                        .db
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    {
                        Ok(tx) => {
                            let closure = f_opt.take().expect("transaction closure called once");
                            match closure(&tx) {
                                Ok(value) => match tx.commit() {
                                    Ok(()) => Ok(value),
                                    Err(err) => Err(err.into()),
                                },
                                Err(err) => Err(err),
                            }
                        }
                        Err(err) => Err(err.into()),
                    };
                    (store, f_opt, res)
                })
                .await
                .map_err(|e| failure(format!("blocking transaction task panicked: {e}")))?;
                self.inner = Some(store);
                f_opt = f_back;
                res
            };
            match res {
                Ok(value) => return Ok(value),
                Err(err)
                    if is_transient_sqlite_busy(&err)
                        && f_opt.is_some()
                        && attempt < MAX_ATTEMPTS =>
                {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }
}

/// Async decision preparation: Phase 1 (disk hashing + `BEGIN DEFERRED` + snapshot chunking)
/// runs in parallel across all personas on `spawn_blocking` with ZERO write lock;
/// Phase 2 (`BEGIN IMMEDIATE`, ~1-3ms) queues cleanly behind `store.write_lock`.
async fn prepare_decision_snapshot_async(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    session: Option<&str>,
) -> Result<Option<Snapshot>> {
    const MAX_PREPARE_OCC_RETRIES: usize = 4;
    for attempt in 0..MAX_PREPARE_OCC_RETRIES {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        let (mut disk_cache, phase1_opt) = store
            .retry_busy(move |s| {
                let mut cache = super::workspace::open::DiskProbeCache::new();
                let mut admit = |db: &rusqlite::Connection| -> Result<bool> {
                    Ok(crate::process_control::signal().is_none()
                        && !admission_paused(db)?
                        && !super::live::finish_requested(db, session_owned.as_deref())?
                        && store::stopped(db, &work_owned, &actor_owned)?.is_none()
                        && continuation_admissible(db, &work_owned, &actor_owned)?)
                };
                let commit =
                    context::prepare_phase1(s, &work_owned, &actor_owned, &mut admit, &mut cache)?;
                Ok((cache, commit))
            })
            .await?;
        let Some(commit) = phase1_opt else {
            return Ok(None);
        };

        let is_final = attempt + 1 == MAX_PREPARE_OCC_RETRIES;
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        let outcome = store
            .retry_busy_tx_once(move |db| {
                let mut admit = |db: &rusqlite::Connection| -> Result<bool> {
                    Ok(crate::process_control::signal().is_none()
                        && !admission_paused(db)?
                        && !super::live::finish_requested(db, session_owned.as_deref())?
                        && store::stopped(db, &work_owned, &actor_owned)?.is_none()
                        && continuation_admissible(db, &work_owned, &actor_owned)?)
                };
                context::prepare_phase2_commit(
                    db,
                    &work_owned,
                    &actor_owned,
                    &mut admit,
                    commit,
                    is_final,
                    &mut disk_cache,
                )
            })
            .await?;
        match outcome {
            context::Phase2CommitOutcome::Committed(snapshot) => return Ok(Some(snapshot)),
            context::Phase2CommitOutcome::Withheld => return Ok(None),
            context::Phase2CommitOutcome::GuardMismatch => continue,
        }
    }
    unreachable!("final attempt commits or errors")
}

fn retry_invocation_cleanup(
    store: &mut Store,
    call_id: &str,
    target_state: &'static str,
    sql: &str,
) -> Result<()> {
    let mut attempts = 0usize;
    match retry_busy_transaction(store, |db| {
        attempts += 1;
        db.execute(sql, params![call_id, now()])?;
        Ok(())
    }) {
        Ok(()) => Ok(()),
        Err(err) => {
            emit_runner_jsonl(json!({
                "event": "invocation_cleanup_failed",
                "invocation": call_id,
                "target_state": target_state,
                "attempts": attempts,
                "error": sanitize_user_facing_error(&err.to_string()),
            }));
            Err(err)
        }
    }
}

async fn retry_invocation_cleanup_async(
    store: &mut AsyncStore,
    call_id: &str,
    target_state: &'static str,
    sql: &'static str,
) -> Result<()> {
    let call_owned = call_id.to_owned();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_tx = Arc::clone(&attempts);
    match store
        .retry_busy_tx(move |db| {
            attempts_tx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            db.execute(sql, params![&call_owned, now()])?;
            Ok(())
        })
        .await
    {
        Ok(()) => Ok(()),
        Err(err) => {
            emit_runner_jsonl(json!({
                "event": "invocation_cleanup_failed",
                "invocation": call_id,
                "target_state": target_state,
                "attempts": attempts.load(std::sync::atomic::Ordering::Relaxed),
                "error": sanitize_user_facing_error(&err.to_string()),
            }));
            Err(err)
        }
    }
}

async fn remove_live_progress_async(root: &Path, call_id: &str) {
    let root = root.to_path_buf();
    let call = call_id.to_owned();
    let _ = tokio::task::spawn_blocking(move || super::live::remove(&root, &call)).await;
}

async fn remove_live_progress_batch_async(root: &Path, calls: Vec<String>) {
    if calls.is_empty() {
        return;
    }
    let root = root.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        for call in &calls {
            super::live::remove(&root, call);
        }
    })
    .await;
}

async fn abandon_prepared_invocation_async(store: &mut AsyncStore, call_id: &str) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "abandoned_preparation",
        "UPDATE invocations SET state='abandoned_preparation', updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
    )
    .await
}

async fn interrupt_dispatched_invocation_async(
    store: &mut AsyncStore,
    call_id: &str,
) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "interrupted",
        "UPDATE invocations SET state='interrupted', updated=?2 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
    )
    .await
}

const STOPPED_INVOCATION_CLEANUP_SQL: &str = "UPDATE invocations
         SET state = CASE state
             WHEN 'prepared' THEN 'abandoned_preparation'
             WHEN 'probe_prepared' THEN 'abandoned_preparation'
             WHEN 'responded' THEN 'canceled_response'
             WHEN 'dispatched' THEN 'interrupted'
             WHEN 'probe_dispatched' THEN 'interrupted'
             ELSE state
         END,
         updated = ?2
         WHERE id = ?1
           AND state IN ('prepared','probe_prepared','dispatched','probe_dispatched','responded')";

async fn cleanup_stopped_invocation_async(
    store: &mut AsyncStore,
    root: &Path,
    call_id: &str,
) -> Result<()> {
    let res = retry_invocation_cleanup_async(
        store,
        call_id,
        "stopped_cleanup",
        STOPPED_INVOCATION_CLEANUP_SQL,
    )
    .await;
    remove_live_progress_async(root, call_id).await;
    res
}

fn cancel_responded_invocation(store: &mut Store, call_id: &str) -> Result<()> {
    retry_invocation_cleanup(
        store,
        call_id,
        "canceled_response",
        "UPDATE invocations SET state='canceled_response', updated=?2 WHERE id=?1 AND state='responded'",
    )
}

async fn cancel_responded_invocation_async(store: &mut AsyncStore, call_id: &str) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "canceled_response",
        "UPDATE invocations SET state='canceled_response', updated=?2 WHERE id=?1 AND state='responded'",
    )
    .await
}

fn cleanup_worker_invocations_tx(
    db: &rusqlite::Transaction<'_>,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    // Exclude 'responded' invocations: a completed provider response is never
    // downgraded to 'interrupted' or erased; it remains intact for adoption or
    // explicit cancellation/rejection against its exact authority.
    let mut stmt = db.prepare(
        "SELECT id, state FROM invocations
         WHERE actor=?1 AND work=?2
           AND state IN ('prepared','dispatched','probe_prepared','probe_dispatched')",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![actor, work], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut calls = Vec::with_capacity(rows.len());
    let ts = now();
    for (call, state) in rows {
        let uncertain = state.ends_with("dispatched");
        let next_state = if uncertain {
            "uncertain"
        } else {
            "abandoned_preparation"
        };
        let changed = db.execute(
            "UPDATE invocations SET state=?2, updated=?3 WHERE id=?1 AND state=?4",
            params![call, next_state, ts, state],
        )?;
        if changed == 1 {
            store::event(
                db,
                work,
                "runtime",
                actor,
                "recovered_invocation",
                &json!({
                    "invocation": call,
                    "prior_state": state,
                    "remote_result_unknown": uncertain,
                    "automatic_retry": false,
                }),
                Some(&call),
            )?;
            if uncertain && pause_on_uncertain {
                pause(
                    db,
                    actor,
                    "Interrupted provider dispatch requires explicit review/resume; remote effects or charges may remain",
                    Some(&call),
                )?;
            }
            calls.push(call);
        }
    }
    Ok(calls)
}

fn cleanup_worker_leftovers_tx(
    db: &rusqlite::Transaction<'_>,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    let calls = cleanup_worker_invocations_tx(db, work, actor, pause_on_uncertain)?;
    reconcile_dispatched_outbox(db, Some(work), Some(actor), pause_on_uncertain)?;
    Ok(calls)
}

fn has_worker_leftovers(store: &Store, work: &str, actor: &str) -> Result<bool> {
    Ok(store.db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations
            WHERE actor=?1 AND work=?2
              AND state IN ('prepared','dispatched','probe_prepared','probe_dispatched')
         ) OR EXISTS(
            SELECT 1 FROM outbox
            WHERE actor=?1 AND work=?2 AND state='dispatched'
         )",
        params![actor, work],
        |r| r.get(0),
    )?)
}

async fn cleanup_worker_leftovers_async(
    store: &mut AsyncStore,
    root: &Path,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    let has_leftovers = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        store
            .retry_busy(move |s| has_worker_leftovers(s, &work_owned, &actor_owned))
            .await?
    };
    if !has_leftovers {
        return Ok(Vec::new());
    }
    let work_owned = work.to_owned();
    let actor_owned = actor.to_owned();
    let cleaned_calls = store
        .retry_busy_tx(move |db| {
            cleanup_worker_leftovers_tx(db, &work_owned, &actor_owned, pause_on_uncertain)
        })
        .await?;
    remove_live_progress_batch_async(root, cleaned_calls.clone()).await;
    Ok(cleaned_calls)
}

const PROVIDER_OUTPUT_ZSTD_MAGIC: &[u8; 8] = b"\0AIPZST1";

struct PreparedAttemptEvidence {
    public_bytes: Vec<u8>,
    public_digest: String,
    provider_output: Option<(String, Vec<u8>)>,
}

/// Pre-serialize, hash, and zstd-compress provider output items outside SQLite's
/// `BEGIN IMMEDIATE` write lock so concurrent personas never stall behind compression.
fn prepare_attempt_evidence(attempt: &provider::AttemptReceipt) -> Result<PreparedAttemptEvidence> {
    if attempt.private_output_items.is_none() {
        let public_bytes = serde_json::to_vec(attempt)?;
        let public_digest = crate::store::sha256_bytes(&public_bytes);
        return Ok(PreparedAttemptEvidence {
            public_bytes,
            public_digest,
            provider_output: None,
        });
    }
    let mut public = serde_json::to_value(attempt)?;
    let items = public
        .as_object_mut()
        .and_then(|r| r.remove("private_output_items"))
        .filter(|v| !v.is_null())
        .ok_or_else(|| failure("Missing returned provider items"))?;
    let summary = provider::retained_output_metadata(&items)
        .ok_or_else(|| failure("Invalid retained provider output metadata"))?;
    let raw_bytes = serde_json::to_vec(&items)?;
    let items_digest = crate::store::sha256_bytes(&raw_bytes);
    public["output_items"] = summary;
    public["output_items_sha256"] = json!(items_digest);
    let public_bytes = serde_json::to_vec(&public)?;
    let public_digest = crate::store::sha256_bytes(&public_bytes);
    let stored_bytes = if raw_bytes.len() >= 128 {
        if let Ok(comp) = zstd::bulk::compress(&raw_bytes, 3) {
            if comp.len() + 16 < raw_bytes.len() {
                let mut framed = Vec::with_capacity(16 + comp.len());
                framed.extend_from_slice(PROVIDER_OUTPUT_ZSTD_MAGIC);
                framed.extend_from_slice(&(raw_bytes.len() as u64).to_le_bytes());
                framed.extend_from_slice(&comp);
                framed
            } else {
                raw_bytes
            }
        } else {
            raw_bytes
        }
    } else {
        raw_bytes
    };
    Ok(PreparedAttemptEvidence {
        public_bytes,
        public_digest,
        provider_output: Some((items_digest, stored_bytes)),
    })
}

fn store_prepared_attempt_evidence(
    db: &rusqlite::Connection,
    attempt: &provider::AttemptReceipt,
    prepared: &PreparedAttemptEvidence,
) -> Result<String> {
    store::put_prehashed_bytes(
        db,
        &prepared.public_digest,
        "application/json",
        &prepared.public_bytes,
    )?;
    if let Some((items_digest, stored_bytes)) = &prepared.provider_output {
        match db.execute(
            "INSERT OR IGNORE INTO provider_outputs(receipt,digest,bytes) VALUES(?1,?2,?3)",
            params![&prepared.public_digest, items_digest, stored_bytes.as_slice()],
        ) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                return super::provider_evidence::save(db, attempt);
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(prepared.public_digest.clone())
}

enum MeasuredSpeedSample {
    LocalLlm {
        model_id: String,
        tok_s: f64,
    },
    ColabCli {
        model_id: String,
        endpoint_hint: Option<String>,
        tok_s: f64,
    },
}

fn record_measured_speed_fire_and_forget(sample: MeasuredSpeedSample) {
    drop(tokio::task::spawn_blocking(move || match sample {
        MeasuredSpeedSample::LocalLlm { model_id, tok_s } => {
            crate::local_llm::catalog::BenchmarkStore::record_measured_speed(&model_id, tok_s);
        }
        MeasuredSpeedSample::ColabCli {
            model_id,
            endpoint_hint,
            tok_s,
        } => {
            if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
                let raw_endpoint = endpoint_hint.unwrap_or_else(|| {
                    crate::colab_cli::runtime::default_endpoint_base(
                        crate::colab_cli::DEFAULT_COLAB_CLI_PORT,
                    )
                });
                let matches = crate::colab_cli::normalize_colab_endpoint_base(&raw_endpoint)
                    .ok()
                    .is_some_and(|base| {
                        crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                    });
                if matches {
                    crate::colab_cli::runtime::ColabBenchmarkStore::record_measured_speed(
                        state.accelerator,
                        state.engine,
                        &model_id,
                        tok_s,
                    );
                }
            }
        }
    }));
}

fn is_output_recovery_cause(cause: Option<&str>) -> bool {
    matches!(
        cause,
        Some("max_output_tokens" | "local_output_limit" | "runaway_repetition")
    )
}

#[derive(Debug)]
struct InvocationCanceled(String);

impl std::fmt::Display for InvocationCanceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvocationCanceled {}

#[derive(Debug)]
struct DirectWireFailoverRetriable(String);

impl std::fmt::Display for DirectWireFailoverRetriable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DirectWireFailoverRetriable {}

fn concurrent_refresh_cause(error: &super::Error) -> Option<&'static str> {
    if error
        .downcast_ref::<super::operations::ConcurrentOperatorEvent>()
        .is_some()
    {
        Some("concurrent_operator_event")
    } else if error
        .downcast_ref::<super::operations::ConcurrentDeliveryConflict>()
        .is_some()
    {
        Some("concurrent_delivery_conflict")
    } else {
        None
    }
}

fn env_routing_strategy_override() -> Option<crate::fabric::RoutingStrategy> {
    std::env::var("AI_PERSONAS_ROUTING_STRATEGY")
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.parse::<crate::fabric::RoutingStrategy>().ok())
        })
        .flatten()
}

/// Resolve whether `StrictZeroRetention` / confidential exclusion must be enforced.
///
/// Fails closed (`true`) when `cfg.confidential_workspace` is set, when
/// `AI_PERSONAS_ROUTING_STRATEGY` explicitly requests `StrictZeroRetention`, or
/// when no non-strict env override is present and `fabric.sqlite` cannot be
/// opened or queried.
fn effective_strict_zero_retention(
    cfg: &Config,
    registry: Option<&crate::fabric::FabricRegistry>,
) -> bool {
    if cfg.confidential_workspace {
        return true;
    }
    if let Some(env_strategy) = env_routing_strategy_override() {
        return env_strategy == crate::fabric::RoutingStrategy::StrictZeroRetention;
    }
    match registry {
        Some(reg) => match reg.get_routing_strategy() {
            Ok(strategy) => strategy == crate::fabric::RoutingStrategy::StrictZeroRetention,
            Err(_) => true,
        },
        None => true,
    }
}

fn access_mode_pool_surface(mode: provider::AccessMode) -> Option<crate::fabric::PoolSurfaceKind> {
    use crate::fabric::PoolSurfaceKind;
    match mode {
        provider::AccessMode::ChatgptOAuth | provider::AccessMode::SiwcOAuth => {
            Some(PoolSurfaceKind::ChatgptCodexResponses)
        }
        provider::AccessMode::PlatformApiKey => Some(PoolSurfaceKind::PlatformApi),
        provider::AccessMode::OpenRouterApiKey => Some(PoolSurfaceKind::OpenRouterApi),
        provider::AccessMode::AnthropicApiKey => Some(PoolSurfaceKind::AnthropicApiKey),
        provider::AccessMode::GeminiApiKey => Some(PoolSurfaceKind::GeminiApiCredits),
        provider::AccessMode::OpenCodeApiKey => Some(PoolSurfaceKind::OpenCode),
        provider::AccessMode::LocalLlm => Some(PoolSurfaceKind::LocalLlm),
        provider::AccessMode::ColabCli => Some(PoolSurfaceKind::ColabCu),
        provider::AccessMode::RemoteEndpoint => Some(PoolSurfaceKind::RemoteEndpoint),
        provider::AccessMode::Acp => None,
    }
}

fn access_mode_surface_slug(mode: provider::AccessMode) -> &'static str {
    match mode {
        provider::AccessMode::SiwcOAuth => "siwc_oauth",
        provider::AccessMode::OpenCodeApiKey => "opencode_api",
        provider::AccessMode::Acp => "acp",
        other => access_mode_pool_surface(other)
            .map(crate::fabric::PoolSurfaceKind::surface_slug)
            .unwrap_or_else(|| other.destination()),
    }
}

fn is_unrecoverable_auth_billing_quota_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("quota")
        || lower.contains("credit")
        || lower.contains("billing")
        || lower.contains("expired")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("authentication")
        || lower.contains("token expired")
        || lower.contains("subscription")
        || lower.contains("limit reached")
        || lower.contains("insufficient")
        || lower.contains("payment required")
}

fn diagnostic_indicates_auth_billing_or_quota(d: &provider::HttpErrorDiagnostic) -> bool {
    matches!(
        d.error_type,
        Some(
            "authentication_error"
                | "permission_error"
                | "billing_error"
                | "insufficient_quota"
        )
    ) || matches!(
        d.error_code,
        Some("invalid_api_key" | "insufficient_quota")
    ) || d
        .message
        .as_deref()
        .is_some_and(is_unrecoverable_auth_billing_quota_message)
}

fn is_failover_eligible_direct_wire_error(
    mode: provider::AccessMode,
    error: &provider::ProviderError,
) -> bool {
    if mode == provider::AccessMode::Acp {
        return false;
    }
    if recovery::is_hard_quota_provider_error(error) {
        return true;
    }
    match error {
        provider::ProviderError::Rejected(
            provider::Failure::CredentialExpired
            | provider::Failure::InvalidCredential
            | provider::Failure::CredentialMissing,
        ) => true,
        provider::ProviderError::Attempt { failure, receipt } => {
            if matches!(
                failure,
                provider::Failure::CredentialExpired
                    | provider::Failure::InvalidCredential
                    | provider::Failure::CredentialMissing
            ) {
                return true;
            }
            match receipt.http_status {
                Some(401 | 402) => true,
                Some(403) => {
                    receipt
                        .http_diagnostic
                        .as_ref()
                        .is_some_and(diagnostic_indicates_auth_billing_or_quota)
                        || receipt
                            .stream_error_diagnostic
                            .as_ref()
                            .is_some_and(diagnostic_indicates_auth_billing_or_quota)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn provider_failure_friction_kind(
    error: &provider::ProviderError,
) -> Option<super::homeostasis::FrictionKind> {
    use super::homeostasis::FrictionKind;
    match error {
        provider::ProviderError::Attempt { failure, receipt } => {
            match provider::acp::classify_local_acp_pacing_backoff(
                receipt.http_status,
                receipt.stream_progress.as_ref(),
            ) {
                provider::acp::SyntheticAcp429BackoffDisposition::SuppressFriction
                | provider::acp::SyntheticAcp429BackoffDisposition::NonQuotaBusyFallback {
                    has_transport_failure: false,
                } => return None,
                provider::acp::SyntheticAcp429BackoffDisposition::NonQuotaBusyFallback {
                    has_transport_failure: true,
                } => return Some(FrictionKind::TransportError),
                provider::acp::SyntheticAcp429BackoffDisposition::NotLocalPacing => {}
            }
            let is_acp_exhausted_429 = receipt.http_status == Some(429)
                && receipt
                    .stream_progress
                    .as_ref()
                    .and_then(|sp| sp.get("wire"))
                    .and_then(Value::as_str)
                    == Some("acp_stdio");
            let is_quota_429 = receipt.http_status == Some(429)
                && (is_acp_exhausted_429
                    || receipt
                        .http_diagnostic
                        .as_ref()
                        .is_some_and(diagnostic_indicates_auth_billing_or_quota)
                    || receipt
                        .stream_error_diagnostic
                        .as_ref()
                        .is_some_and(diagnostic_indicates_auth_billing_or_quota));
            if recovery::is_hard_quota_provider_error(error) || is_quota_429 {
                return Some(FrictionKind::QuotaExhausted);
            }
            let is_context_overflow = receipt.http_diagnostic.as_ref().is_some_and(|d| {
                d.error_code == Some("context_length_exceeded")
                    || d.error_type == Some("exceed_context_size_error")
            }) || receipt.stream_error_diagnostic.as_ref().is_some_and(|d| {
                d.error_code == Some("context_length_exceeded")
                    || d.error_type == Some("exceed_context_size_error")
            });
            let is_explicit_capability_diag = |d: &provider::HttpErrorDiagnostic| {
                d.unsupported_parameter.is_some()
                    || matches!(d.error_type, Some("not_found_error"))
                    || matches!(
                        d.error_code,
                        Some(
                            "unsupported_parameter"
                                | "unknown_parameter"
                                | "invalid_value"
                                | "model_not_found"
                                | "unsupported_value"
                                | "unsupported_model"
                        )
                    )
            };
            let is_unsupported_capability = !is_context_overflow
                && (receipt
                    .http_diagnostic
                    .as_ref()
                    .is_some_and(is_explicit_capability_diag)
                    || receipt
                        .stream_error_diagnostic
                        .as_ref()
                        .is_some_and(is_explicit_capability_diag));
            if is_unsupported_capability {
                return Some(FrictionKind::UnsupportedCapability);
            }
            let is_transport_error = matches!(
                failure,
                provider::Failure::Network
                    | provider::Failure::Timeout
                    | provider::Failure::Protocol
            ) || receipt
                .http_status
                .is_some_and(|status| status == 408 || status >= 500);
            if is_transport_error {
                return Some(FrictionKind::TransportError);
            }
            None
        }
        provider::ProviderError::Rejected(
            provider::Failure::ModelUnavailable | provider::Failure::Configuration,
        ) => Some(FrictionKind::UnsupportedCapability),
        provider::ProviderError::Rejected(_) => None,
    }
}

fn quota_reset_unix_from_diagnostic(
    d: &provider::HttpErrorDiagnostic,
    now_u64: u64,
) -> Option<u64> {
    d.resets_at_unix
        .filter(|&ts| ts > now_u64)
        .or_else(|| {
            d.resets_in_seconds
                .filter(|&s| s > 0)
                .map(|s| now_u64.saturating_add(s))
        })
        .or_else(|| {
            d.retry_delay_secs
                .filter(|&s| s > 0)
                .map(|s| now_u64.saturating_add(s))
        })
        .or_else(|| {
            d.retry_after_ms
                .filter(|&ms| ms > 0)
                .map(|ms| now_u64.saturating_add(ms.saturating_add(999) / 1000))
        })
}

fn apply_clock_skew_unix(server_unix: u64, skew_secs: i64) -> u64 {
    if skew_secs >= 0 {
        server_unix.saturating_add(skew_secs as u64)
    } else {
        server_unix.saturating_sub(skew_secs.unsigned_abs())
    }
}

fn parse_retry_after_ms_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let numeric = trimmed
        .strip_suffix("ms")
        .or_else(|| trimmed.strip_suffix("MS"))
        .or_else(|| trimmed.strip_suffix("Ms"))
        .or_else(|| trimmed.strip_suffix("mS"))
        .unwrap_or(trimmed)
        .trim();
    if let Ok(ms) = numeric.parse::<u64>() {
        return (ms > 0).then(|| ms.saturating_add(999) / 1000);
    }
    let ms_f = numeric.parse::<f64>().ok()?;
    if ms_f.is_finite() && ms_f > 0.0 {
        let secs = (ms_f / 1000.0).ceil().min(u64::MAX as f64) as u64;
        return (secs > 0).then_some(secs);
    }
    None
}

fn parse_retry_after_header_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ms_part) = trimmed
        .strip_suffix("ms")
        .or_else(|| trimmed.strip_suffix("MS"))
        .or_else(|| trimmed.strip_suffix("Ms"))
        .or_else(|| trimmed.strip_suffix("mS"))
    {
        return parse_retry_after_ms_secs(ms_part);
    }
    let numeric = trimmed
        .strip_suffix('s')
        .or_else(|| trimmed.strip_suffix('S'))
        .unwrap_or(trimmed)
        .trim();
    if let Ok(secs) = numeric.parse::<u64>() {
        return (secs > 0).then_some(secs);
    }
    if let Ok(secs_f) = numeric.parse::<f64>() {
        if secs_f.is_finite() && secs_f > 0.0 {
            let secs = secs_f.ceil().min(u64::MAX as f64) as u64;
            return (secs > 0).then_some(secs);
        }
    }
    None
}

fn parse_compact_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total_secs = 0.0f64;
    let mut matched = false;

    while i < bytes.len() {
        let num_start = i;
        let mut seen_digit = false;
        let mut seen_dot = false;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_digit() {
                seen_digit = true;
                i += 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if !seen_digit {
            return None;
        }
        let val: f64 = s[num_start..i].parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }

        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[unit_start..i];
        if unit.eq_ignore_ascii_case("ms") {
            total_secs += val / 1000.0;
        } else if unit.eq_ignore_ascii_case("s") {
            total_secs += val;
        } else if unit.eq_ignore_ascii_case("m") {
            total_secs += val * 60.0;
        } else if unit.eq_ignore_ascii_case("h") {
            total_secs += val * 3600.0;
        } else if unit.eq_ignore_ascii_case("d") {
            total_secs += val * 86_400.0;
        } else {
            return None;
        }
        matched = true;
    }

    if !matched || !total_secs.is_finite() || total_secs < 0.0 {
        return None;
    }
    if total_secs == 0.0 {
        return Some(0);
    }
    let secs = total_secs.ceil().min(u64::MAX as f64) as u64;
    Some(secs.max(1))
}

fn parse_rate_limit_reset_unix(raw: &str, now_unix: u64, skew_secs: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        if n > 1_000_000_000_000 {
            return Some(apply_clock_skew_unix(n / 1000, skew_secs));
        }
        if n > 1_000_000_000 {
            return Some(apply_clock_skew_unix(n, skew_secs));
        }
        return Some(now_unix.saturating_add(n));
    }
    if let Some(ts) = crate::fabric::parse_rfc3339_unix(trimmed) {
        return Some(apply_clock_skew_unix(ts, skew_secs));
    }
    if let Some(ts) = crate::fabric::parse_imf_fixdate_unix(trimmed) {
        return Some(apply_clock_skew_unix(ts, skew_secs));
    }
    if let Some(secs) = parse_compact_duration_secs(trimmed) {
        return Some(now_unix.saturating_add(secs));
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            let n = f.ceil().min(u64::MAX as f64) as u64;
            if n > 1_000_000_000_000 {
                return Some(apply_clock_skew_unix(n / 1000, skew_secs));
            }
            if n > 1_000_000_000 {
                return Some(apply_clock_skew_unix(n, skew_secs));
            }
            return Some(now_unix.saturating_add(n));
        }
    }
    None
}

fn extract_quota_reset_unix_from_parts(
    http_diagnostic: Option<&provider::HttpErrorDiagnostic>,
    stream_error_diagnostic: Option<&provider::HttpErrorDiagnostic>,
    rate_limit: Option<&provider::RateLimitDiagnostic>,
    now_u64: u64,
) -> Option<u64> {
    if let Some(ts) = http_diagnostic.and_then(|d| quota_reset_unix_from_diagnostic(d, now_u64)) {
        return Some(ts);
    }
    if let Some(ts) =
        stream_error_diagnostic.and_then(|d| quota_reset_unix_from_diagnostic(d, now_u64))
    {
        return Some(ts);
    }
    if let Some(rl) = rate_limit {
        if let Some(secs) = rl.retry_after_seconds.filter(|&s| s > 0) {
            return Some(now_u64.saturating_add(secs));
        }
        if let Some(secs) = rl
            .retry_after_ms
            .as_deref()
            .and_then(parse_retry_after_ms_secs)
        {
            return Some(now_u64.saturating_add(secs));
        }
        if let Some(raw) = rl.retry_after.as_deref() {
            if let Some(secs) = parse_retry_after_header_secs(raw) {
                return Some(now_u64.saturating_add(secs));
            }
            let skew_secs = rl
                .server_clock_skew_secs
                .or_else(|| {
                    rl.server_date_unix
                        .map(|srv| (now_u64 as i64).saturating_sub(srv as i64))
                })
                .unwrap_or(0);
            if let Some(ts) = crate::fabric::parse_imf_fixdate_unix(raw)
                .or_else(|| crate::fabric::parse_rfc3339_unix(raw))
                .map(|srv| apply_clock_skew_unix(srv, skew_secs))
                .filter(|&ts| ts > now_u64)
            {
                return Some(ts);
            }
            if let Some(secs) = parse_compact_duration_secs(raw).filter(|&s| s > 0) {
                return Some(now_u64.saturating_add(secs));
            }
        }
    }
    None
}

fn extract_quota_reset_unix(error: &provider::ProviderError) -> Option<u64> {
    let provider::ProviderError::Attempt { receipt, .. } = error else {
        return None;
    };
    let now_u64 = u64::try_from(now()).unwrap_or(0);
    extract_quota_reset_unix_from_parts(
        receipt.http_diagnostic.as_ref(),
        receipt.stream_error_diagnostic.as_ref(),
        receipt.rate_limit.as_ref(),
        now_u64,
    )
}

static WORKSPACE_FAILOVER_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

fn workspace_failover_lock(root: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let map = WORKSPACE_FAILOVER_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(key, Arc::clone(&lock));
    lock
}

fn match_failed_direct_wire_pool_id(
    pools: &[crate::fabric::EnrolledPool],
    failed_surface: crate::fabric::PoolSurfaceKind,
    failed_endpoint: Option<&str>,
    failed_account_sha256: &str,
) -> Option<crate::fabric::QuotaPoolId> {
    use crate::fabric::{ConstitutionalRole, PoolSurfaceKind};
    let same_surface: Vec<&crate::fabric::EnrolledPool> = pools
        .iter()
        .filter(|p| {
            p.role == ConstitutionalRole::DirectWire
                && PoolSurfaceKind::from_slug(&p.surface) == Some(failed_surface)
        })
        .collect();
    if same_surface.is_empty() {
        return None;
    }
    if let Some(ep) = failed_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        let norm_failed = ep.trim_end_matches('/');
        if let Some(matched) = same_surface.iter().find(|p| {
            p.endpoint
                .as_deref()
                .map(|s| s.trim().trim_end_matches('/'))
                == Some(norm_failed)
        }) {
            return Some(matched.pool_id.clone());
        }
    }
    let prefix = failed_account_sha256
        .get(..12)
        .unwrap_or(failed_account_sha256);
    if !prefix.is_empty() {
        if let Some(matched) = same_surface
            .iter()
            .find(|p| p.pool_id.account_hash() == prefix)
        {
            return Some(matched.pool_id.clone());
        }
    }
    None
}

enum DirectWireFailoverAction {
    RetryOnNewProvider,
    Pause(String),
}

fn format_direct_wire_quota_exhausted_reason(
    resets_at_unix: Option<u64>,
    auto_failover_disabled: bool,
    clean_error: &str,
) -> String {
    let suffix = if auto_failover_disabled {
        "automatic DirectWire failover is disabled"
    } else {
        "no healthy live DirectWire fallback pool available"
    };
    if let Some(ts) = resets_at_unix {
        format!("direct_wire_quota_exhausted (resets_at_unix={ts}): {suffix}; {clean_error}")
    } else {
        format!("direct_wire_quota_exhausted: {suffix}; {clean_error}")
    }
}

fn is_billing_exhaustion_provider_error(
    error: &provider::ProviderError,
    clean_error: &str,
) -> bool {
    let mut http_status = None;
    if let provider::ProviderError::Attempt { receipt, .. } = error {
        http_status = receipt.http_status;
        if http_status == Some(402) {
            return true;
        }
        let diag_is_billing = |d: &provider::HttpErrorDiagnostic| -> bool {
            d.error_type == Some("billing_error")
                || d.error_code == Some("billing_error")
                || d.message.as_deref().is_some_and(|m| {
                    crate::fabric::is_billing_exhaustion_error(http_status, Some(m))
                })
        };
        if receipt.http_diagnostic.as_ref().is_some_and(diag_is_billing)
            || receipt
                .stream_error_diagnostic
                .as_ref()
                .is_some_and(diag_is_billing)
        {
            return true;
        }
        if receipt.stream_diagnostic.as_ref().is_some_and(|sd| {
            sd.remote_error_type == Some("billing_error")
                || sd.remote_error_code == Some("billing_error")
        }) {
            return true;
        }
    }
    crate::fabric::is_billing_exhaustion_error(http_status, Some(clean_error))
}

struct FailoverPersonaSnapshot {
    mode: provider::AccessMode,
    model: String,
    account_sha256: String,
    cfg_sha256: Option<String>,
    settings: provider::DirectSettings,
}

struct FailoverPrecheck {
    cfg: Config,
    current_provider: Option<FailoverPersonaSnapshot>,
    affected_actors: Vec<String>,
}

fn normalized_endpoint_for_mode(mode: provider::AccessMode, raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    match mode {
        provider::AccessMode::LocalLlm => {
            crate::local_llm::normalize_loopback_endpoint_base(trimmed)
                .ok()
                .or_else(|| Some(trimmed.to_owned()))
        }
        provider::AccessMode::ColabCli => {
            crate::colab_cli::normalize_colab_endpoint_base(trimmed)
                .ok()
                .or_else(|| Some(trimmed.to_owned()))
        }
        provider::AccessMode::RemoteEndpoint => {
            crate::provider::capability_probe::normalize_remote_endpoint_base(trimmed)
                .ok()
                .or_else(|| Some(trimmed.to_owned()))
        }
        _ => Some(trimmed.to_owned()),
    }
}

fn persona_affected_by_failed_surface(
    persona: &Persona,
    failed_mode: provider::AccessMode,
    failed_endpoint: Option<&str>,
    failed_account_sha256: &str,
    failed_cfg_sha256: Option<&str>,
) -> bool {
    if persona.lifecycle == "retired" {
        return false;
    }
    if matches!(
        (failed_cfg_sha256, persona.provider.configuration_sha256()),
        (Some(failed_sha), Ok(ref cur_sha)) if failed_sha == cur_sha
    ) {
        return true;
    }
    if persona.provider.mode != failed_mode {
        return false;
    }
    match failed_mode {
        provider::AccessMode::LocalLlm
        | provider::AccessMode::ColabCli
        | provider::AccessMode::RemoteEndpoint => {
            let failed_ep = normalized_endpoint_for_mode(failed_mode, failed_endpoint);
            let cur_ep =
                normalized_endpoint_for_mode(failed_mode, persona.provider.endpoint_url.as_deref());
            match (failed_ep, cur_ep) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
        }
        _ => {
            let failed_acct = failed_account_sha256.trim();
            let cur_acct = persona.provider.evidence.account_sha256.trim();
            failed_acct.is_empty() || cur_acct.is_empty() || failed_acct == cur_acct
        }
    }
}

fn select_multi_surface_failover_bindings(
    cfg: &Config,
    failed_settings: Option<&provider::DirectSettings>,
    registry: Option<&crate::fabric::FabricRegistry>,
    effective_strict: bool,
    now_ms: u64,
) -> Vec<(String, WorkspaceProviderBinding)> {
    let strategy = env_routing_strategy_override().unwrap_or_else(|| {
        registry
            .and_then(|reg| reg.get_routing_strategy().ok())
            .unwrap_or(crate::fabric::RoutingStrategy::StrictZeroRetention)
    });
    let now_unix = now_ms / 1000;
    let pools = registry
        .and_then(|reg| reg.list_pools().ok())
        .unwrap_or_default();
    let safety_map: std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    > = registry
        .and_then(|reg| reg.list_surface_safety(now_ms).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.surface, s))
        .collect();
    let installed_acp = provider::acp::list_installed_acp_brain_agents();
    let installed_acp_ids: Vec<&str> = installed_acp.iter().map(|d| d.id.as_str()).collect();
    let snapshot_for = |kind: crate::fabric::PoolSurfaceKind| {
        safety_map
            .get(&kind)
            .cloned()
            .or_else(|| registry.and_then(|reg| reg.surface_safety_snapshot(kind, None, now_ms).ok()))
    };

    let mut merged: Vec<(String, WorkspaceProviderBinding)> = Vec::new();
    let mut seen_keys = BTreeSet::<String>::new();
    let mut seen_identities = BTreeSet::<String>::new();

    for (key, binding) in &cfg.provider_bindings {
        seen_keys.insert(key.clone());
        seen_identities.insert(binding_canonical_identity(binding));
        merged.push((key.clone(), binding.clone()));
    }
    if let Some((key, binding)) = primary_binding_from_config(cfg) {
        let ident = binding_canonical_identity(&binding);
        if !seen_keys.contains(&key) && !seen_identities.contains(&ident) {
            seen_keys.insert(key.clone());
            seen_identities.insert(ident);
            merged.push((key, binding));
        }
    }
    if let Some(reg) = registry {
        for (key, binding) in
            super::connection::discover_elastic_bindings_from_fabric(cfg, reg, effective_strict)
        {
            let ident = binding_canonical_identity(&binding);
            if !seen_keys.contains(&key) && !seen_identities.contains(&ident) {
                seen_keys.insert(key.clone());
                seen_identities.insert(ident);
                merged.push((key, binding));
            }
        }
    }

    struct RankedFailoverBinding {
        key: String,
        binding: WorkspaceProviderBinding,
        tier: crate::fabric::PrivacyTier,
        momentarily_busy: bool,
        saturation: f64,
        headroom: f64,
        spacing_wait_ms: u64,
    }

    let mut ranked = Vec::new();
    for (key, binding) in merged {
        if effective_strict && !binding.is_confidential_safe() {
            continue;
        }
        if registry.is_none() && matches!(binding, WorkspaceProviderBinding::AcpCli(_)) {
            continue;
        }
        if failed_settings.is_some_and(|cur| binding_matches_current_settings(&binding, cur)) {
            continue;
        }
        if binding.validate().is_err() {
            continue;
        }
        let metrics = match &binding {
            WorkspaceProviderBinding::AcpCli(acp) => {
                let explicit = acp
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                    .and_then(crate::fabric::parse_installed_cli_acp_surface);
                if let Some(kind) = explicit {
                    if acp_surface_disabled_by_enrolled_pools(&pools, kind) {
                        continue;
                    }
                    let snap = snapshot_for(kind);
                    surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
                } else {
                    acp_auto_surface_metrics(&installed_acp_ids, &pools, &snapshot_for, now_unix)
                }
            }
            other => {
                let Some(kind) = binding_surface_kind(other) else {
                    continue;
                };
                let snap = snapshot_for(kind);
                surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
            }
        };
        if metrics.unavailable {
            continue;
        }
        let tier = binding.privacy_tier();
        ranked.push(RankedFailoverBinding {
            key,
            binding,
            tier,
            momentarily_busy: metrics.momentarily_busy,
            saturation: metrics.saturation,
            headroom: metrics.headroom,
            spacing_wait_ms: metrics.spacing_wait_ms,
        });
    }

    match strategy {
        crate::fabric::RoutingStrategy::MaxSubscriptionValue => {
            ranked.sort_by(|a, b| {
                max_subscription_value_tier_rank(a.tier)
                    .cmp(&max_subscription_value_tier_rank(b.tier))
                    .then_with(|| a.momentarily_busy.cmp(&b.momentarily_busy))
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        crate::fabric::RoutingStrategy::BalancedElastic => {
            ranked.sort_by(|a, b| {
                a.momentarily_busy
                    .cmp(&b.momentarily_busy)
                    .then_with(|| {
                        balanced_elastic_pressure(a.saturation, a.headroom)
                            .total_cmp(&balanced_elastic_pressure(b.saturation, b.headroom))
                    })
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| b.tier.cmp(&a.tier))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        crate::fabric::RoutingStrategy::StrictZeroRetention => {
            ranked.sort_by(|a, b| {
                b.tier
                    .cmp(&a.tier)
                    .then_with(|| a.momentarily_busy.cmp(&b.momentarily_busy))
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
    }

    ranked.into_iter().map(|c| (c.key, c.binding)).collect()
}

fn resolve_multi_surface_binding_settings_blocking(
    cfg: &Config,
    binding: &WorkspaceProviderBinding,
    effective_strict: bool,
) -> Option<provider::DirectSettings> {
    if (effective_strict && !binding.is_confidential_safe()) || binding.validate().is_err() {
        return None;
    }
    match binding {
        WorkspaceProviderBinding::Codex(route) => {
            let canon = route.clone().canonical().ok()?;
            canon.settings("gpt-5.4", "medium").ok()
        }
        WorkspaceProviderBinding::PlatformKeyFile { path } => {
            let canon = super::platform_key::canonical(path, &cfg.working_directory).ok()?;
            super::platform_key::settings(&canon, "gpt-5.4", "default").ok()
        }
        WorkspaceProviderBinding::OpenRouterKeyFile { path } => {
            let canon = super::platform_key::canonical(path, &cfg.working_directory).ok()?;
            super::platform_key::settings_for_mode(
                provider::AccessMode::OpenRouterApiKey,
                &canon,
                "openai/gpt-5.4",
                "default",
            )
            .ok()
        }
        WorkspaceProviderBinding::AnthropicKeyFile { path } => {
            let canon = super::platform_key::canonical(path, &cfg.working_directory).ok()?;
            super::platform_key::settings_for_mode(
                provider::AccessMode::AnthropicApiKey,
                &canon,
                "claude-sonnet-4-5",
                "default",
            )
            .ok()
        }
        WorkspaceProviderBinding::GeminiKeyFile { path } => {
            let canon = super::platform_key::canonical(path, &cfg.working_directory).ok()?;
            super::platform_key::settings_for_mode(
                provider::AccessMode::GeminiApiKey,
                &canon,
                "gemini-2.5-flash",
                "default",
            )
            .ok()
        }
        WorkspaceProviderBinding::ApiKeyEnv { mode, env, model } => {
            let env_name = env.trim();
            let secret_val = std::env::var(env_name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())?;
            let account_sha256 = crate::store::sha256_bytes(secret_val.as_bytes());
            let default_model = match mode {
                provider::AccessMode::PlatformApiKey => "gpt-5.4",
                provider::AccessMode::OpenRouterApiKey => "openai/gpt-5.4",
                provider::AccessMode::AnthropicApiKey => "claude-sonnet-4-5",
                provider::AccessMode::GeminiApiKey => "gemini-2.5-flash",
                provider::AccessMode::OpenCodeApiKey => "default",
                _ => return None,
            };
            let resolved_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                .unwrap_or(default_model);
            match mode {
                provider::AccessMode::AnthropicApiKey => {
                    provider::DirectSettings::anthropic_api_key(
                        resolved_model,
                        "default",
                        env_name,
                        &account_sha256,
                    )
                    .ok()
                }
                provider::AccessMode::GeminiApiKey => provider::DirectSettings::gemini_api_key(
                    resolved_model,
                    "default",
                    env_name,
                    &account_sha256,
                )
                .ok(),
                provider::AccessMode::PlatformApiKey
                | provider::AccessMode::OpenRouterApiKey
                | provider::AccessMode::OpenCodeApiKey => {
                    let key_ref = provider::SecretReference {
                        env: env_name.to_owned(),
                    };
                    let settings = provider::DirectSettings {
                        mode: *mode,
                        model: resolved_model.to_owned(),
                        effort: "default".to_owned(),
                        max_output_tokens: None,
                        endpoint_url: None,
                        acp_agent: None,
                        custom_headers: Default::default(),
                        credentials: provider::CredentialReference::ApiKey {
                            key_env: key_ref.clone(),
                            account_env: key_ref.clone(),
                        },
                        evidence: provider::CapabilityEvidence {
                            mode: *mode,
                            model: resolved_model.to_owned(),
                            efforts: Default::default(),
                            account_env: provider::AccountBindingReference::Environment(key_ref),
                            account_sha256,
                            transport_profile: mode.profile().to_owned(),
                            catalog_evidence_sha256: None,
                            structured_output_evidence_sha256: None,
                        },
                    };
                    settings.validate().ok()?;
                    Some(settings)
                }
                _ => None,
            }
        }
        WorkspaceProviderBinding::LocalLlm(local) => {
            let mut norm = local.clone();
            norm.normalize();
            let ep = crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok()?;
            let status = crate::local_llm::runtime::probe_server_blocking(&ep);
            if !status.healthy {
                return None;
            }
            let model = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    status
                        .served_models
                        .iter()
                        .map(String::as_str)
                        .map(str::trim)
                        .find(|s| !s.is_empty())
                })?;
            provider::DirectSettings::local_llm(&ep, model, "default").ok()
        }
        WorkspaceProviderBinding::ColabCli(colab) => {
            let mut norm = colab.clone();
            norm.normalize();
            let ep = crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base).ok()?;
            let status = crate::colab_cli::runtime::probe_colab_server_blocking(&ep);
            if !(status.healthy || status.busy_but_alive) {
                return None;
            }
            let model = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    status
                        .served_models
                        .iter()
                        .map(String::as_str)
                        .map(str::trim)
                        .find(|s| !s.is_empty())
                })?;
            provider::DirectSettings::colab_cli(&ep, model, "default").ok()
        }
        WorkspaceProviderBinding::AcpCli(acp) => {
            let agent = acp
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("auto");
            let model = acp
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let s = provider::DirectSettings::acp(agent, model);
            s.validate().ok()?;
            Some(s)
        }
        WorkspaceProviderBinding::RemoteEndpoint(_) => None,
    }
}

fn actor_has_active_assessment_outbox(db: &rusqlite::Connection, actor: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1
            FROM outbox o
            JOIN objects obj ON obj.digest = o.operation
            WHERE o.actor = ?1
              AND o.state IN ('pending', 'dispatched')
              AND json_valid(CAST(obj.bytes AS TEXT))
              AND json_extract(CAST(obj.bytes AS TEXT), '$.tool') = 'persona.assess'
        )",
    )?;
    Ok(stmt.query_row([actor], |r| r.get(0))?)
}

fn load_persona_model_package(
    db: &rusqlite::Connection,
    actor: &str,
) -> Result<Option<ModelPackage>> {
    let Some(rec) = store::head(db, "persona", actor)? else {
        return Ok(None);
    };
    let persona: Persona = serde_json::from_value(rec.body)?;
    let Some(digest) = persona.model.as_deref() else {
        return Ok(None);
    };
    Ok(Some(store::object::<ModelPackage>(db, digest)?))
}

fn verify_organ_switch_invariance_opt(
    before: Option<&ModelPackage>,
    after: Option<&ModelPackage>,
) -> Result<()> {
    match (before, after) {
        (Some(b), Some(a)) => {
            let contract = FeatureContract::standard();
            super::homeostasis::HomeostasisMonitor::verify_organ_switch_invariance(
                b, a, &contract,
            )
            .map(|_| ())
            .map_err(failure)
        }
        (None, None) => Ok(()),
        _ => Err(failure(
            "organ switch unexpectedly added or removed the persona's active numerical model",
        )),
    }
}

struct MultiSurfaceFailoverCommit {
    affected_actors: Vec<String>,
    binding_key: String,
    binding: WorkspaceProviderBinding,
    next_settings: provider::DirectSettings,
    failed_invocation: String,
    failed_receipt: String,
    resets_at_unix: Option<u64>,
    effective_strict: bool,
}

async fn commit_multi_surface_failover_tx(
    store: &mut AsyncStore,
    commit: MultiSurfaceFailoverCommit,
) -> Result<Option<super::connection::DirectWireFailoverOutcome>> {
    store
        .retry_busy_tx(move |db| {
            let cfg_rec = store::required(db, "config", "runtime")?;
            let mut live_cfg: Config = serde_json::from_value(cfg_rec.body)?;
            if live_cfg.auto_direct_wire_failover_disabled {
                return Ok(None);
            }
            if (live_cfg.confidential_workspace || commit.effective_strict)
                && !commit.binding.is_confidential_safe()
            {
                return Ok(None);
            }
            let cfg_handle = if commit.binding_key.starts_with("fabric:")
                && !live_cfg.provider_bindings.contains_key(&commit.binding_key)
            {
                live_cfg
                    .provider_bindings
                    .insert(commit.binding_key.clone(), commit.binding.clone());
                live_cfg.validate_route_exclusivity()?;
                store::write(
                    db,
                    "config",
                    "runtime",
                    cfg_rec.reference.revision,
                    &live_cfg,
                    None,
                )?
                .handle()
            } else {
                cfg_rec.reference.handle()
            };
            let participations = store::list(db, "participation")?;
            let mut personas_changed = 0usize;
            for actor_id in &commit.affected_actors {
                if actor_has_active_assessment_outbox(db, actor_id)? {
                    continue;
                }
                let Some(record) = store::head(db, "persona", actor_id)? else {
                    continue;
                };
                let mut p: Persona = serde_json::from_value(record.body)?;
                if p.lifecycle == "retired" {
                    continue;
                }
                if matches!(
                    (
                        p.provider.configuration_sha256().ok(),
                        commit.next_settings.configuration_sha256().ok(),
                    ),
                    (Some(a), Some(b)) if a == b
                ) {
                    continue;
                }
                let before_model_pkg = p
                    .model
                    .as_deref()
                    .map(|digest| store::object::<ModelPackage>(db, digest))
                    .transpose()?;
                let previous_mode = p.provider.mode;
                let previous_model = p.provider.model.clone();
                let previous_effort = p.provider.effort.clone();
                let previous_transport_profile = p.provider.evidence.transport_profile.clone();
                let previous_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
                    crate::secret_hygiene::strip_url_userinfo(raw)
                        .unwrap_or_else(|| raw.to_owned())
                });
                let previous_acp_agent = p.provider.acp_agent.clone();
                let previous_account_sha256 = p.provider.evidence.account_sha256.clone();
                p.provider = commit.next_settings.clone();
                let source = record.reference;
                let new_ref = store::write(db, "persona", &source.id, source.revision, &p, None)?;
                let after_model_pkg = load_persona_model_package(db, &p.id)?;
                verify_organ_switch_invariance_opt(
                    before_model_pkg.as_ref(),
                    after_model_pkg.as_ref(),
                )?;
                let selected_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
                    crate::secret_hygiene::strip_url_userinfo(raw)
                        .unwrap_or_else(|| raw.to_owned())
                });
                let config_record = json!({
                    "operator": "runtime_failover",
                    "persona": p.id,
                    "reason": "direct_wire_quota_exhausted",
                    "workspace_connection": &commit.binding_key,
                    "binding_key": &commit.binding_key,
                    "failed_invocation": &commit.failed_invocation,
                    "failed_receipt": &commit.failed_receipt,
                    "resets_at_unix": commit.resets_at_unix,
                    "previous": {
                        "mode": previous_mode,
                        "transport_profile": previous_transport_profile,
                        "model": previous_model,
                        "effort": previous_effort,
                        "endpoint_url": previous_endpoint_url,
                        "acp_agent": previous_acp_agent,
                        "account_sha256": previous_account_sha256,
                    },
                    "selected": {
                        "mode": p.provider.mode,
                        "transport_profile": p.provider.evidence.transport_profile,
                        "model": p.provider.model,
                        "effort": p.provider.effort,
                        "endpoint_url": selected_endpoint_url,
                        "acp_agent": p.provider.acp_agent,
                        "account_sha256": p.provider.evidence.account_sha256,
                    },
                    "prior_configuration": source.handle(),
                    "configuration": new_ref.handle(),
                    "character_epoch": p.epoch,
                    "character_package": p.model,
                    "inference_started": false,
                    "stopped_participations_resumed": false,
                    "character_weights_unchanged": true,
                    "fresh_live_proof_required": true,
                });
                store::write(
                    db,
                    "configuration_change",
                    &super::id("configuration")?,
                    0,
                    &config_record,
                    None,
                )?;
                let mut emitted = false;
                for part in participations
                    .iter()
                    .filter(|part| part.body["persona"] == p.id)
                {
                    store::event(
                        db,
                        part.body["work"]
                            .as_str()
                            .ok_or_else(|| failure("Missing activity"))?,
                        "runtime_failover",
                        &p.id,
                        "configuration_changed",
                        &config_record,
                        None,
                    )?;
                    emitted = true;
                }
                if !emitted {
                    store::event(
                        db,
                        "",
                        "runtime_failover",
                        &p.id,
                        "configuration_changed",
                        &config_record,
                        None,
                    )?;
                }
                personas_changed += 1;
            }
            if personas_changed == 0 {
                return Ok(None);
            }
            let configuration_sha256 = commit.next_settings.configuration_sha256()?;
            let surface = access_mode_surface_slug(commit.next_settings.mode).to_owned();
            Ok(Some(super::connection::DirectWireFailoverOutcome {
                pool_id: commit.binding_key.clone(),
                surface,
                workspace_connection: "multi_surface_binding",
                mode: commit.next_settings.mode,
                transport_profile: commit.next_settings.evidence.transport_profile.clone(),
                model: commit.next_settings.model.clone(),
                effort: commit.next_settings.effort.clone(),
                account_sha256: commit.next_settings.evidence.account_sha256.clone(),
                configuration_sha256,
                personas_changed,
                detail: json!({
                    "changed": true,
                    "config": cfg_handle,
                    "binding_key": &commit.binding_key,
                }),
            }))
        })
        .await
}

#[allow(clippy::too_many_arguments)]
async fn attempt_direct_wire_quota_failover(
    store: &mut AsyncStore,
    root: &Path,
    work: &str,
    actor: &str,
    failed_invocation: &str,
    failed_receipt: &str,
    failed_cfg_sha256: Option<&str>,
    failed_mode: provider::AccessMode,
    failed_endpoint: Option<&str>,
    failed_account_sha256: &str,
    error: &provider::ProviderError,
    clean_error: &str,
) -> Result<DirectWireFailoverAction> {
    let resets_at_unix = extract_quota_reset_unix(error);
    let failed_surface = access_mode_pool_surface(failed_mode);
    let now_u64 = u64::try_from(now()).unwrap_or(0);
    let broker_resets_at_unix = if is_billing_exhaustion_provider_error(error, clean_error) {
        let floor = now_u64.saturating_add(crate::fabric::BILLING_EXHAUSTION_COOLDOWN_SECS);
        Some(resets_at_unix.map_or(floor, |ts| ts.max(floor)))
    } else {
        resets_at_unix
    };

    // Serialize failover per workspace so when concurrent personas hit 429
    // `insufficient_quota` together, ONLY the first persona executes the atomic
    // rebind while the rest observe the updated `configuration_sha256` and retry
    // immediately on the new live DirectWire provider.
    let failover_lock = workspace_failover_lock(root);
    let _failover_guard = failover_lock.lock().await;

    // Phase 1: Re-read fresh workspace config and affected personas without holding
    // `WORKSPACE_DB_WRITE_LOCKS`.
    let actor_check = actor.to_owned();
    let failed_ep_check = failed_endpoint.map(str::to_owned);
    let failed_acct_check = failed_account_sha256.to_owned();
    let failed_sha_check = failed_cfg_sha256.map(str::to_owned);
    let precheck = store
        .retry_busy(move |s| -> Result<FailoverPrecheck> {
            let fresh_cfg = config(s)?;
            let current_provider = match store::head(&s.db, "persona", &actor_check)? {
                Some(rec) => {
                    let p: Persona = serde_json::from_value(rec.body)?;
                    let cfg_sha = p.provider.configuration_sha256().ok();
                    Some(FailoverPersonaSnapshot {
                        mode: p.provider.mode,
                        model: p.provider.model.clone(),
                        account_sha256: p.provider.evidence.account_sha256.clone(),
                        cfg_sha256: cfg_sha,
                        settings: p.provider,
                    })
                }
                None => None,
            };
            let mut affected_actors = Vec::new();
            if fresh_cfg.is_multi_surface() {
                if !actor_has_active_assessment_outbox(&s.db, &actor_check)? {
                    affected_actors.push(actor_check.clone());
                }
                for rec in store::list(&s.db, "persona")? {
                    let Ok(p) = serde_json::from_value::<Persona>(rec.body) else {
                        continue;
                    };
                    if p.id != actor_check
                        && !actor_has_active_assessment_outbox(&s.db, &p.id)?
                        && persona_affected_by_failed_surface(
                            &p,
                            failed_mode,
                            failed_ep_check.as_deref(),
                            &failed_acct_check,
                            failed_sha_check.as_deref(),
                        )
                    {
                        affected_actors.push(p.id);
                    }
                }
            }
            Ok(FailoverPrecheck {
                cfg: fresh_cfg,
                current_provider,
                affected_actors,
            })
        })
        .await?;

    let fresh_cfg = precheck.cfg;
    let current_provider = precheck.current_provider;
    let affected_actors = precheck.affected_actors;

    if let Some(cur) = current_provider.as_ref().filter(|cur| {
        match (failed_cfg_sha256, cur.cfg_sha256.as_deref()) {
            (Some(old), Some(new)) => old != new,
            _ => cur.mode != failed_mode || cur.account_sha256 != failed_account_sha256,
        }
    }) {
        emit_runner_jsonl(json!({
            "event": "direct_wire_failover_reused",
            "work": work,
            "actor": actor,
            "failed_invocation": failed_invocation,
            "failed_receipt": failed_receipt,
            "previous_mode": failed_mode,
            "selected_mode": cur.mode,
            "selected_model": cur.model,
            "selected_configuration_sha256": cur.cfg_sha256,
        }));
        notify_workspace_wakeup(root);
        return Ok(DirectWireFailoverAction::RetryOnNewProvider);
    }

    // Phase 2: Open `FabricRegistry` ONCE outside `WORKSPACE_DB_WRITE_LOCKS`,
    // enforce fail-closed `StrictZeroRetention`, record exhaustion in the broker,
    // and plan failover candidates.
    struct FailoverRegistryPlan {
        confidential_workspace: bool,
        direct_wire_candidates: Vec<crate::fabric::EnrolledPool>,
        multi_surface_bindings: Vec<(String, WorkspaceProviderBinding)>,
        acp_fallback_healthy: bool,
    }

    let cfg_for_plan = fresh_cfg.clone();
    let failed_settings_for_plan = current_provider.as_ref().map(|c| c.settings.clone());
    let failed_ep_plan = failed_endpoint.map(str::to_owned);
    let failed_acct_plan = failed_account_sha256.to_owned();
    let plan = tokio::task::spawn_blocking(move || -> FailoverRegistryPlan {
        let registry = crate::fabric::FabricRegistry::open_default().ok();
        let confidential_workspace =
            effective_strict_zero_retention(&cfg_for_plan, registry.as_ref());
        let direct_wire_candidates = if let Some(ref reg) = registry {
            let failed_pool_id = failed_surface.and_then(|surface| {
                reg.list_pools().ok().and_then(|pools| {
                    match_failed_direct_wire_pool_id(
                        &pools,
                        surface,
                        failed_ep_plan.as_deref(),
                        &failed_acct_plan,
                    )
                })
            });
            let broker = crate::fabric::FabricFailoverBroker::new(reg);
            broker
                .record_quota_exhausted_and_select_next(
                    failed_pool_id.as_ref(),
                    failed_surface,
                    broker_resets_at_unix,
                    confidential_workspace,
                    now_u64,
                )
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let multi_surface_bindings = if cfg_for_plan.is_multi_surface() {
            select_multi_surface_failover_bindings(
                &cfg_for_plan,
                failed_settings_for_plan.as_ref(),
                registry.as_ref(),
                confidential_workspace,
                now_unix_ms(),
            )
        } else {
            Vec::new()
        };
        // Fail CLOSED on ACP fallback whenever strict zero-retention is active OR
        // `FabricRegistry::open_default()` could not open `fabric.sqlite`.
        let acp_fallback_healthy = if confidential_workspace
            || failed_mode == provider::AccessMode::Acp
        {
            false
        } else if let Some(ref reg) = registry {
            let installed_acp = provider::acp::list_installed_acp_brain_agents();
            if installed_acp.is_empty() {
                false
            } else {
                let installed_slugs: Vec<&str> =
                    installed_acp.iter().map(|desc| desc.id.as_str()).collect();
                let has_custom_acp = installed_acp.iter().any(|desc| {
                    crate::fabric::parse_installed_cli_acp_surface(&desc.id).is_none()
                });
                if reg
                    .select_best_acp_fallback_surface_for_installed(
                        &installed_slugs,
                        confidential_workspace,
                    )
                    .is_some()
                    || has_custom_acp
                {
                    true
                } else {
                    let now_ms = now_unix_ms();
                    let now_snap_unix = now_ms / 1000;
                    let pools = reg.list_pools().unwrap_or_default();
                    let safety_map: std::collections::BTreeMap<
                        crate::fabric::PoolSurfaceKind,
                        crate::fabric::SurfaceSafetySnapshot,
                    > = reg
                        .list_surface_safety(now_ms)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| (s.surface, s))
                        .collect();
                    let snapshot_for = |kind: crate::fabric::PoolSurfaceKind| {
                        safety_map
                            .get(&kind)
                            .cloned()
                            .or_else(|| reg.surface_safety_snapshot(kind, None, now_ms).ok())
                    };
                    !acp_auto_surface_metrics(
                        &installed_slugs,
                        &pools,
                        &snapshot_for,
                        now_snap_unix,
                    )
                    .unavailable
                }
            }
        } else {
            false
        };
        FailoverRegistryPlan {
            confidential_workspace,
            direct_wire_candidates,
            multi_surface_bindings,
            acp_fallback_healthy,
        }
    })
    .await
    .map_err(|e| failure(format!("DirectWire failover registry plan task failed: {e}")))?;

    let confidential_workspace = plan.confidential_workspace;
    if fresh_cfg.auto_direct_wire_failover_disabled {
        emit_runner_jsonl(json!({
            "event": "direct_wire_quota_exhausted",
            "work": work,
            "actor": actor,
            "invocation": failed_invocation,
            "failed_receipt": failed_receipt,
            "mode": failed_mode,
            "resets_at_unix": resets_at_unix,
            "confidential_workspace": confidential_workspace,
            "auto_failover_disabled": true,
            "fallback_available": false,
        }));
        return Ok(DirectWireFailoverAction::Pause(
            format_direct_wire_quota_exhausted_reason(resets_at_unix, true, clean_error),
        ));
    }

    enum FailoverWriteOutcome {
        Rebound(super::connection::DirectWireFailoverOutcome),
        AlreadyRebound {
            mode: provider::AccessMode,
            model: String,
            cfg_sha: Option<String>,
        },
        Disabled {
            confidential_workspace: bool,
        },
        Exhausted {
            confidential_workspace: bool,
        },
    }

    // Phase 3: Re-verify fresh config & execute candidate probes/rebinds WITHOUT
    // holding `WORKSPACE_DB_WRITE_LOCKS` across network HTTP probes.
    let outcome = if fresh_cfg.is_multi_surface() {
        let mut selected_outcome: Option<FailoverWriteOutcome> = None;
        if fresh_cfg.elastic_pool_routing {
            for (binding_key, binding) in plan.multi_surface_bindings {
                if confidential_workspace && !binding.is_confidential_safe() {
                    continue;
                }
                let actor_owned = actor.to_owned();
                let key_owned = binding_key.clone();
                let binding_owned = binding.clone();
                match store
                    .retry_busy(move |s| {
                        if actor_has_active_assessment_outbox(&s.db, &actor_owned)? {
                            return Ok(None);
                        }
                        let before_pkg = load_persona_model_package(&s.db, &actor_owned)?;
                        let res = super::connection::bind_single_persona_elastic_route(
                            s,
                            &actor_owned,
                            &key_owned,
                            &binding_owned,
                            "direct_wire_quota_exhausted",
                        )?;
                        if res.is_some() {
                            let after_pkg = load_persona_model_package(&s.db, &actor_owned)?;
                            verify_organ_switch_invariance_opt(
                                before_pkg.as_ref(),
                                after_pkg.as_ref(),
                            )?;
                        }
                        Ok(res)
                    })
                    .await
                {
                    Ok(Some(first_outcome)) => {
                        let mut personas_changed = 1usize;
                        for other_actor in affected_actors.iter().filter(|id| id.as_str() != actor) {
                            let other_owned = other_actor.clone();
                            let key_other = binding_key.clone();
                            let binding_other = binding.clone();
                            if let Ok(Some(_)) = store
                                .retry_busy(move |s| {
                                    if actor_has_active_assessment_outbox(&s.db, &other_owned)? {
                                        return Ok(None);
                                    }
                                    let before_pkg =
                                        load_persona_model_package(&s.db, &other_owned)?;
                                    let res = super::connection::bind_single_persona_elastic_route(
                                        s,
                                        &other_owned,
                                        &key_other,
                                        &binding_other,
                                        "direct_wire_quota_exhausted",
                                    )?;
                                    if res.is_some() {
                                        let after_pkg =
                                            load_persona_model_package(&s.db, &other_owned)?;
                                        verify_organ_switch_invariance_opt(
                                            before_pkg.as_ref(),
                                            after_pkg.as_ref(),
                                        )?;
                                    }
                                    Ok(res)
                                })
                                .await
                            {
                                personas_changed += 1;
                            }
                        }
                        let surface =
                            access_mode_surface_slug(first_outcome.selected.mode).to_owned();
                        selected_outcome = Some(FailoverWriteOutcome::Rebound(
                            super::connection::DirectWireFailoverOutcome {
                                pool_id: first_outcome.binding_key.clone(),
                                surface,
                                workspace_connection: "multi_surface_binding",
                                mode: first_outcome.selected.mode,
                                transport_profile: first_outcome
                                    .selected
                                    .evidence
                                    .transport_profile
                                    .clone(),
                                model: first_outcome.selected.model.clone(),
                                effort: first_outcome.selected.effort.clone(),
                                account_sha256: first_outcome
                                    .selected
                                    .evidence
                                    .account_sha256
                                    .clone(),
                                configuration_sha256: first_outcome.configuration_sha256,
                                personas_changed,
                                detail: json!({
                                    "changed": true,
                                    "config": Value::Null,
                                    "binding_key": first_outcome.binding_key,
                                }),
                            },
                        ));
                        break;
                    }
                    Ok(None) => continue,
                    Err(err) if is_transient_sqlite_busy(&err) => return Err(err),
                    Err(err) => {
                        emit_runner_jsonl(json!({
                            "event": "direct_wire_failover_candidate_skipped",
                            "work": work,
                            "actor": actor,
                            "failed_invocation": failed_invocation,
                            "candidate_pool_id": binding_key,
                            "candidate_surface": access_mode_surface_slug(binding.access_mode()),
                            "error": sanitize_user_facing_error(&err.to_string()),
                        }));
                        continue;
                    }
                }
            }
        } else {
            for (binding_key, binding) in plan.multi_surface_bindings {
                if confidential_workspace && !binding.is_confidential_safe() {
                    continue;
                }
                let cfg_probe = fresh_cfg.clone();
                let binding_probe = binding.clone();
                let resolved = tokio::task::spawn_blocking(move || {
                    resolve_multi_surface_binding_settings_blocking(
                        &cfg_probe,
                        &binding_probe,
                        confidential_workspace,
                    )
                })
                .await
                .ok()
                .flatten();
                let Some(next_settings) = resolved else {
                    continue;
                };
                match commit_multi_surface_failover_tx(
                    store,
                    MultiSurfaceFailoverCommit {
                        affected_actors: affected_actors.clone(),
                        binding_key: binding_key.clone(),
                        binding: binding.clone(),
                        next_settings,
                        failed_invocation: failed_invocation.to_owned(),
                        failed_receipt: failed_receipt.to_owned(),
                        resets_at_unix,
                        effective_strict: confidential_workspace,
                    },
                )
                .await
                {
                    Ok(Some(rebound)) => {
                        selected_outcome = Some(FailoverWriteOutcome::Rebound(rebound));
                        break;
                    }
                    Ok(None) => continue,
                    Err(err) if is_transient_sqlite_busy(&err) => return Err(err),
                    Err(err) => {
                        emit_runner_jsonl(json!({
                            "event": "direct_wire_failover_candidate_skipped",
                            "work": work,
                            "actor": actor,
                            "failed_invocation": failed_invocation,
                            "candidate_pool_id": binding_key,
                            "candidate_surface": access_mode_surface_slug(binding.access_mode()),
                            "error": sanitize_user_facing_error(&err.to_string()),
                        }));
                        continue;
                    }
                }
            }
        }
        selected_outcome.unwrap_or(FailoverWriteOutcome::Exhausted {
            confidential_workspace,
        })
    } else {
        // Single-surface workspace: run candidate HTTP probes + failover rebind via
        // `store.retry_busy(...)` so `WORKSPACE_DB_WRITE_LOCKS` is never held across
        // network probes; each failover helper commits atomically in SQLite `BEGIN IMMEDIATE`.
        let actor_recheck = actor.to_owned();
        let failed_sha_recheck = failed_cfg_sha256.map(str::to_owned);
        let failed_acct_recheck = failed_account_sha256.to_owned();
        let pre_write_check: Option<FailoverWriteOutcome> = store
            .retry_busy(move |s| -> Result<Option<FailoverWriteOutcome>> {
                let latest_cfg = config(s)?;
                let latest_conf = latest_cfg.confidential_workspace || confidential_workspace;
                if latest_cfg.auto_direct_wire_failover_disabled {
                    return Ok(Some(FailoverWriteOutcome::Disabled {
                        confidential_workspace: latest_conf,
                    }));
                }
                if let Some(rec) = store::head(&s.db, "persona", &actor_recheck)? {
                    let p: Persona = serde_json::from_value(rec.body)?;
                    let cur_cfg_sha = p.provider.configuration_sha256().ok();
                    let already = match (failed_sha_recheck.as_deref(), cur_cfg_sha.as_deref()) {
                        (Some(old), Some(new)) => old != new,
                        _ => {
                            p.provider.mode != failed_mode
                                || p.provider.evidence.account_sha256 != failed_acct_recheck
                        }
                    };
                    if already {
                        return Ok(Some(FailoverWriteOutcome::AlreadyRebound {
                            mode: p.provider.mode,
                            model: p.provider.model,
                            cfg_sha: cur_cfg_sha,
                        }));
                    }
                }
                Ok(None)
            })
            .await?;

        if let Some(early) = pre_write_check {
            early
        } else {
            let before_models: Vec<(String, Option<ModelPackage>)> = store
                .retry_busy(|s| -> Result<_> {
                    let mut out = Vec::new();
                    for rec in store::list(&s.db, "persona")? {
                        let Ok(p) = serde_json::from_value::<Persona>(rec.body) else {
                            continue;
                        };
                        if p.lifecycle == "retired" {
                            continue;
                        }
                        let pkg = p
                            .model
                            .as_deref()
                            .map(|d| store::object::<ModelPackage>(&s.db, d))
                            .transpose()?;
                        out.push((p.id, pkg));
                    }
                    Ok(out)
                })
                .await
                .unwrap_or_default();
            let mut single_outcome: Option<FailoverWriteOutcome> = None;
            for candidate in plan.direct_wire_candidates {
                let root_c = root.to_path_buf();
                let cand_c = candidate.clone();
                let inv_c = failed_invocation.to_owned();
                let rcpt_c = failed_receipt.to_owned();
                let before_check = before_models.clone();
                match store
                    .retry_busy(move |s| {
                        let res = super::connection::failover_to_direct_wire_pool(
                            s,
                            &root_c,
                            &cand_c,
                            &inv_c,
                            &rcpt_c,
                            resets_at_unix,
                        )?;
                        if res.is_some() {
                            for (pid, before_pkg) in &before_check {
                                let after_pkg = load_persona_model_package(&s.db, pid)?;
                                verify_organ_switch_invariance_opt(
                                    before_pkg.as_ref(),
                                    after_pkg.as_ref(),
                                )?;
                            }
                        }
                        Ok(res)
                    })
                    .await
                {
                    Ok(Some(rebound)) => {
                        single_outcome = Some(FailoverWriteOutcome::Rebound(rebound));
                        break;
                    }
                    Ok(None) => continue,
                    Err(err) if is_transient_sqlite_busy(&err) => return Err(err),
                    Err(err) => {
                        emit_runner_jsonl(json!({
                            "event": "direct_wire_failover_candidate_skipped",
                            "work": work,
                            "actor": actor,
                            "failed_invocation": failed_invocation,
                            "candidate_pool_id": candidate.pool_id.as_str(),
                            "candidate_surface": &candidate.surface,
                            "error": sanitize_user_facing_error(&err.to_string()),
                        }));
                        continue;
                    }
                }
            }
            if let Some(rebound) = single_outcome {
                rebound
            } else {
                let (post_confidential, post_disabled) = store
                    .retry_busy(move |s| match config(s) {
                        Ok(post_cfg) => Ok((
                            post_cfg.confidential_workspace || confidential_workspace,
                            post_cfg.auto_direct_wire_failover_disabled,
                        )),
                        Err(_) => Ok((confidential_workspace, false)),
                    })
                    .await?;
                if post_disabled {
                    single_outcome = Some(FailoverWriteOutcome::Disabled {
                        confidential_workspace: post_confidential,
                    });
                } else if !post_confidential && plan.acp_fallback_healthy {
                    let root_c = root.to_path_buf();
                    let work_c = work.to_owned();
                    let inv_c = failed_invocation.to_owned();
                    let rcpt_c = failed_receipt.to_owned();
                    let before_check = before_models.clone();
                    match store
                        .retry_busy(move |s| {
                            let res = super::connection::failover_to_acp(
                                s,
                                &root_c,
                                &work_c,
                                Some("auto"),
                                &inv_c,
                                &rcpt_c,
                                resets_at_unix,
                            )?;
                            if res.is_some() {
                                for (pid, before_pkg) in &before_check {
                                    let after_pkg = load_persona_model_package(&s.db, pid)?;
                                    verify_organ_switch_invariance_opt(
                                        before_pkg.as_ref(),
                                        after_pkg.as_ref(),
                                    )?;
                                }
                            }
                            Ok(res)
                        })
                        .await
                    {
                        Ok(Some(rebound)) => {
                            single_outcome = Some(FailoverWriteOutcome::Rebound(rebound));
                        }
                        Ok(None) => {}
                        Err(err) if is_transient_sqlite_busy(&err) => return Err(err),
                        Err(err) => {
                            emit_runner_jsonl(json!({
                                "event": "direct_wire_failover_candidate_skipped",
                                "work": work,
                                "actor": actor,
                                "failed_invocation": failed_invocation,
                                "candidate_pool_id": "acp:auto",
                                "candidate_surface": "acp",
                                "error": sanitize_user_facing_error(&err.to_string()),
                            }));
                        }
                    }
                }
                single_outcome.unwrap_or(FailoverWriteOutcome::Exhausted {
                    confidential_workspace: post_confidential,
                })
            }
        }
    };

    match outcome {
        FailoverWriteOutcome::Rebound(rebound) => {
            emit_runner_jsonl(json!({
                "event": "direct_wire_failover_rebound",
                "work": work,
                "actor": actor,
                "failed_invocation": failed_invocation,
                "failed_receipt": failed_receipt,
                "resets_at_unix": resets_at_unix,
                "previous_mode": failed_mode,
                "target_pool_id": rebound.pool_id,
                "target_surface": rebound.surface,
                "workspace_connection": rebound.workspace_connection,
                "selected_mode": rebound.mode,
                "selected_transport_profile": rebound.transport_profile,
                "selected_model": rebound.model,
                "selected_effort": rebound.effort,
                "selected_account_sha256": rebound.account_sha256,
                "selected_configuration_sha256": rebound.configuration_sha256,
                "personas_changed": rebound.personas_changed,
                "config": rebound.detail["config"],
            }));
            notify_workspace_wakeup(root);
            Ok(DirectWireFailoverAction::RetryOnNewProvider)
        }
        FailoverWriteOutcome::AlreadyRebound {
            mode,
            model,
            cfg_sha,
        } => {
            emit_runner_jsonl(json!({
                "event": "direct_wire_failover_reused",
                "work": work,
                "actor": actor,
                "failed_invocation": failed_invocation,
                "failed_receipt": failed_receipt,
                "previous_mode": failed_mode,
                "selected_mode": mode,
                "selected_model": model,
                "selected_configuration_sha256": cfg_sha,
            }));
            notify_workspace_wakeup(root);
            Ok(DirectWireFailoverAction::RetryOnNewProvider)
        }
        FailoverWriteOutcome::Disabled {
            confidential_workspace,
        } => {
            emit_runner_jsonl(json!({
                "event": "direct_wire_quota_exhausted",
                "work": work,
                "actor": actor,
                "invocation": failed_invocation,
                "failed_receipt": failed_receipt,
                "mode": failed_mode,
                "resets_at_unix": resets_at_unix,
                "confidential_workspace": confidential_workspace,
                "auto_failover_disabled": true,
                "fallback_available": false,
            }));
            Ok(DirectWireFailoverAction::Pause(
                format_direct_wire_quota_exhausted_reason(resets_at_unix, true, clean_error),
            ))
        }
        FailoverWriteOutcome::Exhausted {
            confidential_workspace,
        } => {
            emit_runner_jsonl(json!({
                "event": "direct_wire_quota_exhausted",
                "work": work,
                "actor": actor,
                "invocation": failed_invocation,
                "failed_receipt": failed_receipt,
                "mode": failed_mode,
                "resets_at_unix": resets_at_unix,
                "confidential_workspace": confidential_workspace,
                "auto_failover_disabled": false,
                "fallback_available": false,
            }));
            Ok(DirectWireFailoverAction::Pause(
                format_direct_wire_quota_exhausted_reason(resets_at_unix, false, clean_error),
            ))
        }
    }
}

fn provider_error_is_cancelled(error: &provider::ProviderError) -> bool {
    matches!(
        error,
        provider::ProviderError::Attempt {
            failure: provider::Failure::Cancelled,
            ..
        } | provider::ProviderError::Rejected(provider::Failure::Cancelled)
    )
}

fn boxed_error_is_provider_cancelled(error: &super::Error) -> bool {
    error
        .downcast_ref::<provider::ProviderError>()
        .is_some_and(provider_error_is_cancelled)
}

#[derive(Clone, Copy)]
struct ExpectedControlRevs {
    global: i64,
    work: i64,
    persona: i64,
}

#[derive(Clone)]
struct DecisionFreshnessAnchor {
    work_revision: Option<i64>,
    work_reference: Option<String>,
    persona_revision: i64,
    participation_revision: i64,
    control_versions: Value,
    expected_control_revs: Option<ExpectedControlRevs>,
}

impl DecisionFreshnessAnchor {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        let work_reference = snapshot_work_reference(&snapshot.data).map(str::to_owned);
        let work_revision = work_reference
            .as_deref()
            .and_then(|r| r.strip_prefix("work:"))
            .and_then(|rest| rest.strip_prefix(&snapshot.work))
            .and_then(|rest| rest.strip_prefix('@'))
            .and_then(|rev| rev.parse::<i64>().ok())
            .filter(|rev| {
                Some(format!("work:{}@{rev}", snapshot.work).as_str()) == work_reference.as_deref()
            });
        let control_versions = snapshot.data["control_versions"].clone();
        let expected_control_revs = control_versions.as_object().and_then(|obj| {
            if obj.len() != 3 {
                return None;
            }
            let global = obj.get("global").and_then(Value::as_i64)?;
            let work = obj
                .get(&format!("work:{}", snapshot.work))
                .and_then(Value::as_i64)?;
            let persona = obj
                .get(&format!("persona:{}", snapshot.actor))
                .and_then(Value::as_i64)?;
            Some(ExpectedControlRevs {
                global,
                work,
                persona,
            })
        });
        Self {
            work_revision,
            work_reference,
            persona_revision: snapshot.persona_revision,
            participation_revision: snapshot.participation_revision,
            control_versions,
            expected_control_revs,
        }
    }
}

fn check_decision_heads_stale(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
) -> Result<bool> {
    let part_id = format!("{work}/{actor}");
    let mut stmt = db.prepare_cached(
        "SELECT
            (SELECT revision FROM heads WHERE kind='work' AND id=?1),
            (SELECT revision FROM heads WHERE kind='persona' AND id=?2),
            (SELECT revision FROM heads WHERE kind='participation' AND id=?3)",
    )?;
    let (cur_work_rev, cur_persona_rev, cur_part_rev): (Option<i64>, Option<i64>, Option<i64>) =
        stmt.query_row(params![work, actor, &part_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if let Some(expected_work_rev) = anchor.work_revision {
        if cur_work_rev != Some(expected_work_rev) {
            return Ok(true);
        }
    } else if let Some(expected_work_ref) = anchor.work_reference.as_deref() {
        let Some(rev) = cur_work_rev else {
            return Ok(true);
        };
        if format!("work:{work}@{rev}") != expected_work_ref {
            return Ok(true);
        }
    }
    if cur_persona_rev != Some(anchor.persona_revision)
        || cur_part_rev != Some(anchor.participation_revision)
    {
        return Ok(true);
    }
    Ok(false)
}

fn check_decision_anchor_stale(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
) -> Result<bool> {
    if check_decision_heads_stale(db, work, actor, anchor)? {
        return Ok(true);
    }
    if anchor.control_versions.is_object()
        && store::control_versions(db, work, actor)? != anchor.control_versions
    {
        return Ok(true);
    }
    Ok(false)
}

fn snapshot_is_stale(db: &rusqlite::Connection, snapshot: &Snapshot) -> Result<bool> {
    let anchor = DecisionFreshnessAnchor::from_snapshot(snapshot);
    check_decision_anchor_stale(db, &snapshot.work, &snapshot.actor, &anchor)
}

enum StreamPollOutcome {
    Running { data_version: Option<i64> },
    Stopped,
    Stale,
    Busy,
}

fn poll_stream_heads_blocking(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
    last_dv: Option<i64>,
) -> StreamPollOutcome {
    let cur_dv: Option<i64> = db.query_row("PRAGMA data_version", [], |r| r.get(0)).ok();
    if cur_dv.is_some() && cur_dv == last_dv {
        return StreamPollOutcome::Running {
            data_version: cur_dv,
        };
    }
    match check_decision_heads_stale(db, work, actor, anchor) {
        Ok(true) => StreamPollOutcome::Stale,
        Ok(false) => StreamPollOutcome::Running {
            data_version: cur_dv,
        },
        Err(ref err) if is_transient_sqlite_busy(err) => StreamPollOutcome::Busy,
        Err(_) => StreamPollOutcome::Running {
            data_version: last_dv,
        },
    }
}

async fn handle_colab_setup_failure_for_invocation(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: &str,
    setup_err: ColabSetupFailure,
    probe: bool,
) -> Result<super::Error> {
    let (clean_error, db_stopped) = {
        let raw = setup_err.raw_error.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        store
            .run(move |s| -> Result<_> {
                let clean = sanitize_user_facing_error_for_db(&s.db, &raw);
                let stopped = store::stopped(&s.db, &work_owned, &actor_owned)?.is_some();
                Ok((clean, stopped))
            })
            .await?
    };
    if crate::process_control::signal().is_some()
        || db_stopped
        || is_colab_setup_cancelled(&setup_err.raw_error)
    {
        abandon_prepared_invocation_async(store, call_id).await?;
        return Ok(Box::new(InvocationCanceled(clean_error)));
    }
    let (outcome, clean_error) = schedule_colab_pre_dispatch_recovery_async(
        store,
        work,
        actor,
        Some(call_id),
        &setup_err.raw_error,
        setup_err.cooldown_remaining,
        probe,
    )
    .await?;
    match outcome {
        ColabRecoveryOutcome::Scheduled => Ok(failure(clean_error)),
        ColabRecoveryOutcome::Exhausted => {
            let _ = abandon_prepared_invocation_async(store, call_id).await;
            Ok(failure(format!(
                "Google Colab bridge setup failed after {MAX_COLAB_PRE_DISPATCH_RETRIES} automatic recovery attempts: {clean_error}"
            )))
        }
        ColabRecoveryOutcome::NotEligible => {
            let _ = abandon_prepared_invocation_async(store, call_id).await;
            Ok(failure(clean_error))
        }
    }
}

struct DecisionInvokeMeta {
    anchor: DecisionFreshnessAnchor,
    ordinary: bool,
}

fn resolve_preferred_llama_slot(
    cfg: &Config,
    settings: &provider::DirectSettings,
    slot_id: i32,
) -> Option<i32> {
    if slot_id < 0 {
        return None;
    }
    match settings.mode {
        provider::AccessMode::ColabCli => {
            let state = crate::colab_cli::runtime::load_live_colab_state()?;
            if state.engine != crate::colab_cli::ColabServingEngine::LlamaServer {
                return None;
            }
            let matches_endpoint = cfg.resolve_colab_cli(settings).is_none_or(|c| {
                let mut norm = c.clone();
                norm.normalize();
                crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                    .ok()
                    .is_some_and(|base| {
                        crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                    })
            });
            if !matches_endpoint {
                return None;
            }
            let live_parallel_slots = i32::try_from(state.parallel_slots).unwrap_or(0);
            (live_parallel_slots > 0 && slot_id < live_parallel_slots).then_some(slot_id)
        }
        provider::AccessMode::LocalLlm => {
            let ep = resolve_local_endpoint_for_gate(cfg, settings);
            if crate::local_llm::runtime::is_vllm_or_sglang_endpoint(ep.as_deref()) {
                return None;
            }
            let state = crate::local_llm::load_live_server_state()?;
            let matches_endpoint = ep
                .as_deref()
                .is_none_or(|target| crate::local_llm::endpoint_matches_managed(&state, target));
            if !matches_endpoint {
                return None;
            }
            let live_parallel_slots = i32::try_from(state.parallel_slots).unwrap_or(0);
            (live_parallel_slots > 0 && slot_id < live_parallel_slots).then_some(slot_id)
        }
        _ => None,
    }
}

pub async fn invoke(
    root: &Path,
    work: &str,
    actor: &str,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    probe: bool,
) -> Result<provider::ProviderOutput> {
    let mut store = AsyncStore::open(root).await?;
    let cfg = store.retry_busy(|s| config(s)).await?;
    let urgency_tier = if probe {
        DISPATCH_TIER_BACKGROUND
    } else {
        DISPATCH_TIER_READY
    };
    let (output, _, _guard) = invoke_inner(
        &mut store,
        work,
        actor,
        cfg,
        settings,
        request,
        probe,
        false,
        urgency_tier,
        0,
        0,
        PreDispatchGuard::None,
        None,
        None,
    )
    .await?;
    Ok(output)
}

async fn invoke_probe_with_cancel(
    root: &Path,
    work: &str,
    actor: &str,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    case_cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<provider::ProviderOutput> {
    let mut store = AsyncStore::open(root).await?;
    let cfg = store.retry_busy(|s| config(s)).await?;
    let (output, _, _guard) = invoke_inner(
        &mut store,
        work,
        actor,
        cfg,
        settings,
        request,
        true,
        false,
        DISPATCH_TIER_BACKGROUND,
        0,
        0,
        PreDispatchGuard::None,
        None,
        Some(case_cancel_rx),
    )
    .await?;
    Ok(output)
}

fn parse_nonneg_f64_header(raw: Option<&str>) -> Option<f64> {
    let v = raw?.trim().parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn resolve_telemetry_surface(
    mode: provider::AccessMode,
    settings_acp_agent: Option<&str>,
    stream_progress: Option<&Value>,
) -> Option<crate::fabric::PoolSurfaceKind> {
    if let Some(surface) = access_mode_pool_surface(mode) {
        return Some(surface);
    }
    if mode == provider::AccessMode::Acp {
        let from_progress = stream_progress
            .and_then(|p| p.get("acp_agent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        let from_settings = settings_acp_agent
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        return from_progress
            .or(from_settings)
            .and_then(crate::fabric::parse_surface_kind);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_live_quota_observation(
    http_status: Option<u16>,
    rate_limit: Option<&provider::RateLimitDiagnostic>,
    http_diagnostic: Option<&provider::HttpErrorDiagnostic>,
    stream_error_diagnostic: Option<&provider::HttpErrorDiagnostic>,
    elapsed_ms: u64,
    is_hard_quota: bool,
    error_summary: Option<String>,
    now_unix: u64,
) -> crate::fabric::LiveQuotaObservation {
    let server_clock_skew_secs = rate_limit.and_then(|rl| {
        rl.server_clock_skew_secs.or_else(|| {
            rl.server_date_unix
                .map(|srv| (now_unix as i64).saturating_sub(srv as i64))
        })
    });
    let skew_secs = server_clock_skew_secs.unwrap_or(0);

    struct QuotaBucket {
        headroom: f64,
        remaining: Option<f64>,
        total: Option<f64>,
        reset_unix: Option<u64>,
    }

    let mut best_bucket: Option<QuotaBucket> = None;
    let mut zero_remaining_reset: Option<u64> = None;
    let mut any_header_reset: Option<u64> = None;

    let mut consider_bucket =
        |headroom: f64, remaining: Option<f64>, total: Option<f64>, reset_unix: Option<u64>| {
            if !headroom.is_finite() {
                return;
            }
            let clamped = headroom.clamp(0.0, 1.0);
            let effective_reset = if clamped <= 0.0 {
                reset_unix
            } else {
                reset_unix.filter(|&ts| ts > now_unix)
            };
            if clamped <= 0.0 {
                if let Some(ts) = effective_reset {
                    zero_remaining_reset =
                        Some(zero_remaining_reset.map_or(ts, |cur| cur.max(ts)));
                }
            }
            let replace = match best_bucket.as_ref() {
                None => true,
                Some(cur) => {
                    clamped < cur.headroom
                        || (clamped == cur.headroom && effective_reset > cur.reset_unix)
                }
            };
            if replace {
                best_bucket = Some(QuotaBucket {
                    headroom: clamped,
                    remaining,
                    total,
                    reset_unix: effective_reset,
                });
            }
        };

    if let Some(rl) = rate_limit {
        for (rem_raw, lim_raw, reset_raw) in [
            (
                rl.remaining_requests.as_deref(),
                rl.limit_requests.as_deref(),
                rl.reset_requests.as_deref(),
            ),
            (
                rl.remaining_tokens.as_deref(),
                rl.limit_tokens.as_deref(),
                rl.reset_tokens.as_deref(),
            ),
            (
                rl.remaining_input_tokens.as_deref(),
                rl.limit_input_tokens.as_deref(),
                rl.reset_input_tokens.as_deref(),
            ),
            (
                rl.remaining_output_tokens.as_deref(),
                rl.limit_output_tokens.as_deref(),
                rl.reset_output_tokens.as_deref(),
            ),
        ] {
            let parsed_reset = reset_raw
                .and_then(|raw| parse_rate_limit_reset_unix(raw, now_unix, skew_secs));
            if let Some(ts) = parsed_reset.filter(|&ts| ts > now_unix) {
                any_header_reset = Some(any_header_reset.map_or(ts, |cur| cur.max(ts)));
            }
            let rem_opt = parse_nonneg_f64_header(rem_raw);
            let lim_opt = parse_nonneg_f64_header(lim_raw);
            if let (Some(rem), Some(lim)) = (rem_opt, lim_opt) {
                if lim > 0.0 {
                    consider_bucket(rem / lim, Some(rem), Some(lim), parsed_reset);
                }
            } else if let Some(rem) = rem_opt.filter(|&r| r <= 0.0) {
                consider_bucket(0.0, Some(rem), None, parsed_reset);
            }
        }
        if let Some(used) = rl.used_percent_primary.filter(|v| v.is_finite()) {
            let rem_pct = (100.0 - used).clamp(0.0, 100.0);
            let reset_unix = rl
                .reset_primary_secs
                .filter(|&s| s > 0)
                .map(|s| now_unix.saturating_add(s));
            consider_bucket(rem_pct / 100.0, Some(rem_pct), Some(100.0), reset_unix);
        }
        if let Some(used) = rl.used_percent_secondary.filter(|v| v.is_finite()) {
            let rem_pct = (100.0 - used).clamp(0.0, 100.0);
            let reset_unix = rl
                .reset_secondary_secs
                .filter(|&s| s > 0)
                .map(|s| now_unix.saturating_add(s));
            consider_bucket(rem_pct / 100.0, Some(rem_pct), Some(100.0), reset_unix);
        }
    }

    let mut reset_at_unix = extract_quota_reset_unix_from_parts(
        http_diagnostic,
        stream_error_diagnostic,
        rate_limit,
        now_unix,
    );
    if reset_at_unix.is_none() {
        reset_at_unix =
            zero_remaining_reset.or_else(|| best_bucket.as_ref().and_then(|b| b.reset_unix));
    }
    if reset_at_unix.is_none() {
        if let Some(rl) = rate_limit {
            let codex_reset_secs = match (
                rl.used_percent_primary,
                rl.reset_primary_secs,
                rl.used_percent_secondary,
                rl.reset_secondary_secs,
            ) {
                (Some(p), Some(ps), Some(s), Some(ss))
                    if (s > p || (s == p && ss > ps)) && ss > 0 =>
                {
                    Some(ss)
                }
                (_, Some(ps), _, _) if ps > 0 => Some(ps),
                (_, _, _, Some(ss)) if ss > 0 => Some(ss),
                _ => None,
            };
            if let Some(secs) = codex_reset_secs {
                reset_at_unix = Some(now_unix.saturating_add(secs));
            }
        }
    }
    if reset_at_unix.is_none() {
        reset_at_unix = any_header_reset;
    }

    let retry_after_secs = http_diagnostic
        .and_then(|d| {
            d.retry_delay_secs
                .filter(|&s| s > 0)
                .or_else(|| {
                    d.retry_after_ms
                        .filter(|&ms| ms > 0)
                        .map(|ms| ms.saturating_add(999) / 1000)
                })
                .or_else(|| d.resets_in_seconds.filter(|&s| s > 0))
        })
        .or_else(|| {
            stream_error_diagnostic.and_then(|d| {
                d.retry_delay_secs
                    .filter(|&s| s > 0)
                    .or_else(|| {
                        d.retry_after_ms
                            .filter(|&ms| ms > 0)
                            .map(|ms| ms.saturating_add(999) / 1000)
                    })
                    .or_else(|| d.resets_in_seconds.filter(|&s| s > 0))
            })
        })
        .or_else(|| {
            rate_limit.and_then(|rl| {
                rl.retry_after_seconds
                    .filter(|&s| s > 0)
                    .or_else(|| {
                        rl.retry_after_ms
                            .as_deref()
                            .and_then(parse_retry_after_ms_secs)
                    })
                    .or_else(|| {
                        rl.retry_after
                            .as_deref()
                            .and_then(parse_retry_after_header_secs)
                    })
            })
        })
        .or_else(|| reset_at_unix.and_then(|ts| (ts > now_unix).then_some(ts - now_unix)));

    let (headroom, remaining_units, total_units) = match best_bucket {
        Some(b) => (Some(b.headroom), b.remaining, b.total),
        None => (None, None, None),
    };

    crate::fabric::LiveQuotaObservation {
        http_status,
        headroom,
        remaining_units,
        total_units,
        retry_after_secs,
        reset_at_unix,
        server_clock_skew_secs,
        latency_ms: Some((elapsed_ms as f64).max(1.0)),
        is_hard_quota,
        error_summary,
    }
}

struct LiveQuotaSuccessTelemetry {
    mode: provider::AccessMode,
    endpoint_url: Option<String>,
    account_sha256: String,
    settings_acp_agent: Option<String>,
    http_status: Option<u16>,
    rate_limit: Option<provider::RateLimitDiagnostic>,
    elapsed_ms: u64,
    stream_progress: Option<Value>,
}

fn spawn_live_quota_success_telemetry(telemetry: LiveQuotaSuccessTelemetry) {
    let LiveQuotaSuccessTelemetry {
        mode,
        endpoint_url,
        account_sha256,
        settings_acp_agent,
        http_status,
        rate_limit,
        elapsed_ms,
        stream_progress,
    } = telemetry;
    let now_unix = u64::try_from(now()).unwrap_or(0);
    drop(tokio::task::spawn_blocking(move || {
        let Ok(registry) = crate::fabric::FabricRegistry::open_default() else {
            return;
        };
        // `provider/acp.rs::dispatch_guarded` already persists every real ACP
        // subprocess attempt (both intermediate failed hops and the winning
        // healthy turn) into `fabric.sqlite` via `record_surface_outcome`.
        // Skip duplicate writes here and only apply EWMA latency observation below.
        let Some(surface) = resolve_telemetry_surface(
            mode,
            settings_acp_agent.as_deref(),
            stream_progress.as_ref(),
        ) else {
            return;
        };
        let obs = build_live_quota_observation(
            http_status.or(Some(200)),
            rate_limit.as_ref(),
            None,
            None,
            elapsed_ms,
            false,
            None,
            now_unix,
        );
        let acct = (!account_sha256.trim().is_empty()).then_some(account_sha256.as_str());
        let _ = registry.apply_live_quota_observation(
            surface,
            endpoint_url.as_deref(),
            acct,
            &obs,
            now_unix,
        );
    }));
}

#[allow(clippy::too_many_arguments)]
async fn record_live_quota_error_telemetry(
    mode: provider::AccessMode,
    endpoint_url: Option<String>,
    account_sha256: String,
    settings_acp_agent: Option<String>,
    error: &provider::ProviderError,
    clean_error: &str,
) {
    let now_unix = u64::try_from(now()).unwrap_or(0);
    let is_hard_quota = recovery::is_hard_quota_provider_error(error);

    let (
        raw_http_status,
        rate_limit,
        http_diag,
        stream_err_diag,
        elapsed_ms,
        stream_progress,
        combined_error_text,
    ) = match error {
        provider::ProviderError::Attempt { receipt, .. } => {
            let mut parts: Vec<&str> = Vec::new();
            if let Some(msg) = receipt
                .http_diagnostic
                .as_ref()
                .and_then(|d| d.message.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(msg);
            }
            if let Some(msg) = receipt
                .stream_error_diagnostic
                .as_ref()
                .and_then(|d| d.message.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !parts.contains(&msg) {
                    parts.push(msg);
                }
            }
            let clean_trimmed = clean_error.trim();
            if !clean_trimmed.is_empty() && !parts.iter().any(|p| clean_trimmed.contains(p)) {
                parts.push(clean_trimmed);
            }
            let summary = if parts.is_empty() {
                clean_trimmed.to_owned()
            } else {
                parts.join(" | ")
            };
            (
                receipt.http_status,
                receipt.rate_limit.clone(),
                receipt.http_diagnostic.clone(),
                receipt.stream_error_diagnostic.clone(),
                receipt.elapsed_ms,
                receipt.stream_progress.clone(),
                summary,
            )
        }
        provider::ProviderError::Rejected(
            provider::Failure::CredentialExpired
            | provider::Failure::InvalidCredential
            | provider::Failure::CredentialMissing,
        ) => (
            Some(401),
            None,
            None,
            None,
            0,
            None,
            clean_error.trim().to_owned(),
        ),
        provider::ProviderError::Rejected(_) => return,
    };

    // Never pass a 2xx HTTP status into error telemetry (e.g. SSE mid-stream failure
    // on an HTTP 200 response) so `apply_live_quota_observation` never marks it Healthy.
    let eff_http_status = raw_http_status.filter(|s| !(200..=299).contains(s));
    let err_summary_opt = (!combined_error_text.is_empty()).then_some(combined_error_text.clone());
    let obs = build_live_quota_observation(
        eff_http_status,
        rate_limit.as_ref(),
        http_diag.as_ref(),
        stream_err_diag.as_ref(),
        elapsed_ms,
        is_hard_quota,
        err_summary_opt,
        now_unix,
    );

    // `provider/acp.rs::dispatch_guarded` already persists every real ACP
    // subprocess error (with exact per-agent HTTP status, retry-after, and
    // error text) into `fabric.sqlite` via `record_surface_outcome`, and
    // deliberately omits local `ConcurrencyFull`/`LaunchSpacingWait` pacing
    // skips and synthetic `acp_all_surfaces_cooling` 429 retries so busy
    // healthy surfaces are never falsely placed into 180s cooldowns.
    if mode == provider::AccessMode::Acp {
        return;
    }

    let _ = tokio::task::spawn_blocking(move || {
        let Ok(registry) = crate::fabric::FabricRegistry::open_default() else {
            return;
        };

        let Some(surface) = resolve_telemetry_surface(
            mode,
            settings_acp_agent.as_deref(),
            stream_progress.as_ref(),
        ) else {
            return;
        };
        let has_abuse_signal = crate::fabric::detect_abuse_or_tos_signal(
            eff_http_status,
            combined_error_text.as_str(),
        )
        .is_some();
        let acct = (!account_sha256.trim().is_empty()).then_some(account_sha256.as_str());
        if eff_http_status.is_some() || obs.is_hard_quota || has_abuse_signal {
            let _ = registry.apply_live_quota_observation(
                surface,
                endpoint_url.as_deref(),
                acct,
                &obs,
                now_unix,
            );
        } else {
            let _ = registry.record_surface_outcome(
                surface.surface_slug(),
                None,
                crate::fabric::SurfaceLaneKind::BrainDirectWire,
                Some(combined_error_text.as_str()),
                obs.retry_after_secs,
                None,
            );
        }
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn invoke_inner(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    cfg: Config,
    settings: provider::DirectSettings,
    mut request: provider::ProviderRequest,
    probe: bool,
    defer_benchmark: bool,
    urgency_tier: u8,
    wave: u64,
    completed_turns: u64,
    pre_guard: PreDispatchGuard,
    decision_meta: Option<DecisionInvokeMeta>,
    mut case_cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(
    provider::ProviderOutput,
    Option<MeasuredSpeedSample>,
    PreDispatchGuard,
)> {
    let root = store.root.clone();
    let call_id = request.invocation_id.clone();
    if case_cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        release_pre_dispatch_guard_async(pre_guard).await;
        let _ = abandon_prepared_invocation_async(store, &call_id).await;
        return Err(Box::new(InvocationCanceled(
            "assessment case canceled by sibling failure".into(),
        )));
    }
    let failed_cfg_sha256 = settings.configuration_sha256().ok();
    let failed_access_mode = settings.mode;
    let failed_endpoint_url = settings.endpoint_url.clone();
    let failed_account_sha256 = settings.evidence.account_sha256.clone();
    let settings_acp_agent = settings.acp_agent.clone();
    let provider_surface_label = access_mode_surface_slug(settings.mode);
    let is_local_llm = settings.mode == provider::AccessMode::LocalLlm;
    let is_colab_cli = settings.mode == provider::AccessMode::ColabCli;
    let is_acp_cli = settings.mode == provider::AccessMode::Acp;
    let direct_wire_surface = direct_wire_lease_surface(settings.mode);
    let local_model_id = is_local_llm.then(|| settings.model.clone());
    let colab_model_id = is_colab_cli.then(|| settings.model.clone());
    let endpoint_probe_cache_key: Option<String> = if is_local_llm {
        cfg.resolve_local_llm(&settings).and_then(|local| {
            let mut norm = local.clone();
            norm.normalize();
            let base =
                crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok()?;
            Some(format!("local:{base}:{}", settings.model))
        })
    } else if is_colab_cli {
        resolve_colab_target(&cfg, &settings)
            .ok()
            .flatten()
            .map(|(base, req)| format!("colab:{base}:{}", req.model_id))
    } else {
        None
    };
    let colab_endpoint_base = is_colab_cli
        .then(|| {
            settings
                .endpoint_url
                .clone()
                .or_else(|| {
                    cfg.resolve_colab_cli(&settings)
                        .map(|c| c.endpoint_base.clone())
                })
        })
        .flatten();
    let prompt_bytes = request.prompt.len();
    let dispatch_tier = if probe {
        DISPATCH_TIER_BACKGROUND
    } else {
        urgency_tier
    };
    // Reuse a matching pre-acquired dispatch slot (from `decision()`), or acquire
    // the base semaphore/lifecycle/DirectWire safety lease guard now.
    let (mut local_llm_guard, mut colab_guard, acp_guard, mut direct_wire_guard) = match pre_guard {
        PreDispatchGuard::LocalLlm(g) if is_local_llm => (Some(g), None, None, None),
        PreDispatchGuard::ColabCli(g) if is_colab_cli => (None, Some(g), None, None),
        PreDispatchGuard::Acp(g) if is_acp_cli => (None, None, Some(g), None),
        PreDispatchGuard::DirectWire(g) if direct_wire_surface == Some(g.surface()) => {
            (None, None, None, Some(g))
        }
        other => {
            release_pre_dispatch_guard_async(other).await;
            let local_g = if is_local_llm {
                match acquire_local_llm_guard_base(
                    &root,
                    work,
                    actor,
                    Some(&call_id),
                    &cfg,
                    &settings,
                    dispatch_tier,
                    wave,
                    completed_turns,
                    DispatchWaitCancel::StoppedOnly,
                    case_cancel_rx.clone(),
                )
                .await
                {
                    Ok(guard) => Some(guard),
                    Err(err) => {
                        if let Err(cleanup_err) =
                            abandon_prepared_invocation_async(store, &call_id).await
                        {
                            if err.downcast_ref::<InvocationCanceled>().is_some() {
                                return Err(cleanup_err);
                            }
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let colab_g = if is_colab_cli {
                match acquire_colab_cli_guard_base(
                    &root,
                    work,
                    actor,
                    Some(&call_id),
                    &cfg,
                    &settings,
                    dispatch_tier,
                    wave,
                    completed_turns,
                    DispatchWaitCancel::StoppedOnly,
                    case_cancel_rx.clone(),
                )
                .await
                {
                    Ok(guard) => Some(guard),
                    Err(setup_err) => {
                        let err = handle_colab_setup_failure_for_invocation(
                            store, work, actor, &call_id, setup_err, probe,
                        )
                        .await?;
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let acp_g = if is_acp_cli {
                match acquire_acp_cli_guard_base(
                    &root,
                    work,
                    actor,
                    &cfg,
                    &settings,
                    dispatch_tier,
                    wave,
                    completed_turns,
                    DispatchWaitCancel::StoppedOnly,
                    case_cancel_rx.clone(),
                )
                .await
                {
                    Ok(guard) => Some(guard),
                    Err(err) => {
                        if let Err(cleanup_err) =
                            abandon_prepared_invocation_async(store, &call_id).await
                        {
                            if err.downcast_ref::<InvocationCanceled>().is_some() {
                                return Err(cleanup_err);
                            }
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let dw_g = if let Some(surface) = direct_wire_surface {
                match acquire_direct_wire_surface_lease(
                    &root,
                    work,
                    actor,
                    Some(&call_id),
                    surface,
                    DispatchWaitCancel::StoppedOnly,
                    case_cancel_rx.clone(),
                )
                .await
                {
                    Ok(DirectWireLeaseOutcome::Acquired(guard)) => guard,
                    Ok(DirectWireLeaseOutcome::Deferred {
                        retry_at_unix,
                        reason,
                    }) => {
                        let scheduled = schedule_direct_wire_pre_dispatch_deferral_async(
                            store,
                            work,
                            actor,
                            Some(&call_id),
                            surface,
                            retry_at_unix,
                            &reason,
                            probe,
                        )
                        .await?;
                        if !scheduled {
                            let _ = abandon_prepared_invocation_async(store, &call_id).await;
                        }
                        return Err(failure(reason));
                    }
                    Err(err) => {
                        if let Err(cleanup_err) =
                            abandon_prepared_invocation_async(store, &call_id).await
                        {
                            if err.downcast_ref::<InvocationCanceled>().is_some() {
                                return Err(cleanup_err);
                            }
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            (local_g, colab_g, acp_g, dw_g)
        }
    };
    // Now `prompt_bytes` is known: attach prefill-only `heavy_dispatch` lock if constrained GPU.
    if let Some(g) = local_llm_guard.as_mut() {
        if let Err(err) =
            attach_local_llm_heavy_guard(g, &root, work, actor, &cfg, &settings, prompt_bytes).await
        {
            if let Err(cleanup_err) = abandon_prepared_invocation_async(store, &call_id).await {
                if err.downcast_ref::<InvocationCanceled>().is_some() {
                    return Err(cleanup_err);
                }
            }
            return Err(err);
        }
    }
    if let Some(g) = colab_guard.as_mut() {
        if let Err(setup_err) = attach_colab_cli_heavy_guard(
            g,
            &root,
            work,
            actor,
            Some(&call_id),
            &cfg,
            &settings,
            prompt_bytes,
        )
        .await
        {
            let err = handle_colab_setup_failure_for_invocation(
                store, work, actor, &call_id, setup_err, probe,
            )
            .await?;
            return Err(err);
        }
    }
    let active_llama_slot_id = colab_guard
        .as_ref()
        .map(ColabCliDispatchGuard::slot_id)
        .or_else(|| local_llm_guard.as_ref().map(LocalLlmDispatchGuard::slot_id));
    let (prepared, intent) = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || -> Result<_> {
            if request.preferred_slot_id.is_none() {
                if let Some(slot_id) = active_llama_slot_id {
                    request.preferred_slot_id =
                        resolve_preferred_llama_slot(&cfg, &settings, slot_id);
                }
            }
            let provider = connect(settings, &cfg)?;
            let intent = provider.intent();
            Ok((provider.prepare(request)?, intent))
        }),
    )
    .await
    {
        Ok(Ok(Ok(pair))) => pair,
        Ok(Ok(Err(err))) => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err);
        }
        Ok(Err(err)) => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err.into());
        }
        Err(_) => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(failure("provider credential/request preparation timed out"));
        }
    };
    let audit = prepared.audit().clone();
    let audit_prepared = match store::prepare_put(&audit) {
        Ok(prepared_put) => prepared_put,
        Err(err) => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err);
        }
    };
    struct ProbeAuthority {
        actor: String,
        work: String,
        persona_revision: i64,
        work_reference: Option<String>,
    }
    // Pre-load authority metadata OUTSIDE `BEGIN IMMEDIATE` when not passed by `decision()`
    // so SQLite's write lock never stalls rehydrating a 500 KB `Snapshot`.
    let probe_authority = if probe {
        let call_owned = call_id.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        match store
            .retry_busy(move |s| -> Result<Option<ProbeAuthority>> {
                if store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                    || crate::process_control::signal().is_some()
                {
                    return Ok(None);
                }
                let object: String = s.db.query_row(
                    "SELECT snapshot FROM invocations WHERE id=?1",
                    [&call_owned],
                    |r| r.get(0),
                )?;
                let prepared_val: Value = store::object(&s.db, &object)?;
                let original = prepared_val["source_invocation"]
                    .as_str()
                    .ok_or_else(|| failure("Comparison lacks its authorizing decision"))?;
                let src = source_snapshot(&s.db, original)?;
                Ok(Some(ProbeAuthority {
                    actor: src.actor,
                    work: src.work,
                    persona_revision: src.persona_revision,
                    work_reference: snapshot_work_reference(&src.data).map(str::to_owned),
                }))
            })
            .await
        {
            Ok(Some(auth)) => Some(auth),
            Ok(None) => {
                release_direct_wire_guard_async(direct_wire_guard.take()).await;
                abandon_prepared_invocation_async(store, &call_id).await?;
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            Err(err) => {
                release_direct_wire_guard_async(direct_wire_guard.take()).await;
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    } else {
        None
    };
    let resolved_meta = if probe {
        None
    } else if let Some(meta) = decision_meta {
        Some(meta)
    } else {
        let call_owned = call_id.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        match store
            .retry_busy(move |s| -> Result<Option<DecisionInvokeMeta>> {
                let Ok(snap) = source_snapshot(&s.db, &call_owned) else {
                    return Ok(None);
                };
                let ordinary = snap.invocation == call_owned
                    && snap.actor == actor_owned
                    && snap.work == work_owned
                    && snap.model.is_some()
                    && !super::tray::has_context_recovery(&snap.data);
                Ok(Some(DecisionInvokeMeta {
                    anchor: DecisionFreshnessAnchor::from_snapshot(&snap),
                    ordinary,
                }))
            })
            .await
        {
            Ok(meta) => meta,
            Err(err) => {
                release_direct_wire_guard_async(direct_wire_guard.take()).await;
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    };
    let decision_anchor = resolved_meta.as_ref().map(|m| m.anchor.clone());
    // Only ordinary active-character decisions can have a public draft. A
    // missing or unreadable observation must not prevent provider dispatch.
    let ordinary = !probe && resolved_meta.as_ref().is_some_and(|m| m.ordinary);
    enum PreDispatchOutcome {
        Dispatched,
        Stopped,
        Stale,
    }
    let pre_dispatch = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let call_id_owned = call_id.clone();
        let anchor_for_tx = decision_anchor.clone();
        match store
            .retry_busy_tx(move |db| {
                if store::stopped(db, &work_owned, &actor_owned)?.is_some()
                    || crate::process_control::signal().is_some()
                {
                    db.execute(
                        "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                        params![&call_id_owned, now()],
                    )?;
                    return Ok(PreDispatchOutcome::Stopped);
                }
                if probe {
                    let auth = probe_authority
                        .as_ref()
                        .ok_or_else(|| failure("Comparison lacks its authorizing decision"))?;
                    check_assessment_authority_fields(
                        db,
                        &auth.actor,
                        &auth.work,
                        auth.persona_revision,
                        auth.work_reference.as_deref(),
                    )?;
                } else {
                    let current = store::required(db, "work", &work_owned)?;
                    if current.body["last_dissolution"].is_string() {
                        let prior = anchor_for_tx
                            .as_ref()
                            .and_then(|a| a.work_reference.as_deref())
                            .ok_or_else(|| failure("Missing prepared activity revision"))?;
                        if prior != current.reference.handle()
                            && store::exact(db, prior)?.body["last_dissolution"]
                                != current.body["last_dissolution"]
                        {
                            return Err(failure(
                                "The activity ended after this decision was prepared",
                            ));
                        }
                    }
                    if let Some(anchor) = anchor_for_tx.as_ref() {
                        if check_decision_anchor_stale(db, &work_owned, &actor_owned, anchor)? {
                            db.execute(
                                "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                                params![&call_id_owned, now()],
                            )?;
                            return Ok(PreDispatchOutcome::Stale);
                        }
                    }
                }
                store::write_prepared_put(db, &audit_prepared)?;
                let changed = db.execute(
                    "UPDATE invocations SET state=?2,receipt=?3,updated=?4 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                    params![
                        &call_id_owned,
                        if probe { "probe_dispatched" } else { "dispatched" },
                        &audit_prepared.digest,
                        now()
                    ],
                )?;
                if changed != 1 {
                    return Err(failure("provider dispatch no longer owned"));
                }
                Ok(PreDispatchOutcome::Dispatched)
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                release_direct_wire_guard_async(direct_wire_guard.take()).await;
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    };
    match pre_dispatch {
        PreDispatchOutcome::Dispatched => {}
        PreDispatchOutcome::Stopped => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            return Err(Box::new(InvocationCanceled(
                "control stopped before provider dispatch".into(),
            )));
        }
        PreDispatchOutcome::Stale => {
            release_direct_wire_guard_async(direct_wire_guard.take()).await;
            return Err(Box::new(InvocationCanceled(
                "decision authority became stale before provider dispatch".into(),
            )));
        }
    }
    let cancellation = if ordinary {
        provider::Cancellation::with_public_reply(&call_id)
    } else {
        provider::Cancellation::default()
    };
    let mut progress = super::live::Publisher::new(&root, &call_id);
    let pending = prepared.dispatch(cancellation.clone());
    let dispatch_event = if probe {
        "assessment_dispatched"
    } else {
        "decision_dispatched"
    };
    emit_runner_jsonl(json!({
        "event": dispatch_event,
        "actor": actor,
        "work": work,
        "invocation": call_id,
        "model": intent.model,
        "effort": intent.effort,
        "prompt_bytes": audit.prompt_bytes,
    }));
    let dispatch_started = std::time::Instant::now();
    let mut last_control_data_version: Option<i64> = None;
    let mut stale_during_stream = false;
    let mut case_canceled_during_stream = false;
    let mut poll_in_flight: Option<
        tokio::task::JoinHandle<(Option<Store>, StreamPollOutcome)>,
    > = None;
    let mut last_db_poll: Option<std::time::Instant> = None;
    let dw_renew_handle = direct_wire_guard
        .as_ref()
        .map(crate::fabric::SurfaceLeaseGuard::renew_handle);
    let mut last_dw_heartbeat = std::time::Instant::now();
    let mut dw_heartbeat_in_flight: Option<tokio::task::JoinHandle<()>> = None;
    tokio::pin!(pending);
    let response = loop {
        tokio::select! {
            value = &mut pending => break value.and_then(|value| value.bound_to(&audit, &intent)),
            _ = async {
                if let Some(rx) = case_cancel_rx.as_mut() {
                    let _ = rx.wait_for(|&c| c).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if case_cancel_rx.is_some() && !cancellation.is_cancelled() => {
                case_canceled_during_stream = true;
                cancellation.cancel();
            }
            joined = async { poll_in_flight.as_mut().expect("guarded").await }, if poll_in_flight.is_some() => {
                poll_in_flight = None;
                match joined {
                    Ok((maybe_store, outcome)) => {
                        if let Some(raw_store) = maybe_store {
                            store.restore_from_blocking(raw_store);
                        } else if decision_anchor.is_some() {
                            let _ = store.ensure_open().await;
                        }
                        match outcome {
                            StreamPollOutcome::Running { data_version } => {
                                last_control_data_version = data_version;
                            }
                            StreamPollOutcome::Stopped => cancellation.cancel(),
                            StreamPollOutcome::Stale => {
                                stale_during_stream = true;
                                cancellation.cancel();
                            }
                            StreamPollOutcome::Busy => {}
                        }
                    }
                    Err(_) => {
                        let _ = store.ensure_open().await;
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if crate::process_control::signal().is_some() {
                    cancellation.cancel();
                } else if poll_in_flight.is_none()
                    && last_db_poll.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(200))
                {
                    last_db_poll = Some(std::time::Instant::now());
                    let raw_store = if decision_anchor.is_some() {
                        if store.inner.is_none() {
                            let _ = store.ensure_open().await;
                        }
                        store.take_for_blocking()
                    } else {
                        None
                    };
                    let poll_root = root.clone();
                    let poll_work = work.to_owned();
                    let poll_actor = actor.to_owned();
                    let poll_anchor = decision_anchor.clone();
                    let prev_dv = last_control_data_version;
                    poll_in_flight = Some(tokio::spawn(async move {
                        if let Some(controls) = cached_workspace_controls(&poll_root).await {
                            if controls.is_stopped(&poll_work, &poll_actor) {
                                return (raw_store, StreamPollOutcome::Stopped);
                            }
                            if poll_anchor.as_ref().is_some_and(|anchor| {
                                controls.control_versions_changed(&poll_work, &poll_actor, anchor)
                            }) {
                                return (raw_store, StreamPollOutcome::Stale);
                            }
                        }
                        let Some(anchor) = poll_anchor else {
                            return (
                                raw_store,
                                StreamPollOutcome::Running {
                                    data_version: prev_dv,
                                },
                            );
                        };
                        let Some(raw_store) = raw_store else {
                            return (None, StreamPollOutcome::Busy);
                        };
                        match tokio::task::spawn_blocking(move || {
                            let outcome = poll_stream_heads_blocking(
                                &raw_store.db,
                                &poll_work,
                                &poll_actor,
                                &anchor,
                                prev_dv,
                            );
                            (raw_store, outcome)
                        })
                        .await
                        {
                            Ok((s, outcome)) => (Some(s), outcome),
                            Err(_) => (None, StreamPollOutcome::Busy),
                        }
                    }));
                }
                progress.observe(&cancellation);
                if let Some(ref renew_handle) = dw_renew_handle {
                    if dw_heartbeat_in_flight
                        .as_ref()
                        .is_some_and(tokio::task::JoinHandle::is_finished)
                    {
                        dw_heartbeat_in_flight = None;
                    }
                    if dw_heartbeat_in_flight.is_none()
                        && last_dw_heartbeat.elapsed() >= DIRECT_WIRE_LEASE_HEARTBEAT_INTERVAL
                    {
                        last_dw_heartbeat = std::time::Instant::now();
                        let renew = renew_handle.clone();
                        dw_heartbeat_in_flight = Some(tokio::task::spawn_blocking(move || {
                            let _ = renew.heartbeat(DIRECT_WIRE_LEASE_TTL_SECS);
                        }));
                    }
                }
                // Release prefill-only heavy_dispatch lock once streaming progress begins
                // or after the initial 1.5s prefill-stagger window so concurrent personas
                // batch their decode phases simultaneously instead of queueing for 60-150s!
                if (local_llm_guard.as_ref().is_some_and(|g| g.heavy.is_some())
                    || colab_guard.as_ref().is_some_and(|g| g.heavy.is_some()))
                    && (cancellation.stream_bytes() > 0
                        || cancellation.public_reply_since(0).is_some()
                        || dispatch_started.elapsed() >= std::time::Duration::from_millis(1500))
                {
                    if let Some(g) = local_llm_guard.as_mut() {
                        g.release_heavy();
                    }
                    if let Some(g) = colab_guard.as_mut() {
                        g.release_heavy();
                    }
                }
            }
        }
    };
    if let Some(handle) = poll_in_flight.take() {
        match handle.await {
            Ok((maybe_store, outcome)) => {
                if let Some(raw_store) = maybe_store {
                    store.restore_from_blocking(raw_store);
                } else if decision_anchor.is_some() {
                    let _ = store.ensure_open().await;
                }
                if matches!(outcome, StreamPollOutcome::Stale) {
                    stale_during_stream = true;
                }
            }
            Err(_) => {
                let _ = store.ensure_open().await;
            }
        }
    }
    match &response {
        Ok(_) => {
            if let Some(key) = endpoint_probe_cache_key {
                mark_endpoint_probed_healthy(key);
            }
        }
        Err(_) => {
            if is_colab_cli {
                invalidate_endpoint_probed_healthy("colab:");
            } else if is_local_llm {
                invalidate_endpoint_probed_healthy("local:");
            }
        }
    }
    if let Some(hb) = dw_heartbeat_in_flight.take() {
        let _ = hb.await;
    }
    progress.finish().await;
    if let Some(dw_guard) = direct_wire_guard.take() {
        let (outcome_str, http_status, detail_str) = match &response {
            Ok(out) => ("ok", out.attempt.http_status.or(Some(200)), None),
            Err(err) => {
                let status = match err {
                    provider::ProviderError::Attempt { receipt, .. } => receipt.http_status,
                    _ => None,
                };
                let outcome = if provider_error_is_cancelled(err) {
                    "cancelled"
                } else {
                    "error"
                };
                let raw_detail = err.to_string();
                let raw_fallback = raw_detail.clone();
                let sanitized = store
                    .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw_detail)))
                    .await
                    .unwrap_or_else(|_| sanitize_user_facing_error(&raw_fallback));
                let detail = sanitized.chars().take(240).collect::<String>();
                (outcome, status, Some(detail))
            }
        };
        let _ = tokio::task::spawn_blocking(move || {
            dw_guard.complete(outcome_str, http_status, detail_str.as_deref());
        })
        .await;
    }
    if let Some(g) = local_llm_guard.as_mut() {
        g.release_heavy();
    }
    if let Some(g) = colab_guard.as_mut() {
        g.release_heavy();
    }
    let held_guard = match (local_llm_guard, colab_guard, acp_guard) {
        (Some(g), _, _) => PreDispatchGuard::LocalLlm(g),
        (_, Some(g), _) => PreDispatchGuard::ColabCli(g),
        (_, _, Some(g)) => PreDispatchGuard::Acp(g),
        _ => PreDispatchGuard::None,
    };
    match response {
        Ok(mut output) => {
            spawn_live_quota_success_telemetry(LiveQuotaSuccessTelemetry {
                mode: failed_access_mode,
                endpoint_url: failed_endpoint_url.clone(),
                account_sha256: failed_account_sha256.clone(),
                settings_acp_agent: settings_acp_agent.clone(),
                http_status: output.attempt.http_status,
                rate_limit: output.attempt.rate_limit.clone(),
                elapsed_ms: output.attempt.elapsed_ms,
                stream_progress: output.attempt.stream_progress.clone(),
            });
            output.attempt.reported_model.clone_from(&output.reported_model);
            let response_digest = crate::store::sha256_bytes(output.response.as_bytes());
            let prepared_evidence = if output.attempt.private_output_items.is_some() {
                let attempt = output.attempt;
                match tokio::task::spawn_blocking(move || -> Result<_> {
                    let prepared = prepare_attempt_evidence(&attempt)?;
                    Ok((attempt, prepared))
                })
                .await
                {
                    Ok(Ok((attempt, prepared))) => {
                        output.attempt = attempt;
                        prepared
                    }
                    Ok(Err(prep_err)) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(prep_err);
                    }
                    Err(join_err) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(failure(format!(
                            "provider evidence preparation failed: {join_err}"
                        )));
                    }
                }
            } else {
                match prepare_attempt_evidence(&output.attempt) {
                    Ok(prepared) => prepared,
                    Err(prep_err) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(prep_err);
                    }
                }
            };
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let call_id_owned = call_id.clone();
            let anchor_for_tx = decision_anchor.clone();
            let (output, terminal) = match store
                .retry_busy_tx_with(output, move |db, output| {
                    store::put_prehashed_bytes(
                        db,
                        &response_digest,
                        "application/json",
                        output.response.as_bytes(),
                    )?;
                    let response = &response_digest;
                    let receipt =
                        store_prepared_attempt_evidence(db, &output.attempt, &prepared_evidence)?;
                    let stale = !probe
                        && (stale_during_stream
                            || anchor_for_tx
                                .as_ref()
                                .map(|anchor| {
                                    check_decision_anchor_stale(db, &work_owned, &actor_owned, anchor)
                                })
                                .transpose()?
                                .unwrap_or(false));
                    let stopped = output.disposition != provider::CompletionDisposition::Ready
                        || stale
                        || store::stopped(db, &work_owned, &actor_owned)?.is_some()
                        || crate::process_control::signal().is_some();
                    let mut state = match (probe, stopped) {
                        (true, false) => "probe_complete",
                        (true, true) => "probe_canceled",
                        (false, true) => "canceled_response",
                        (false, false) => "responded",
                    };
                    if !probe {
                        match super::character::verified_supply(db, &call_id_owned, &receipt, response) {
                            Ok(Some(body)) => {
                                store::write(
                                    db,
                                    "character_use",
                                    &call_id_owned,
                                    0,
                                    &body,
                                    Some(&call_id_owned),
                                )?;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                state = "unverified_response";
                                store::event(
                                    db,
                                    &work_owned,
                                    "runtime",
                                    &actor_owned,
                                    "character_input_unverified",
                                    &json!({
                                        "invocation": call_id_owned,
                                        "receipt": format!("object:{receipt}"),
                                        "response": format!("object:{response}"),
                                        "reason": sanitize_user_facing_error_for_db(db, &error.to_string()),
                                    }),
                                    Some(&call_id_owned),
                                )?;
                            }
                        }
                    }
                    let snapshot: String = db.query_row(
                        "SELECT snapshot FROM invocations WHERE id=?1",
                        [&call_id_owned],
                        |r| r.get(0),
                    )?;
                    store::write(
                        db,
                        "provider_completion",
                        &call_id_owned,
                        0,
                        &json!({
                            "invocation": call_id_owned,
                            "work": work_owned,
                            "actor": actor_owned,
                            "snapshot": format!("object:{snapshot}"),
                            "response": format!("object:{response}"),
                            "receipt": format!("object:{receipt}"),
                            "disposition": state,
                            "model": output.reported_model,
                            "prompt_sha256": output.attempt.audit.prompt_sha256,
                            "wire_sha256": output.attempt.audit.request_sha256,
                        }),
                        Some(&call_id_owned),
                    )?;
                    let changed = db.execute(
                        "UPDATE invocations SET state=?2,response=?3,receipt=?4,updated=?5 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                        params![&call_id_owned, state, response, receipt, now()],
                    )?;
                    if changed != 1 {
                        return Err(failure("provider completion no longer owned"));
                    }
                    Ok(state)
                })
                .await
            {
                Ok(pair) => pair,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                    return Err(db_err);
                }
            };
            if !matches!(terminal, "responded" | "probe_complete") {
                let msg = format!("Completed provider response retained with disposition {terminal}");
                if terminal == "canceled_response" {
                    return Err(Box::new(InvocationCanceled(msg)));
                }
                return Err(failure(msg));
            }
            let measured_tok_s = output
                .attempt
                .stream_progress
                .as_ref()
                .and_then(|p| p.get("measured_decode_tok_s"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0);
            let speed_sample = measured_tok_s.and_then(|tok_s| {
                if let Some(model_id) = local_model_id {
                    Some(MeasuredSpeedSample::LocalLlm { model_id, tok_s })
                } else {
                    colab_model_id.map(|model_id| MeasuredSpeedSample::ColabCli {
                        model_id,
                        endpoint_hint: colab_endpoint_base,
                        tok_s,
                    })
                }
            });
            if !defer_benchmark {
                if let Some(sample) = speed_sample {
                    record_measured_speed_fire_and_forget(sample);
                }
                Ok((output, None, held_guard))
            } else {
                Ok((output, speed_sample, held_guard))
            }
        }
        Err(error) => {
            drop(held_guard);
            let raw_err_str = error.to_string();
            let clean_error = {
                let raw = raw_err_str;
                store
                    .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
                    .await?
            };
            let error_is_cancelled = provider_error_is_cancelled(&error);
            if !error_is_cancelled {
                record_live_quota_error_telemetry(
                    failed_access_mode,
                    failed_endpoint_url.clone(),
                    failed_account_sha256.clone(),
                    settings_acp_agent.clone(),
                    &error,
                    &clean_error,
                )
                .await;
            }
            let prepared_err_evidence = if error_is_cancelled {
                None
            } else {
                match &error {
                    provider::ProviderError::Attempt { receipt, .. } => {
                        match prepare_attempt_evidence(receipt) {
                            Ok(prepared) => Some(prepared),
                            Err(prep_err) => {
                                let _ =
                                    interrupt_dispatched_invocation_async(store, &call_id)
                                        .await;
                                return Err(prep_err);
                            }
                        }
                    }
                    _ => None,
                }
            };
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let call_id_owned = call_id.clone();
            let clean_for_tx = clean_error.clone();
            let anchor_for_tx = decision_anchor.clone();
            let (error, (was_cancelled, recovery_outcome, failed_receipt_ref)) = match store
                .retry_busy_tx_with(error, move |db, error| {
                    let stale = !probe
                        && (stale_during_stream
                            || anchor_for_tx
                                .as_ref()
                                .map(|anchor| {
                                    check_decision_anchor_stale(
                                        db,
                                        &work_owned,
                                        &actor_owned,
                                        anchor,
                                    )
                                })
                                .transpose()?
                                .unwrap_or(false));
                    let cancelled = error_is_cancelled
                        || case_canceled_during_stream
                        || stale
                        || crate::process_control::signal().is_some()
                        || store::stopped(db, &work_owned, &actor_owned)?.is_some();
                    if cancelled {
                        // Keep the original dispatch RequestAudit digest in `receipt` so
                        // accounting and usage verifiers accept `('interrupted', NULL)` cleanly.
                        db.execute(
                            "UPDATE invocations SET state='interrupted',updated=?2 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                            params![&call_id_owned, now()],
                        )?;
                        return Ok((true, recovery::ScheduleOutcome::NotEligible, None));
                    }
                    let receipt = match (&*error, prepared_err_evidence.as_ref()) {
                        (provider::ProviderError::Attempt { receipt, .. }, Some(prepared)) => {
                            store_prepared_attempt_evidence(db, receipt, prepared)?
                        }
                        _ => store::put(
                            db,
                            &json!({"error":clean_for_tx,"dispatch_observation":"consult prepared receipt; no automatic retry"}),
                        )?,
                    };
                    let changed = db.execute(
                        "UPDATE invocations SET state='provider_failed',receipt=?2,updated=?3 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                        params![&call_id_owned, receipt, now()],
                    )?;
                    if changed != 1 {
                        return Ok((false, recovery::ScheduleOutcome::NotEligible, None));
                    }
                    let receipt_ref = format!("object:{receipt}");
                    let recovery_outcome = recovery::schedule(
                        db,
                        &work_owned,
                        &actor_owned,
                        &call_id_owned,
                        &receipt_ref,
                        error,
                        probe,
                    )?;
                    let fresh_inference_scheduled =
                        matches!(recovery_outcome, recovery::ScheduleOutcome::Scheduled);
                    let mut failure_body = json!({
                        "invocation": call_id_owned,
                        "error": clean_for_tx,
                        "receipt": receipt_ref,
                        "automatic_retry": fresh_inference_scheduled,
                        "fresh_inference_scheduled": fresh_inference_scheduled,
                    });
                    if let recovery::ScheduleOutcome::Exhausted {
                        consecutive_failures,
                        max_attempts,
                        cause,
                    } = recovery_outcome
                    {
                        failure_body["recovery_exhausted"] = json!(true);
                        failure_body["recovery_cause"] = json!(cause);
                        failure_body["consecutive_failures"] = json!(consecutive_failures);
                        failure_body["max_recovery_attempts"] = json!(max_attempts);
                    }
                    store::event(
                        db,
                        &work_owned,
                        "runtime",
                        &actor_owned,
                        "provider_failure",
                        &failure_body,
                        Some(&call_id_owned),
                    )?;
                    if !probe {
                        if let Some(friction_kind) = provider_failure_friction_kind(error) {
                            super::homeostasis::record_runtime_friction(
                                db,
                                friction_kind,
                                provider_surface_label,
                                Some(&actor_owned),
                                Some(&work_owned),
                                &clean_for_tx,
                            );
                        }
                    }
                    Ok((false, recovery_outcome, Some(receipt_ref)))
                })
                .await
            {
                Ok(pair) => pair,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                    return Err(db_err);
                }
            };
            if was_cancelled && !error_is_cancelled {
                return Err(Box::new(InvocationCanceled(clean_error)));
            }
            if !was_cancelled {
                // Constitutionally honest DirectWire quota/auth/billing failover: strictly NEVER during
                // blind-twin assessments (`probe == true`). Failed invocation stays permanently
                // recorded as `state = 'provider_failed'` with its honest original receipt.
                if !probe && is_failover_eligible_direct_wire_error(failed_access_mode, &error) {
                    if let Some(receipt_ref) = failed_receipt_ref {
                        match attempt_direct_wire_quota_failover(
                            store,
                            &root,
                            work,
                            actor,
                            &call_id,
                            &receipt_ref,
                            failed_cfg_sha256.as_deref(),
                            failed_access_mode,
                            failed_endpoint_url.as_deref(),
                            &failed_account_sha256,
                            &error,
                            &clean_error,
                        )
                        .await?
                        {
                            DirectWireFailoverAction::RetryOnNewProvider => {
                                return Err(Box::new(DirectWireFailoverRetriable(
                                    "direct_wire_quota_failover_rebound".to_owned(),
                                )));
                            }
                            DirectWireFailoverAction::Pause(reason) => {
                                return Err(failure(reason));
                            }
                        }
                    }
                }
                if let recovery::ScheduleOutcome::Exhausted {
                    consecutive_failures,
                    max_attempts,
                    cause,
                } = recovery_outcome
                {
                    return Err(failure(format!(
                        "Provider failed after {max_attempts} automatic recovery attempts ({cause}; {consecutive_failures} consecutive failures): {clean_error}"
                    )));
                }
            }
            Err(error.into())
        }
    }
}

const REJECTION_BACKOFF_SECONDS: &[i64] = &[0, 2, 5, 15, 30];
const MAX_CONSECUTIVE_REJECTIONS: usize = 6;
const MAX_SAME_REASON_REJECTION_STREAK: usize = 4;

struct RejectOutcome {
    safe_error: String,
    consecutive_rejections: usize,
    same_reason_streak: usize,
    delay_seconds: i64,
    auto_paused: bool,
    pause_reason: Option<String>,
    pause_applied: bool,
}

fn emit_rejection_jsonl(work: &str, actor: &str, invocation: &str, outcome: &RejectOutcome) {
    emit_runner_jsonl(json!({
        "event": "decision_rejected",
        "work": work,
        "actor": actor,
        "invocation": invocation,
        "reason": outcome.safe_error,
        "consecutive_rejections": outcome.consecutive_rejections,
        "same_reason_streak": outcome.same_reason_streak,
        "delay_seconds": outcome.delay_seconds,
        "auto_paused": outcome.auto_paused,
    }));
    if outcome.pause_applied {
        if let Some(ref pause_reason) = outcome.pause_reason {
            emit_runner_jsonl(json!({
                "event": "persona_paused",
                "work": work,
                "actor": actor,
                "invocation": invocation,
                "reason": pause_reason,
                "cause": "repeated_decision_rejection",
                "consecutive_rejections": outcome.consecutive_rejections,
                "same_reason_streak": outcome.same_reason_streak,
            }));
        }
    }
}

pub(crate) fn normalize_rejection_reason(reason: &str) -> String {
    let mut collapsed = String::with_capacity(reason.len());
    for word in reason.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(&word.to_ascii_lowercase());
    }
    let bytes = collapsed.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let at_boundary =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if at_boundary && bytes[i].is_ascii_lowercase() {
            let mut j = i;
            while j < len
                && (bytes[j].is_ascii_lowercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_')
            {
                j += 1;
            }
            if j > i && j < len && bytes[j] == b':' {
                let kind = &collapsed[i..j];
                let k = j + 1;
                if kind == "object" {
                    let mut m = k;
                    while m < len && bytes[m].is_ascii_hexdigit() {
                        m += 1;
                    }
                    if m - k >= 8 && (m == len || !bytes[m].is_ascii_alphanumeric()) {
                        out.push_str("object:*");
                        i = m;
                        continue;
                    }
                }
                let mut id_end = k;
                while id_end < len
                    && (bytes[id_end].is_ascii_alphanumeric()
                        || matches!(bytes[id_end], b'-' | b'_' | b'/' | b'.'))
                {
                    id_end += 1;
                }
                if id_end > k && id_end < len && bytes[id_end] == b'@' {
                    let rev_start = id_end + 1;
                    let mut rev_end = rev_start;
                    while rev_end < len && bytes[rev_end].is_ascii_digit() {
                        rev_end += 1;
                    }
                    if rev_end > rev_start
                        && (rev_end == len || !bytes[rev_end].is_ascii_alphanumeric())
                    {
                        out.push_str(kind);
                        out.push_str(":*");
                        i = rev_end;
                        continue;
                    }
                }
            }
        }
        if at_boundary && bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if (9..=13).contains(&(j - i))
                && (j == len || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_'))
            {
                out.push_str("<ts>");
                i = j;
                continue;
            }
        }
        let ch = collapsed[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clip_reason(reason: &str, max_chars: usize) -> String {
    let collapsed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn reject_tx(
    db: &rusqlite::Transaction<'_>,
    snapshot: &Snapshot,
    error: &str,
) -> Result<Option<RejectOutcome>> {
    let rejected_at = now();
    let response: Option<String> = db.query_row(
        "SELECT response FROM invocations WHERE id=?1",
        [&snapshot.invocation],
        |r| r.get(0),
    )?;
    let changed = db.execute(
        "UPDATE invocations SET state='rejected',updated=?2 WHERE id=?1 AND state='responded'",
        params![snapshot.invocation, rejected_at],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let latest_accepted: Option<(String, i64)> = db
        .query_row(
            "SELECT id, rowid FROM invocations
             WHERE work=?1 AND actor=?2 AND state='accepted'
               AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
               AND state NOT GLOB 'probe_*'
             ORDER BY rowid DESC LIMIT 1",
            params![snapshot.work, snapshot.actor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (latest_accepted_rowid, accepted_event_seq) =
        if let Some((acc_id, acc_rowid)) = latest_accepted {
            let event_seq: i64 = db.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work=?1 AND invocation=?2",
                params![snapshot.work, acc_id],
                |r| r.get(0),
            )?;
            let effects_last_event: i64 = db
                .query_row(
                    "SELECT COALESCE(CAST(json_extract(CAST(o.bytes AS TEXT), '$.last_event') AS INTEGER), 0)
                     FROM heads h JOIN objects o ON o.digest = h.digest
                     WHERE h.kind = 'decision_effects' AND h.id = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))",
                    [&acc_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            (Some(acc_rowid), event_seq.max(effects_last_event))
        } else {
            (None, 0)
        };
    let operator_seq = recovery::operator_reset_seq(db, &snapshot.work, &snapshot.actor)?;
    let last_reset_seq = accepted_event_seq.max(operator_seq);
    let mut stmt = db.prepare(
        "SELECT json_extract(CAST(o.bytes AS TEXT), '$.reason')
         FROM events e
         JOIN objects o ON o.digest = e.digest
         LEFT JOIN invocations inv ON inv.id = e.invocation
         WHERE e.work = ?1
           AND e.actor = 'runtime'
           AND e.target = ?2
           AND e.kind = 'decision_rejected'
           AND e.seq > ?3
           AND (?4 IS NULL OR inv.rowid IS NULL OR inv.rowid > ?4)
         ORDER BY e.seq ASC",
    )?;
    let prior_reasons: Vec<String> = stmt
        .query_map(
            params![
                snapshot.work,
                snapshot.actor,
                last_reset_seq,
                latest_accepted_rowid
            ],
            |r| Ok(r.get::<_, Option<String>>(0)?.unwrap_or_default()),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    let normalized_current = normalize_rejection_reason(error);
    let prior_same_streak = prior_reasons
        .iter()
        .rev()
        .take_while(|prior| normalize_rejection_reason(prior) == normalized_current)
        .count();
    let consecutive_rejections = prior_reasons.len() + 1;
    let same_reason_streak = prior_same_streak + 1;
    let safe_error = sanitize_user_facing_error_for_db(db, error);
    let pause_reason = if same_reason_streak >= MAX_SAME_REASON_REJECTION_STREAK {
        Some(format!(
            "Auto-paused after {same_reason_streak} consecutive identical decision rejections in {} (latest {}): {}",
            snapshot.work,
            snapshot.invocation,
            clip_reason(&safe_error, 200),
        ))
    } else if consecutive_rejections >= MAX_CONSECUTIVE_REJECTIONS {
        Some(format!(
            "Auto-paused after {consecutive_rejections} consecutive decision rejections in {} (latest {}): {}",
            snapshot.work,
            snapshot.invocation,
            clip_reason(&safe_error, 200),
        ))
    } else {
        None
    };
    let auto_paused = pause_reason.is_some();
    // Do NOT schedule not_before_unix when auto-pausing so pending_rejection returns None
    // and never keeps !watch alive or delays an immediate operator resume.
    let delay_seconds = if auto_paused {
        0
    } else {
        REJECTION_BACKOFF_SECONDS
            [(consecutive_rejections - 1).min(REJECTION_BACKOFF_SECONDS.len() - 1)]
    };
    let not_before_unix = (delay_seconds > 0).then(|| rejected_at.saturating_add(delay_seconds));

    let mut event_body = json!({
        "invocation": snapshot.invocation,
        "reason": safe_error,
        "rejected_response": response.map(|r| format!("object:{r}")),
        "effects_adopted": false,
        "consecutive_rejections": consecutive_rejections,
        "same_reason_streak": same_reason_streak,
        "delay_seconds": delay_seconds,
        "not_before_unix": not_before_unix,
        "automatic_retry": !auto_paused,
        "auto_paused": auto_paused,
        "max_consecutive_rejections": MAX_CONSECUTIVE_REJECTIONS,
        "max_same_reason_streak": MAX_SAME_REASON_REJECTION_STREAK,
    });
    if let Some(ref reason) = pause_reason {
        event_body["pause_reason"] = json!(reason);
    }
    store::event(
        db,
        &snapshot.work,
        "runtime",
        &snapshot.actor,
        "decision_rejected",
        &event_body,
        Some(&snapshot.invocation),
    )?;
    // Emit DecisionRejectionStreak friction on every rejection so a single streak
    // of 3 breaches homeostasis thresholds before the 4th rejection auto-pauses.
    {
        let surface_label = source_persona(db, snapshot)
            .ok()
            .map(|p| access_mode_surface_slug(p.provider.mode))
            .unwrap_or("direct_wire");
        super::homeostasis::record_runtime_friction(
            db,
            super::homeostasis::FrictionKind::DecisionRejectionStreak,
            surface_label,
            Some(&snapshot.actor),
            Some(&snapshot.work),
            &format!(
                "decision_rejected (streak={same_reason_streak}, consecutive={consecutive_rejections}, auto_paused={auto_paused}): {}",
                clip_reason(&safe_error, 240),
            ),
        );
    }
    let mut pause_applied = false;
    if let Some(ref reason) = pause_reason {
        let scope = format!("persona:{}", snapshot.actor);
        pause_applied = !runtime_pause_blocked_by_existing_control(db, &scope)?;
        if pause_applied {
            // MUST pass `None` as invocation so `Refused::load` / `provider_evidence::unadopted_reply`
            // never sees a `control` version or `control_changed` event tagged with `snapshot.invocation`.
            pause(db, &snapshot.actor, reason, None)?;
            let clip = clip_reason(reason, 240);
            let mut notified_works = BTreeSet::new();
            notified_works.insert(snapshot.work.clone());
            for part_rec in store::list(db, "participation")? {
                if part_rec.body["persona"].as_str() != Some(snapshot.actor.as_str()) {
                    continue;
                }
                if part_rec.body["declined"] == true
                    || !part_rec.body["departure"].is_null()
                    || !part_rec.body["closed_by_activity"].is_null()
                {
                    continue;
                }
                if let Some(w) = part_rec.body["work"].as_str().filter(|s| !s.is_empty()) {
                    let is_open = store::head(db, "work", w)?
                        .is_some_and(|wr| wr.body["phase"].as_str() != Some("dissolved"));
                    if is_open {
                        notified_works.insert(w.to_owned());
                    }
                }
            }
            for target_work in notified_works {
                store::event(
                    db,
                    &target_work,
                    "runtime",
                    "*",
                    "peer_paused",
                    &json!({"persona": snapshot.actor, "reason": clip}),
                    None,
                )?;
            }
        }
    }
    Ok(Some(RejectOutcome {
        safe_error,
        consecutive_rejections,
        same_reason_streak,
        delay_seconds,
        auto_paused,
        pause_reason,
        pause_applied,
    }))
}

fn reject(store: &mut Store, snapshot: &Snapshot, error: &str) -> Result<Option<RejectOutcome>> {
    retry_busy_transaction(store, |db| reject_tx(db, snapshot, error))
}

async fn reject_async(
    store: &mut AsyncStore,
    snapshot: &Snapshot,
    error: &str,
) -> Result<Option<RejectOutcome>> {
    let snap = snapshot.clone();
    let err = error.to_owned();
    store
        .retry_busy_tx(move |db| reject_tx(db, &snap, &err))
        .await
}

fn admission_paused(db: &rusqlite::Connection) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM controls WHERE scope='admission' AND state!='running')",[], |r| r.get(0))?)
}

const DEVELOPMENT_DUE_WAKE_COOLDOWN_SECS: i64 = 300;

struct DevelopmentWake {
    due_now: bool,
    next_at_unix: Option<i64>,
}

fn parse_experience_event_seq(handle: &str) -> Option<i64> {
    handle
        .strip_prefix("experience:event-")
        .and_then(|s| s.strip_suffix("@1"))
        .and_then(|s| s.parse::<i64>().ok())
}

fn development_due_wake(
    db: &rusqlite::Connection,
    part: &Participation,
    now_unix: i64,
) -> Result<DevelopmentWake> {
    if !part.accepted
        || part.declined
        || part.departure.is_some()
        || part.closed_by_activity.is_some()
    {
        return Ok(DevelopmentWake {
            due_now: false,
            next_at_unix: None,
        });
    }
    let Some(persona_rec) = store::head(db, "persona", &part.persona)? else {
        return Ok(DevelopmentWake {
            due_now: false,
            next_at_unix: None,
        });
    };
    if persona_rec.body["lifecycle"].as_str() == Some("retired")
        || persona_rec.body["model"].is_null()
    {
        return Ok(DevelopmentWake {
            due_now: false,
            next_at_unix: None,
        });
    }
    let has_any_dev: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
            WHERE h.kind = 'development'
              AND json_valid(CAST(o.bytes AS TEXT))
              AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?1
        )",
        [&part.persona],
        |r| r.get(0),
    )?;
    if !has_any_dev {
        return Ok(DevelopmentWake {
            due_now: false,
            next_at_unix: None,
        });
    }
    let current_epoch = persona_rec.body["epoch"].as_u64().unwrap_or(0);
    let latest_accepted: Option<(String, i64, String)> = db
        .query_row(
            "SELECT id, updated, snapshot
             FROM invocations
             WHERE actor = ?1
               AND state = 'accepted'
               AND id NOT LIKE 'probe-%'
               AND id NOT LIKE 'appr-%'
             ORDER BY rowid DESC
             LIMIT 1",
            [&part.persona],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (last_decision_unix, last_seen_seq) =
        if let Some((inv_id, updated_ts, snap_digest)) = latest_accepted {
            if let Ok(snap) = store::object::<Snapshot>(db, &snap_digest) {
                if snap.epoch == current_epoch {
                    let effects_last: i64 = db
                        .query_row(
                            "SELECT COALESCE(CAST(json_extract(CAST(o.bytes AS TEXT), '$.last_event') AS INTEGER), 0)
                             FROM heads h JOIN objects o ON o.digest = h.digest
                             WHERE h.kind = 'decision_effects' AND h.id = ?1
                               AND json_valid(CAST(o.bytes AS TEXT))",
                            [&inv_id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .unwrap_or(0);
                    let seen = snap
                        .observation_through
                        .max(snap.cursor)
                        .max(part.cursor)
                        .max(effects_last);
                    (Some(updated_ts), Some(seen))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

    let open_wait_works: BTreeSet<String> = store::list(db, "participation")?
        .into_iter()
        .filter_map(|rec| {
            if rec.body["persona"].as_str() != Some(part.persona.as_str()) {
                return None;
            }
            let p: Participation = serde_json::from_value(rec.body).ok()?;
            if !p.accepted
                || p.declined
                || p.departure.is_some()
                || p.closed_by_activity.is_some()
                || !matches!(p.continuation, Continuation::Wait { .. })
            {
                return None;
            }
            let is_open = store::head(db, "work", &p.work)
                .ok()
                .flatten()
                .is_some_and(|w| w.body["phase"].as_str() != Some("dissolved"));
            is_open.then_some(p.work)
        })
        .collect();
    let fallback_work = open_wait_works.iter().next().map(String::as_str);

    let items = super::development::index(db, &part.persona)?;
    let mut due_now = false;
    let mut next_at_unix: Option<i64> = None;
    for item in &items {
        if matches!(
            item["disposition"].as_str(),
            Some("closed_no_change" | "rejected")
        ) {
            continue;
        }
        let preferred_work = item["revisit"]["work"]
            .as_str()
            .map(super::development::normalize_revisit_work)
            .filter(|w| !w.is_empty() && open_wait_works.contains(*w))
            .or_else(|| {
                item["follow_up_ready"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|f| f["work"].as_str())
                    .filter(|w| open_wait_works.contains(*w))
            })
            .or_else(|| {
                item["origin_work"]
                    .as_str()
                    .filter(|w| open_wait_works.contains(*w))
            })
            .or(fallback_work);
        if preferred_work != Some(part.work.as_str()) {
            continue;
        }
        if let Some(at_unix) = item["revisit"]["at_unix"].as_i64() {
            if at_unix > now_unix {
                next_at_unix = min_timestamp(next_at_unix, Some(at_unix));
            }
        }

        let mut has_trigger = false;
        let mut is_fresh = false;

        if item["due_by_time"] == true {
            has_trigger = true;
            if let Some(at_unix) = item["revisit"]["at_unix"].as_i64() {
                if last_decision_unix.is_none_or(|ts| at_unix > ts) {
                    is_fresh = true;
                }
            } else if last_decision_unix.is_none() {
                is_fresh = true;
            }
        }
        if let Some(match_seq) = item["matching_experience"]
            .as_str()
            .and_then(parse_experience_event_seq)
        {
            has_trigger = true;
            if last_seen_seq.is_none_or(|seen| match_seq > seen) {
                is_fresh = true;
            }
        }
        if let Some(ready_list) = item["follow_up_ready"].as_array().filter(|a| !a.is_empty()) {
            has_trigger = true;
            let max_outcome_seq = ready_list
                .iter()
                .filter_map(|f| f["outcome"].as_str().and_then(parse_experience_event_seq))
                .max();
            if max_outcome_seq
                .is_some_and(|seq| last_seen_seq.is_none_or(|seen| seq > seen))
                || last_decision_unix.is_none()
            {
                is_fresh = true;
            }
        }

        if has_trigger
            && (is_fresh
                || last_decision_unix.is_none_or(|ts| {
                    now_unix >= ts.saturating_add(DEVELOPMENT_DUE_WAKE_COOLDOWN_SECS)
                }))
        {
            due_now = true;
            break;
        }
    }
    Ok(DevelopmentWake {
        due_now,
        next_at_unix,
    })
}

fn continuation_admissible(db: &rusqlite::Connection, work: &str, actor: &str) -> Result<bool> {
    let Some(record) = store::head(db, "participation", &format!("{work}/{actor}"))? else {
        return Ok(false);
    };
    let part: Participation = serde_json::from_value(record.body)?;
    if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
        return Ok(false);
    }
    let Some(persona_record) = store::head(db, "persona", actor)? else {
        return Ok(false);
    };
    if persona_record.body["lifecycle"].as_str() == Some("retired") {
        return Ok(false);
    }
    let has_pending_outbox: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE actor=?1 AND work=?2 AND state='pending')",
        params![actor, work],
        |r| r.get(0),
    )?;
    if has_pending_outbox {
        return Ok(false);
    }
    if actor_has_active_assessment_outbox(db, actor)? {
        return Ok(false);
    }
    let has_inflight: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations
            WHERE actor=?1
              AND state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched')
         ) OR EXISTS(
            SELECT 1 FROM outbox WHERE actor=?1 AND state='dispatched'
         )",
        [actor],
        |r| r.get(0),
    )?;
    if has_inflight {
        return Ok(false);
    }
    let current_unix = now();
    let continuation_ready = part.pending_resume.is_some()
        || match &part.continuation {
            Continuation::Ready { .. } => true,
            Continuation::Stop { .. } => false,
            Continuation::Wait { wake_at_unix, .. } => {
                (*wake_at_unix).is_some_and(|t| t <= current_unix)
                    || store::waiting_arrival(db, &part)?
                    || development_due_wake(db, &part, current_unix)?.due_now
            }
        };
    if !continuation_ready {
        return Ok(false);
    }
    if let Some(pending_recovery) = recovery::pending_for_work(db, Some(work), actor)? {
        let not_before = pending_recovery["not_before_unix"]
            .as_i64()
            .ok_or_else(|| failure("invalid retained inference recovery time"))?;
        if current_unix < not_before {
            return Ok(false);
        }
    }
    if recovery::pending_rejection(db, work, actor)?.is_some() {
        return Ok(false);
    }
    Ok(true)
}

fn binding_surface_kind(binding: &WorkspaceProviderBinding) -> Option<crate::fabric::PoolSurfaceKind> {
    match binding {
        WorkspaceProviderBinding::Codex(_) => {
            Some(crate::fabric::PoolSurfaceKind::ChatgptCodexResponses)
        }
        WorkspaceProviderBinding::PlatformKeyFile { .. } => {
            Some(crate::fabric::PoolSurfaceKind::PlatformApi)
        }
        WorkspaceProviderBinding::OpenRouterKeyFile { .. } => {
            Some(crate::fabric::PoolSurfaceKind::OpenRouterApi)
        }
        WorkspaceProviderBinding::AnthropicKeyFile { .. } => {
            Some(crate::fabric::PoolSurfaceKind::AnthropicApiKey)
        }
        WorkspaceProviderBinding::GeminiKeyFile { .. } => {
            Some(crate::fabric::PoolSurfaceKind::GeminiApiCredits)
        }
        WorkspaceProviderBinding::ApiKeyEnv { mode, .. } => access_mode_pool_surface(*mode),
        WorkspaceProviderBinding::RemoteEndpoint(_) => {
            Some(crate::fabric::PoolSurfaceKind::RemoteEndpoint)
        }
        WorkspaceProviderBinding::LocalLlm(_) => Some(crate::fabric::PoolSurfaceKind::LocalLlm),
        WorkspaceProviderBinding::ColabCli(_) => Some(crate::fabric::PoolSurfaceKind::ColabCu),
        WorkspaceProviderBinding::AcpCli(acp) => acp
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .and_then(crate::fabric::parse_surface_kind),
    }
}

fn normalize_acp_agent_slug(raw: Option<&str>) -> String {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "auto".to_owned();
    };
    if trimmed.eq_ignore_ascii_case("auto") {
        return "auto".to_owned();
    }
    crate::fabric::parse_surface_kind(trimmed)
        .map(|k| k.surface_slug().to_owned())
        .unwrap_or_else(|| trimmed.to_ascii_lowercase())
}

fn binding_matches_current_settings(
    binding: &WorkspaceProviderBinding,
    current: &provider::DirectSettings,
) -> bool {
    if binding.access_mode() != current.mode {
        return false;
    }
    match binding {
        WorkspaceProviderBinding::LocalLlm(l) => {
            let mut norm = l.clone();
            norm.normalize();
            let b_ep = crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok();
            let c_ep = current
                .endpoint_url
                .as_deref()
                .and_then(|u| crate::local_llm::normalize_loopback_endpoint_base(u).ok());
            b_ep.is_none() || c_ep.is_none() || b_ep == c_ep
        }
        WorkspaceProviderBinding::ColabCli(c) => {
            let mut norm = c.clone();
            norm.normalize();
            let b_ep = crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base).ok();
            let c_ep = current
                .endpoint_url
                .as_deref()
                .and_then(|u| crate::colab_cli::normalize_colab_endpoint_base(u).ok());
            b_ep.is_none() || c_ep.is_none() || b_ep == c_ep
        }
        WorkspaceProviderBinding::RemoteEndpoint(r) => {
            let b_ep = crate::provider::capability_probe::normalize_remote_endpoint_base(
                &r.endpoint_base,
            )
            .ok();
            let c_ep = current.endpoint_url.as_deref().and_then(|u| {
                crate::provider::capability_probe::normalize_remote_endpoint_base(u).ok()
            });
            b_ep.is_none() || c_ep.is_none() || b_ep == c_ep
        }
        WorkspaceProviderBinding::ApiKeyEnv { env, .. } => {
            let trimmed = env.trim();
            matches!(
                &current.credentials,
                provider::CredentialReference::ApiKey { key_env, .. }
                    if key_env.env == trimmed
            )
        }
        WorkspaceProviderBinding::PlatformKeyFile { .. }
        | WorkspaceProviderBinding::OpenRouterKeyFile { .. }
        | WorkspaceProviderBinding::AnthropicKeyFile { .. }
        | WorkspaceProviderBinding::GeminiKeyFile { .. } => {
            super::platform_key::uses_key_file_binding(current)
        }
        WorkspaceProviderBinding::AcpCli(acp) => {
            normalize_acp_agent_slug(acp.agent.as_deref())
                == normalize_acp_agent_slug(current.acp_agent.as_deref())
        }
        WorkspaceProviderBinding::Codex(_) => true,
    }
}

fn primary_binding_from_config(cfg: &Config) -> Option<(String, WorkspaceProviderBinding)> {
    if let Some(local) = &cfg.local_llm {
        return Some((
            "primary:local_llm".to_owned(),
            WorkspaceProviderBinding::LocalLlm(local.clone()),
        ));
    }
    if let Some(colab) = &cfg.colab_cli {
        return Some((
            "primary:colab_cli".to_owned(),
            WorkspaceProviderBinding::ColabCli(colab.clone()),
        ));
    }
    if let Some(remote) = &cfg.remote_endpoint {
        return Some((
            "primary:remote_endpoint".to_owned(),
            WorkspaceProviderBinding::RemoteEndpoint(remote.clone()),
        ));
    }
    if let Some(acp) = &cfg.acp_cli {
        return Some((
            "primary:acp_cli".to_owned(),
            WorkspaceProviderBinding::AcpCli(acp.clone()),
        ));
    }
    if let Some(route) = &cfg.auth_route {
        return Some((
            "primary:codex".to_owned(),
            WorkspaceProviderBinding::Codex(route.clone()),
        ));
    }
    if let Some(path) = &cfg.platform_key_file {
        return Some((
            "primary:platform_key_file".to_owned(),
            WorkspaceProviderBinding::PlatformKeyFile { path: path.clone() },
        ));
    }
    if let Some(path) = &cfg.openrouter_key_file {
        return Some((
            "primary:openrouter_key_file".to_owned(),
            WorkspaceProviderBinding::OpenRouterKeyFile { path: path.clone() },
        ));
    }
    if let Some(path) = &cfg.anthropic_key_file {
        return Some((
            "primary:anthropic_key_file".to_owned(),
            WorkspaceProviderBinding::AnthropicKeyFile { path: path.clone() },
        ));
    }
    if let Some(path) = &cfg.gemini_key_file {
        return Some((
            "primary:gemini_key_file".to_owned(),
            WorkspaceProviderBinding::GeminiKeyFile { path: path.clone() },
        ));
    }
    None
}

fn binding_canonical_identity(binding: &WorkspaceProviderBinding) -> String {
    match binding {
        WorkspaceProviderBinding::Codex(_) => "codex".to_owned(),
        WorkspaceProviderBinding::PlatformKeyFile { .. } => "surface:platform_api".to_owned(),
        WorkspaceProviderBinding::OpenRouterKeyFile { .. } => "surface:openrouter_api".to_owned(),
        WorkspaceProviderBinding::AnthropicKeyFile { .. } => {
            "surface:anthropic_api_key".to_owned()
        }
        WorkspaceProviderBinding::GeminiKeyFile { .. } => "surface:gemini_api_credits".to_owned(),
        WorkspaceProviderBinding::ApiKeyEnv { mode, env, .. } => {
            if let Some(kind) = access_mode_pool_surface(*mode) {
                format!("surface:{}", kind.surface_slug())
            } else {
                format!("api_env:{}:{}", mode.destination(), env.trim())
            }
        }
        WorkspaceProviderBinding::LocalLlm(local) => {
            let mut n = local.clone();
            n.normalize();
            let ep = crate::local_llm::normalize_loopback_endpoint_base(&n.endpoint_base)
                .unwrap_or(n.endpoint_base);
            format!("local_llm:{ep}")
        }
        WorkspaceProviderBinding::ColabCli(colab) => {
            let mut n = colab.clone();
            n.normalize();
            let ep = crate::colab_cli::normalize_colab_endpoint_base(&n.endpoint_base)
                .unwrap_or(n.endpoint_base);
            format!("colab_cli:{ep}")
        }
        WorkspaceProviderBinding::RemoteEndpoint(remote) => {
            let ep = crate::provider::capability_probe::normalize_remote_endpoint_base(
                &remote.endpoint_base,
            )
            .unwrap_or_else(|_| remote.endpoint_base.trim().to_owned());
            format!("remote_endpoint:{ep}")
        }
        WorkspaceProviderBinding::AcpCli(acp) => {
            format!("acp:{}", normalize_acp_agent_slug(acp.agent.as_deref()))
        }
    }
}

fn current_settings_privacy_tier(
    current: &provider::DirectSettings,
) -> crate::fabric::PrivacyTier {
    access_mode_privacy_tier(current.mode)
}

fn max_subscription_value_tier_rank(tier: crate::fabric::PrivacyTier) -> u8 {
    match tier {
        crate::fabric::PrivacyTier::SelfHostedPrivate => 0,
        crate::fabric::PrivacyTier::ConsumerPlan => 1,
        crate::fabric::PrivacyTier::PaidApiZeroRetention => 2,
    }
}

fn balanced_elastic_pressure(saturation: f64, headroom: f64) -> f64 {
    let sat = if saturation.is_finite() {
        saturation.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let hr = if headroom.is_finite() {
        headroom.clamp(0.0, 1.0)
    } else {
        1.0
    };
    0.5 * sat + 0.5 * (1.0 - hr)
}

#[derive(Clone, Copy, Debug)]
struct SurfaceMetrics {
    unavailable: bool,
    momentarily_busy: bool,
    saturation: f64,
    headroom: f64,
    spacing_wait_ms: u64,
}

fn surface_metrics_from_snapshot(
    kind: crate::fabric::PoolSurfaceKind,
    snap: Option<&crate::fabric::SurfaceSafetySnapshot>,
    now_unix: u64,
) -> SurfaceMetrics {
    let unavailable = snap.is_some_and(|s| is_surface_snapshot_unavailable(s, now_unix));
    let snap_busy = snap.is_some_and(|s| is_surface_snapshot_momentarily_busy(s, now_unix));
    let snap_conc_sat = snap
        .map(|s| {
            (s.active_inflight as f64 / s.envelope.max_concurrent_inflight.max(1) as f64)
                .clamp(0.0, 1.0)
        })
        .unwrap_or(0.0);
    let velocity_pressure = snap
        .map(|s| {
            let mut p = 0.0f64;
            if let Some(lim) = s.envelope.max_requests_per_minute {
                p = p.max((s.used_last_minute as f64 / lim.max(1) as f64).clamp(0.0, 1.0));
            }
            if let Some(lim) = s.envelope.max_requests_per_hour {
                p = p.max((s.used_last_hour as f64 / lim.max(1) as f64).clamp(0.0, 1.0));
            }
            if let Some(lim) = s.envelope.max_requests_per_day {
                p = p.max((s.used_last_day as f64 / lim.max(1) as f64).clamp(0.0, 1.0));
            }
            p
        })
        .unwrap_or(0.0);
    let base_headroom = snap
        .and_then(|s| s.effective_headroom_at(now_unix))
        .filter(|h| h.is_finite())
        .map(|h| h.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    let spacing_wait_ms = snap.map(|s| s.spacing_wait_ms).unwrap_or(0);

    let (gate_full, gate_sat) = match kind {
        crate::fabric::PoolSurfaceKind::LocalLlm => LOCAL_LLM_DISPATCH_GATE
            .get()
            .map(|g| {
                let (in_flight, max_p) = g.semaphore.utilization();
                let denom = max_p.max(1);
                (
                    in_flight >= denom,
                    (in_flight as f64 / denom as f64).clamp(0.0, 1.0),
                )
            })
            .unwrap_or((false, 0.0)),
        crate::fabric::PoolSurfaceKind::ColabCu => COLAB_CLI_DISPATCH_GATE
            .get()
            .map(|g| {
                let (in_flight, max_p) = g.semaphore.utilization();
                let denom = max_p.max(1);
                (
                    in_flight >= denom,
                    (in_flight as f64 / denom as f64).clamp(0.0, 1.0),
                )
            })
            .unwrap_or((false, 0.0)),
        _ => (false, 0.0),
    };

    SurfaceMetrics {
        unavailable,
        momentarily_busy: !unavailable && (snap_busy || gate_full),
        saturation: snap_conc_sat.max(gate_sat).max(velocity_pressure),
        headroom: base_headroom.min((1.0 - velocity_pressure).clamp(0.0, 1.0)),
        spacing_wait_ms,
    }
}

fn acp_surface_disabled_by_enrolled_pools(
    pools: &[crate::fabric::EnrolledPool],
    kind: crate::fabric::PoolSurfaceKind,
) -> bool {
    let mut found_any = false;
    for pool in pools {
        if crate::fabric::parse_surface_kind(&pool.surface) == Some(kind) {
            found_any = true;
            if pool.enabled {
                return false;
            }
        }
    }
    found_any
}

fn compare_surface_metrics(a: &SurfaceMetrics, b: &SurfaceMetrics) -> std::cmp::Ordering {
    balanced_elastic_pressure(a.saturation, a.headroom)
        .total_cmp(&balanced_elastic_pressure(b.saturation, b.headroom))
        .then_with(|| a.saturation.total_cmp(&b.saturation))
        .then_with(|| b.headroom.total_cmp(&a.headroom))
        .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
}

fn acp_auto_surface_metrics(
    installed_ids: &[&str],
    pools: &[crate::fabric::EnrolledPool],
    snapshot_for: &impl Fn(
        crate::fabric::PoolSurfaceKind,
    ) -> Option<crate::fabric::SurfaceSafetySnapshot>,
    now_unix: u64,
) -> SurfaceMetrics {
    let mut best_idle: Option<SurfaceMetrics> = None;
    let mut best_busy: Option<SurfaceMetrics> = None;
    let mut seen_surfaces = BTreeSet::new();

    for id in installed_ids {
        let m = match crate::fabric::parse_installed_cli_acp_surface(id) {
            Some(kind) => {
                if !seen_surfaces.insert(kind) {
                    continue;
                }
                if acp_surface_disabled_by_enrolled_pools(pools, kind) {
                    SurfaceMetrics {
                        unavailable: true,
                        momentarily_busy: false,
                        saturation: 1.0,
                        headroom: 0.0,
                        spacing_wait_ms: 0,
                    }
                } else {
                    let snap = snapshot_for(kind);
                    surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
                }
            }
            None => SurfaceMetrics {
                unavailable: false,
                momentarily_busy: false,
                saturation: 0.0,
                headroom: 1.0,
                spacing_wait_ms: 0,
            },
        };
        if m.unavailable {
            continue;
        }
        if m.momentarily_busy {
            if best_busy
                .as_ref()
                .is_none_or(|prev| compare_surface_metrics(&m, prev).is_lt())
            {
                best_busy = Some(m);
            }
        } else if best_idle
            .as_ref()
            .is_none_or(|prev| compare_surface_metrics(&m, prev).is_lt())
        {
            best_idle = Some(m);
        }
    }

    if let Some(idle) = best_idle {
        idle
    } else if let Some(busy) = best_busy {
        busy
    } else {
        SurfaceMetrics {
            unavailable: true,
            momentarily_busy: false,
            saturation: 1.0,
            headroom: 0.0,
            spacing_wait_ms: 0,
        }
    }
}

fn select_elastic_rebind_candidates_with_registry(
    registry: &crate::fabric::FabricRegistry,
    cfg: &Config,
    current: &provider::DirectSettings,
    now_ms: u64,
) -> Vec<(String, WorkspaceProviderBinding, String)> {
    if !cfg.elastic_pool_routing {
        return Vec::new();
    }
    let installed = provider::acp::list_installed_acp_brain_agents();
    let installed_ids: Vec<&str> = installed.iter().map(|d| d.id.as_str()).collect();
    select_elastic_rebind_candidates_with_registry_and_installed_acp(
        registry,
        cfg,
        current,
        now_ms,
        &installed_ids,
    )
}

fn select_elastic_rebind_candidates_with_registry_and_installed_acp(
    registry: &crate::fabric::FabricRegistry,
    cfg: &Config,
    current: &provider::DirectSettings,
    now_ms: u64,
    installed_acp_ids: &[&str],
) -> Vec<(String, WorkspaceProviderBinding, String)> {
    if !cfg.elastic_pool_routing {
        return Vec::new();
    }
    let strategy = env_routing_strategy_override().unwrap_or_else(|| {
        registry
            .get_routing_strategy()
            .unwrap_or(crate::fabric::RoutingStrategy::StrictZeroRetention)
    });
    let effective_strict = effective_strict_zero_retention(cfg, Some(registry));
    let now_unix = now_ms / 1000;
    let pools = registry.list_pools().unwrap_or_default();
    let safety_map: std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    > = registry
        .list_surface_safety(now_ms)
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.surface, s))
        .collect();

    let snapshot_for = |kind: crate::fabric::PoolSurfaceKind| {
        safety_map
            .get(&kind)
            .cloned()
            .or_else(|| registry.surface_safety_snapshot(kind, None, now_ms).ok())
    };

    let current_tier = current_settings_privacy_tier(current);
    let (current_metrics, current_slug): (SurfaceMetrics, String) =
        if current.mode == provider::AccessMode::Acp {
            let explicit = current
                .acp_agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                .and_then(crate::fabric::parse_installed_cli_acp_surface);
            if let Some(kind) = explicit {
                let m = if acp_surface_disabled_by_enrolled_pools(&pools, kind) {
                    SurfaceMetrics {
                        unavailable: true,
                        momentarily_busy: false,
                        saturation: 1.0,
                        headroom: 0.0,
                        spacing_wait_ms: 0,
                    }
                } else {
                    let snap = snapshot_for(kind);
                    surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
                };
                (m, kind.surface_slug().to_owned())
            } else {
                let m = acp_auto_surface_metrics(
                    installed_acp_ids,
                    &pools,
                    &snapshot_for,
                    now_unix,
                );
                let slug = if m.unavailable {
                    "all_acp_surfaces".to_owned()
                } else {
                    "acp".to_owned()
                };
                (m, slug)
            }
        } else if let Some(kind) = resolve_telemetry_surface(current.mode, None, None) {
            let snap = snapshot_for(kind);
            (
                surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix),
                kind.surface_slug().to_owned(),
            )
        } else {
            (
                SurfaceMetrics {
                    unavailable: false,
                    momentarily_busy: false,
                    saturation: 0.0,
                    headroom: 1.0,
                    spacing_wait_ms: 0,
                },
                current.mode.destination().to_owned(),
            )
        };

    enum RebindTrigger {
        MandatoryStrictEviction(String),
        SpilloverUnavailable(String),
        SpilloverBusy(String),
        ProactiveReclaim(String),
        ProactiveSpread(String),
    }

    let trigger = if effective_strict && current_tier == crate::fabric::PrivacyTier::ConsumerPlan {
        Some(RebindTrigger::MandatoryStrictEviction(
            "elastic_rebind:strict_zero_retention_evict_consumer_plan".to_owned(),
        ))
    } else if current_metrics.unavailable {
        Some(RebindTrigger::SpilloverUnavailable(format!(
            "elastic_rebind:current_surface_unavailable:{current_slug}"
        )))
    } else if current_metrics.momentarily_busy {
        Some(RebindTrigger::SpilloverBusy(format!(
            "elastic_rebind:current_surface_busy:{current_slug}"
        )))
    } else if strategy == crate::fabric::RoutingStrategy::MaxSubscriptionValue
        && !effective_strict
        && current_tier != crate::fabric::PrivacyTier::SelfHostedPrivate
    {
        Some(RebindTrigger::ProactiveReclaim(format!(
            "elastic_rebind:max_subscription_value_reclaim:{current_slug}"
        )))
    } else if strategy == crate::fabric::RoutingStrategy::BalancedElastic
        && (current_metrics.saturation > 0.0 || current_metrics.headroom < 0.50)
    {
        Some(RebindTrigger::ProactiveSpread(format!(
            "elastic_rebind:balanced_elastic_spread:{current_slug}"
        )))
    } else {
        None
    };

    let Some(trigger) = trigger else {
        return Vec::new();
    };

    // Merge candidates in strict precedence:
    // (1) explicit cfg.provider_bindings,
    // (2) primary_binding_from_config(cfg),
    // (3) connection::discover_elastic_bindings_from_fabric(cfg, registry, effective_strict).
    let mut merged: Vec<(String, WorkspaceProviderBinding)> = Vec::new();
    let mut seen_keys = BTreeSet::<String>::new();
    let mut seen_identities = BTreeSet::<String>::new();

    for (key, binding) in &cfg.provider_bindings {
        seen_keys.insert(key.clone());
        seen_identities.insert(binding_canonical_identity(binding));
        merged.push((key.clone(), binding.clone()));
    }
    if let Some((key, binding)) = primary_binding_from_config(cfg) {
        let ident = binding_canonical_identity(&binding);
        if !seen_keys.contains(&key) && !seen_identities.contains(&ident) {
            seen_keys.insert(key.clone());
            seen_identities.insert(ident);
            merged.push((key, binding));
        }
    }
    for (key, binding) in
        super::connection::discover_elastic_bindings_from_fabric(cfg, registry, effective_strict)
    {
        let ident = binding_canonical_identity(&binding);
        if !seen_keys.contains(&key) && !seen_identities.contains(&ident) {
            seen_keys.insert(key.clone());
            seen_identities.insert(ident);
            merged.push((key, binding));
        }
    }

    struct RankedCandidate {
        key: String,
        binding: WorkspaceProviderBinding,
        tier: crate::fabric::PrivacyTier,
        momentarily_busy: bool,
        saturation: f64,
        headroom: f64,
        spacing_wait_ms: u64,
    }

    let current_pressure =
        balanced_elastic_pressure(current_metrics.saturation, current_metrics.headroom);
    let current_rank = max_subscription_value_tier_rank(current_tier);

    let mut candidates = Vec::new();
    for (key, binding) in merged {
        if effective_strict && !binding.is_confidential_safe() {
            continue;
        }
        if binding_matches_current_settings(&binding, current) {
            continue;
        }
        if binding.validate().is_err() {
            continue;
        }
        let metrics = match &binding {
            WorkspaceProviderBinding::AcpCli(acp) => {
                let explicit = acp
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                    .and_then(crate::fabric::parse_installed_cli_acp_surface);
                if let Some(kind) = explicit {
                    if acp_surface_disabled_by_enrolled_pools(&pools, kind) {
                        continue;
                    }
                    let snap = snapshot_for(kind);
                    surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
                } else {
                    acp_auto_surface_metrics(
                        installed_acp_ids,
                        &pools,
                        &snapshot_for,
                        now_unix,
                    )
                }
            }
            other => {
                let Some(kind) = binding_surface_kind(other) else {
                    continue;
                };
                let snap = snapshot_for(kind);
                surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix)
            }
        };

        if metrics.unavailable {
            continue;
        }

        let tier = binding.privacy_tier();
        match &trigger {
            RebindTrigger::MandatoryStrictEviction(_)
            | RebindTrigger::SpilloverUnavailable(_) => {}
            RebindTrigger::SpilloverBusy(_) => {
                // Only spill from a momentarily busy surface to a healthy idle surface.
                if metrics.momentarily_busy {
                    continue;
                }
                // Under MaxSubscriptionValue, NEVER spill to PaidApiZeroRetention just because
                // subscription slots are momentarily busy — wait briefly on local ACP pacing.
                if strategy == crate::fabric::RoutingStrategy::MaxSubscriptionValue
                    && tier == crate::fabric::PrivacyTier::PaidApiZeroRetention
                {
                    continue;
                }
            }
            RebindTrigger::ProactiveReclaim(_) => {
                if max_subscription_value_tier_rank(tier) >= current_rank
                    || metrics.momentarily_busy
                    || metrics.spacing_wait_ms > 0
                {
                    continue;
                }
            }
            RebindTrigger::ProactiveSpread(_) => {
                let cand_pressure =
                    balanced_elastic_pressure(metrics.saturation, metrics.headroom);
                if cand_pressure + 0.15 >= current_pressure
                    || metrics.momentarily_busy
                    || metrics.spacing_wait_ms > 0
                {
                    continue;
                }
            }
        }

        candidates.push(RankedCandidate {
            key,
            binding,
            tier,
            momentarily_busy: metrics.momentarily_busy,
            saturation: metrics.saturation,
            headroom: metrics.headroom,
            spacing_wait_ms: metrics.spacing_wait_ms,
        });
    }

    match strategy {
        crate::fabric::RoutingStrategy::MaxSubscriptionValue => {
            candidates.sort_by(|a, b| {
                max_subscription_value_tier_rank(a.tier)
                    .cmp(&max_subscription_value_tier_rank(b.tier))
                    .then_with(|| a.momentarily_busy.cmp(&b.momentarily_busy))
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        crate::fabric::RoutingStrategy::BalancedElastic => {
            candidates.sort_by(|a, b| {
                a.momentarily_busy
                    .cmp(&b.momentarily_busy)
                    .then_with(|| {
                        balanced_elastic_pressure(a.saturation, a.headroom)
                            .total_cmp(&balanced_elastic_pressure(b.saturation, b.headroom))
                    })
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| b.tier.cmp(&a.tier))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        crate::fabric::RoutingStrategy::StrictZeroRetention => {
            candidates.sort_by(|a, b| {
                b.tier
                    .cmp(&a.tier)
                    .then_with(|| a.momentarily_busy.cmp(&b.momentarily_busy))
                    .then_with(|| a.saturation.total_cmp(&b.saturation))
                    .then_with(|| b.headroom.total_cmp(&a.headroom))
                    .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
    }

    let reason = match trigger {
        RebindTrigger::MandatoryStrictEviction(r)
        | RebindTrigger::SpilloverUnavailable(r)
        | RebindTrigger::SpilloverBusy(r)
        | RebindTrigger::ProactiveReclaim(r)
        | RebindTrigger::ProactiveSpread(r) => r,
    };

    candidates
        .into_iter()
        .map(|c| (c.key, c.binding, reason.clone()))
        .collect()
}

fn select_elastic_rebind_candidates_blocking(
    cfg: &Config,
    current: &provider::DirectSettings,
) -> Vec<(String, WorkspaceProviderBinding, String)> {
    if !cfg.elastic_pool_routing {
        return Vec::new();
    }
    let Ok(registry) = crate::fabric::FabricRegistry::open_default() else {
        return Vec::new();
    };
    select_elastic_rebind_candidates_with_registry(&registry, cfg, current, now_unix_ms())
}

fn has_active_character_evolution_work(
    db: &rusqlite::Connection,
    persona: &Persona,
) -> Result<bool> {
    if persona.model.is_none() {
        return Ok(true);
    }
    let active_model = persona.model.as_deref().unwrap_or("");
    let has_open_candidate: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
            WHERE h.kind = 'candidate'
              AND json_valid(CAST(o.bytes AS TEXT))
              AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?1
              AND json_extract(CAST(o.bytes AS TEXT), '$.predecessor') = ?2
              AND json_extract(CAST(o.bytes AS TEXT), '$.model') != ?2
        )",
        params![persona.id, active_model],
        |r| r.get(0),
    )?;
    if has_open_candidate {
        return Ok(true);
    }
    let has_active_dev: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM heads h JOIN objects o ON o.digest = h.digest
            WHERE h.kind = 'development'
              AND json_valid(CAST(o.bytes AS TEXT))
              AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?1
              AND json_extract(CAST(o.bytes AS TEXT), '$.interpretation.disposition') IN ('proposed', 'assessed')
        )",
        [&persona.id],
        |r| r.get(0),
    )?;
    Ok(has_active_dev)
}

async fn maybe_elastic_rebind_before_snapshot(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    cfg: &Config,
    current_settings: &provider::DirectSettings,
) -> Result<Option<provider::DirectSettings>> {
    if !cfg.elastic_pool_routing {
        return Ok(None);
    }
    let actor_precheck = actor.to_owned();
    let (defer_for_assessment, protect_character_evolution, before_model_pkg) = store
        .retry_busy(move |s| -> Result<_> {
            if actor_has_active_assessment_outbox(&s.db, &actor_precheck)? {
                return Ok((true, false, None));
            }
            let Some(rec) = store::head(&s.db, "persona", &actor_precheck)? else {
                return Ok((false, false, None));
            };
            let persona: Persona = serde_json::from_value(rec.body)?;
            let protect = has_active_character_evolution_work(&s.db, &persona)?;
            let before_pkg = persona
                .model
                .as_deref()
                .map(|digest| store::object::<ModelPackage>(&s.db, digest))
                .transpose()?;
            Ok((false, protect, before_pkg))
        })
        .await?;
    if defer_for_assessment {
        return Ok(None);
    }

    let cfg_clone = cfg.clone();
    let settings_clone = current_settings.clone();
    let candidates = tokio::task::spawn_blocking(move || {
        select_elastic_rebind_candidates_blocking(&cfg_clone, &settings_clone)
    })
    .await
    .unwrap_or_default();

    let current_is_small_local = matches!(
        current_settings.mode,
        provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
    );

    for (binding_key, binding, reason) in candidates {
        let target_is_small_local = matches!(
            binding,
            WorkspaceProviderBinding::LocalLlm(_) | WorkspaceProviderBinding::ColabCli(_)
        );
        let is_mandatory_or_unavailable = reason.starts_with("elastic_rebind:strict_zero_retention_evict_")
            || reason.starts_with("elastic_rebind:current_surface_unavailable:");
        if protect_character_evolution
            && !current_is_small_local
            && target_is_small_local
            && !is_mandatory_or_unavailable
        {
            continue;
        }
        let actor_owned = actor.to_owned();
        let key_owned = binding_key.clone();
        let binding_owned = binding.clone();
        let reason_owned = reason.clone();
        let before_pkg_clone = before_model_pkg.clone();
        // Run via `retry_busy` (not `retry_busy_write`) so `WORKSPACE_DB_WRITE_LOCKS`
        // is never held across slow HTTP probes inside `bind_single_persona_elastic_route`;
        // the underlying SQLite commit remains serialized by `BEGIN IMMEDIATE`.
        match store
            .retry_busy(move |s| {
                if actor_has_active_assessment_outbox(&s.db, &actor_owned)? {
                    return Ok(None);
                }
                let res = super::connection::bind_single_persona_elastic_route(
                    s,
                    &actor_owned,
                    &key_owned,
                    &binding_owned,
                    &reason_owned,
                )?;
                if res.is_some() {
                    let after_pkg = load_persona_model_package(&s.db, &actor_owned)?;
                    verify_organ_switch_invariance_opt(
                        before_pkg_clone.as_ref(),
                        after_pkg.as_ref(),
                    )?;
                }
                Ok(res)
            })
            .await
        {
            Ok(Some(outcome)) => {
                emit_runner_jsonl(json!({
                    "event": "elastic_persona_rebound",
                    "work": work,
                    "actor": actor,
                    "binding_key": outcome.binding_key,
                    "previous_mode": outcome.previous_mode,
                    "selected_mode": outcome.selected.mode,
                    "selected_model": outcome.selected.model,
                    "selected_configuration_sha256": outcome.configuration_sha256,
                    "persona_handle": outcome.persona_handle,
                    "reason": reason,
                }));
                return Ok(Some(outcome.selected));
            }
            Ok(None) => continue,
            Err(err) if is_transient_sqlite_busy(&err) => return Err(err),
            Err(_) => continue,
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn decision(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    session: Option<&str>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    urgency_tier: u8,
    wave: u64,
    completed_turns: u64,
) -> Result<bool> {
    let root = store.root.clone();

    // Step 1: Lightweight read-only admissibility + provider-mode pre-check (zero write lock).
    let pre_flight = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        store
            .retry_busy(move |s| -> Result<Option<(Config, provider::DirectSettings)>> {
                let admissible = crate::process_control::signal().is_none()
                    && !admission_paused(&s.db)?
                    && !super::live::finish_requested(&s.db, session_owned.as_deref())?
                    && store::stopped(&s.db, &work_owned, &actor_owned)?.is_none()
                    && continuation_admissible(&s.db, &work_owned, &actor_owned)?;
                if !admissible {
                    return Ok(None);
                }
                let cfg = config(s)?;
                let p = store::required(&s.db, "persona", &actor_owned)?;
                let persona: Persona = serde_json::from_value(p.body)?;
                Ok(Some((cfg, persona.provider)))
            })
            .await?
    };
    let Some((mut pre_cfg, mut pre_settings)) = pre_flight else {
        return Ok(false);
    };

    // Step 1.5: Pre-snapshot elastic rebind (!probe && cfg.elastic_pool_routing).
    // Must execute BEFORE `prepare_decision_snapshot_async()` so the snapshot and
    // any subsequent `assessment/control.rs` `configuration_sha256` match 100%.
    if pre_cfg.elastic_pool_routing {
        if let Some(rebound_settings) =
            maybe_elastic_rebind_before_snapshot(store, work, actor, &pre_cfg, &pre_settings).await?
        {
            pre_settings = rebound_settings;
            pre_cfg = store.retry_busy(|s| config(s)).await?;
        }
    }

    // Step 2: Acquire dispatch slot / DirectWire ToS lease BEFORE preparing snapshot.
    let cancel_policy = DispatchWaitCancel::PrePrepare { session };
    let pre_guard = match pre_settings.mode {
        provider::AccessMode::LocalLlm => {
            match acquire_local_llm_guard_base(
                &root,
                work,
                actor,
                None,
                &pre_cfg,
                &pre_settings,
                urgency_tier,
                wave,
                completed_turns,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(g) => PreDispatchGuard::LocalLlm(g),
                Err(err) => {
                    if err.downcast_ref::<InvocationCanceled>().is_some()
                        || crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    return Err(err);
                }
            }
        }
        provider::AccessMode::ColabCli => {
            match acquire_colab_cli_guard_base(
                &root,
                work,
                actor,
                None,
                &pre_cfg,
                &pre_settings,
                urgency_tier,
                wave,
                completed_turns,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(g) => PreDispatchGuard::ColabCli(g),
                Err(setup_err) => {
                    if crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || is_colab_setup_cancelled(&setup_err.raw_error)
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    let (outcome, clean_error) = schedule_colab_pre_dispatch_recovery_async(
                        store,
                        work,
                        actor,
                        None,
                        &setup_err.raw_error,
                        setup_err.cooldown_remaining,
                        false,
                    )
                    .await?;
                    match outcome {
                        ColabRecoveryOutcome::Scheduled => return Ok(false),
                        ColabRecoveryOutcome::Exhausted => {
                            return Err(failure(format!(
                                "Google Colab bridge setup failed after {MAX_COLAB_PRE_DISPATCH_RETRIES} automatic recovery attempts: {clean_error}"
                            )));
                        }
                        ColabRecoveryOutcome::NotEligible => return Err(failure(clean_error)),
                    }
                }
            }
        }
        provider::AccessMode::Acp => {
            match acquire_acp_cli_guard_base(
                &root,
                work,
                actor,
                &pre_cfg,
                &pre_settings,
                urgency_tier,
                wave,
                completed_turns,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(g) => PreDispatchGuard::Acp(g),
                Err(err) => {
                    if err.downcast_ref::<InvocationCanceled>().is_some()
                        || crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    return Err(err);
                }
            }
        }
        mode if direct_wire_lease_surface(mode).is_some() => {
            let surface = direct_wire_lease_surface(mode).expect("checked");
            match acquire_direct_wire_surface_lease(
                &root,
                work,
                actor,
                None,
                surface,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(DirectWireLeaseOutcome::Acquired(Some(g))) => PreDispatchGuard::DirectWire(g),
                Ok(DirectWireLeaseOutcome::Acquired(None)) => PreDispatchGuard::None,
                Ok(DirectWireLeaseOutcome::Deferred {
                    retry_at_unix,
                    reason,
                }) => {
                    if crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    let _ = schedule_direct_wire_pre_dispatch_deferral_async(
                        store,
                        work,
                        actor,
                        None,
                        surface,
                        retry_at_unix,
                        &reason,
                        false,
                    )
                    .await?;
                    return Ok(false);
                }
                Err(err) => {
                    if err.downcast_ref::<InvocationCanceled>().is_some()
                        || crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    return Err(err);
                }
            }
        }
        _ => PreDispatchGuard::None,
    };

    // Step 3: With dispatch slot held, prepare the freshest possible snapshot.
    let Some(snapshot) = prepare_decision_snapshot_async(store, work, actor, session).await?
    else {
        release_pre_dispatch_guard_async(pre_guard).await;
        return Ok(false);
    };

    // Step 4: Decode persona/config and build ProviderRequest on blocking pool.
    let (cfg_now, persona, mut request) = {
        let snap = snapshot.clone();
        store
            .retry_busy(move |s| -> Result<_> {
                let cfg_now = config(s)?;
                let persona = source_persona(&s.db, &snap)?;
                let request =
                    context::request_for_mode(&s.db, &snap, Some(persona.provider.mode))?;
                Ok((cfg_now, persona, request))
            })
            .await?
    };
    emit_runner_jsonl(json!({
        "event": "decision_prepared",
        "actor": actor,
        "work": work,
        "invocation": snapshot.invocation,
        "model": persona.provider.model,
        "effort": persona.provider.effort,
        "character_model": persona.model,
        "prompt_bytes": request.prompt.len(),
    }));

    // If operator switched persona/workspace provider while waiting for the slot,
    // drop the old guard and let `invoke_inner` acquire the matching one.
    let handoff_guard = if pre_guard.matches(&cfg_now, &persona.provider) {
        pre_guard
    } else {
        release_pre_dispatch_guard_async(pre_guard).await;
        PreDispatchGuard::None
    };

    let preferred_slot_id = match &handoff_guard {
        PreDispatchGuard::ColabCli(g) => {
            let slot_id = g.slot_id();
            let cfg_clone = cfg_now.clone();
            let settings_clone = persona.provider.clone();
            tokio::task::spawn_blocking(move || {
                resolve_preferred_llama_slot(&cfg_clone, &settings_clone, slot_id)
            })
            .await
            .ok()
            .flatten()
        }
        PreDispatchGuard::LocalLlm(g) => {
            let slot_id = g.slot_id();
            let cfg_clone = cfg_now.clone();
            let settings_clone = persona.provider.clone();
            tokio::task::spawn_blocking(move || {
                resolve_preferred_llama_slot(&cfg_clone, &settings_clone, slot_id)
            })
            .await
            .ok()
            .flatten()
        }
        PreDispatchGuard::Acp(_) | PreDispatchGuard::DirectWire(_) | PreDispatchGuard::None => None,
    };
    if preferred_slot_id.is_some() {
        request.preferred_slot_id = preferred_slot_id;
    }

    let decision_meta = DecisionInvokeMeta {
        anchor: DecisionFreshnessAnchor::from_snapshot(&snapshot),
        ordinary: snapshot.actor == actor
            && snapshot.work == work
            && snapshot.model.is_some()
            && !super::tray::has_context_recovery(&snapshot.data),
    };

    let (output, speed_sample, held_guard) = match invoke_inner(
        store,
        work,
        actor,
        cfg_now,
        persona.provider,
        request,
        false,
        true,
        urgency_tier,
        wave,
        completed_turns,
        handoff_guard,
        Some(decision_meta),
        None,
    )
    .await
    {
        Ok(triple) => triple,
        Err(error) => {
            if error.downcast_ref::<InvocationCanceled>().is_some()
                || boxed_error_is_provider_cancelled(&error)
            {
                return Ok(false);
            }
            if error.downcast_ref::<DirectWireFailoverRetriable>().is_some() {
                notify_workspace_wakeup(&root);
                return Ok(false);
            }
            let (db_stopped, scheduled_rec, pending_ctx_rec) = {
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                let inv_id = snapshot.invocation.clone();
                store
                    .retry_busy(move |s| -> Result<_> {
                        let stopped = store::stopped(&s.db, &work_owned, &actor_owned)?.is_some();
                        let sched = recovery::scheduled(&s.db, &inv_id)?;
                        let ctx_rec =
                            context::pending_context_recovery(&s.db, &work_owned, &actor_owned)?;
                        Ok((stopped, sched, ctx_rec))
                    })
                    .await?
            };
            if crate::process_control::signal().is_some() || db_stopped {
                cleanup_stopped_invocation_async(store, &root, &snapshot.invocation).await?;
                return Ok(false);
            }
            if let Some(recovery) = scheduled_rec {
                emit_runner_jsonl(json!({"event":"inference_recovery_scheduled","work":work,"actor":actor,"invocation":snapshot.invocation,"recovery":recovery}));
                return Ok(false);
            }
            if let Some(recovery) = pending_ctx_rec {
                if recovery["failed_invocation"] == snapshot.invocation {
                    let event = if is_output_recovery_cause(recovery["cause"].as_str()) {
                        "output_recovery_scheduled"
                    } else {
                        "context_recovery_scheduled"
                    };
                    let work_owned = work.to_owned();
                    let actor_owned = actor.to_owned();
                    let inv_id = snapshot.invocation.clone();
                    let rec_for_tx = recovery.clone();
                    store
                        .retry_busy_tx(move |db| {
                            store::event(
                                db,
                                &work_owned,
                                "runtime",
                                &actor_owned,
                                event,
                                &rec_for_tx,
                                Some(&inv_id),
                            )?;
                            Ok(())
                        })
                        .await?;
                    let mut payload = json!({
                        "event": event,
                        "work": work,
                        "actor": actor,
                        "invocation": snapshot.invocation,
                        "cause": recovery["cause"],
                        "completed_operations_replayed": false,
                    });
                    if !recovery["limit_field"].is_null() {
                        payload["limit_field"] = recovery["limit_field"].clone();
                    }
                    emit_runner_jsonl(payload);
                    return Ok(false);
                }
            }
            return Err(error);
        }
    };

    // Step 5: Adopt response on blocking pool serialized via `WORKSPACE_DB_WRITE_LOCKS`.
    // Keep `held_guard` alive across `operations::adopt()` (~5-20ms SQLite commit) so no
    // parked peer steals the VRAM slot before our committed `part.turn` is visible to `drive()`.
    // Drop `held_guard` immediately after adopt finishes (and BEFORE `effects_with_store()` runs).
    let inv_for_adopt = snapshot.invocation.clone();
    let accepted = store
        .retry_busy_write(move |s| operations::adopt(s, &inv_for_adopt))
        .await;
    drop(held_guard);
    if let Some(sample) = speed_sample {
        record_measured_speed_fire_and_forget(sample);
    }
    match accepted {
        Ok(value) => {
            let queued_external = value.operations.iter().any(|o| tools::is_external(&o.tool));
            let observed_id_slot = output
                .attempt
                .stream_progress
                .as_ref()
                .and_then(|p| {
                    p.get("observed_id_slot")
                        .or_else(|| p.get("id_slot"))
                        .and_then(Value::as_i64)
                })
                .or_else(|| {
                    output
                        .audit
                        .preferred_slot_id
                        .or(preferred_slot_id)
                        .map(i64::from)
                });
            let cache_hit_ratio = output
                .attempt
                .stream_progress
                .as_ref()
                .and_then(|p| p.get("cache_hit_ratio").and_then(Value::as_f64))
                .filter(|v| v.is_finite())
                .or_else(|| match (output.usage.cached_input_tokens, output.usage.input_tokens) {
                    (Some(cached), Some(input)) if input > 0 => {
                        let ratio = (cached as f64 / input as f64).clamp(0.0, 1.0);
                        Some((ratio * 10_000.0).round() / 10_000.0)
                    }
                    _ => None,
                });
            notify_workspace_wakeup(&root);
            let mut accepted_event = json!({
                "event": "decision_accepted",
                "actor": actor,
                "invocation": snapshot.invocation,
                "work_status": value.work.status,
                "continuation": value.continuation,
                "operations": value.operations.iter().map(|o| &o.tool).collect::<Vec<_>>(),
                "usage": output.usage,
            });
            if let Some(slot) = observed_id_slot {
                accepted_event["id_slot"] = json!(slot);
            }
            if let Some(ratio) = cache_hit_ratio {
                accepted_event["cache_hit_ratio"] = json!(ratio);
            }
            emit_runner_jsonl(accepted_event);
            Ok(queued_external)
        }
        Err(error) if is_transient_sqlite_busy(&error) => Err(error),
        Err(error) => {
            if let Some(cause) = concurrent_refresh_cause(&error) {
                cancel_responded_invocation_async(store, &snapshot.invocation).await?;
                emit_runner_jsonl(json!({
                    "event": "decision_canceled_concurrent_conflict",
                    "work": work,
                    "actor": actor,
                    "invocation": snapshot.invocation,
                    "cause": cause,
                    "reason": sanitize_user_facing_error(&error.to_string()),
                }));
                notify_workspace_wakeup(&root);
                return Ok(false);
            }
            let err_str = error.to_string();
            let should_cancel = {
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                let snap = snapshot.clone();
                store
                    .retry_busy(move |s| -> Result<bool> {
                        Ok(crate::process_control::signal().is_some()
                            || store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                            || snapshot_is_stale(&s.db, &snap)?)
                    })
                    .await?
            };
            if should_cancel {
                cancel_responded_invocation_async(store, &snapshot.invocation).await?;
                return Ok(false);
            }
            if let Some(outcome) = reject_async(store, &snapshot, &err_str).await? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&root);
                }
                emit_rejection_jsonl(work, actor, &snapshot.invocation, &outcome);
            }
            Ok(false)
        }
    }
}

async fn adopt_orphaned_responded(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: &str,
    snapshot_digest: &str,
) -> Result<bool> {
    let root = store.root.clone();
    remove_live_progress_async(&root, call_id).await;
    let call_for_adopt = call_id.to_owned();
    let accepted = store
        .retry_busy_write(move |s| operations::adopt(s, &call_for_adopt))
        .await;
    match accepted {
        Ok(value) => {
            let queued_external = value.operations.iter().any(|o| tools::is_external(&o.tool));
            notify_workspace_wakeup(&root);
            emit_runner_jsonl(json!({
                "event": "decision_accepted",
                "actor": actor,
                "invocation": call_id,
                "work_status": value.work.status,
                "continuation": value.continuation,
                "operations": value.operations.iter().map(|o| &o.tool).collect::<Vec<_>>(),
                "recovered_orphan_responded": true,
            }));
            Ok(queued_external)
        }
        Err(error) if is_transient_sqlite_busy(&error) => Err(error),
        Err(error) => {
            if let Some(cause) = concurrent_refresh_cause(&error) {
                cancel_responded_invocation_async(store, call_id).await?;
                emit_runner_jsonl(json!({
                    "event": "decision_canceled_concurrent_conflict",
                    "work": work,
                    "actor": actor,
                    "invocation": call_id,
                    "cause": cause,
                    "reason": sanitize_user_facing_error(&error.to_string()),
                    "recovered_orphan_responded": true,
                }));
                notify_workspace_wakeup(&root);
                return Ok(false);
            }
            let err_str = error.to_string();
            let (snapshot, should_cancel) = {
                let digest_owned = snapshot_digest.to_owned();
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                store
                    .retry_busy(move |s| -> Result<_> {
                        let snapshot: Snapshot = store::object(&s.db, &digest_owned)?;
                        let cancel = crate::process_control::signal().is_some()
                            || store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                            || snapshot_is_stale(&s.db, &snapshot)?;
                        Ok((snapshot, cancel))
                    })
                    .await?
            };
            if should_cancel {
                cancel_responded_invocation_async(store, call_id).await?;
                return Ok(false);
            }
            if let Some(outcome) = reject_async(store, &snapshot, &err_str).await? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&root);
                }
                emit_rejection_jsonl(work, actor, call_id, &outcome);
            }
            Ok(false)
        }
    }
}

fn check_assessment_authority_fields(
    db: &rusqlite::Connection,
    actor: &str,
    work: &str,
    persona_revision: i64,
    work_reference: Option<&str>,
) -> Result<()> {
    let persona = store::required(db, "persona", actor)?;
    let work_rec = store::required(db, "work", work)?;
    let work_changed = work_reference != Some(work_rec.reference.handle().as_str());
    if persona.reference.revision != persona_revision || work_changed {
        return Err(failure(
            "The activity or character configuration changed during this comparison",
        ));
    }
    if store::stopped(db, work, actor)?.is_some() || crate::process_control::signal().is_some() {
        return Err(failure("The comparison was stopped"));
    }
    Ok(())
}

fn assessment_authority(db: &rusqlite::Connection, source: &Snapshot) -> Result<()> {
    check_assessment_authority_fields(
        db,
        &source.actor,
        &source.work,
        source.persona_revision,
        snapshot_work_reference(&source.data),
    )
}

const ASSESSMENT_SHARED_KEYS: &[&str] = &["output_meanings", "situation", "resources"];

/// Render an assessment arm's ordered JSON data byte-for-byte identically to
/// `super::assessment::render_arm_data`, returning the byte offset right before
/// `"character"` (or the first arm-specific key) for cross-arm KV cache reuse.
fn render_arm_data_with_split(data: &Value, order: &[String]) -> Result<(String, Option<usize>)> {
    if order.is_empty() {
        return Ok((serde_json::to_string(data)?, None));
    }
    let fields = data
        .as_object()
        .ok_or_else(|| failure("assessment arm data is not an object"))?;
    let mut remaining: BTreeSet<&str> = fields.keys().map(String::as_str).collect();
    let mut out: Vec<u8> = Vec::with_capacity(4096);
    out.push(b'{');
    let mut split_offset: Option<usize> = None;
    for (idx, name) in order.iter().enumerate() {
        if !remaining.remove(name.as_str()) {
            return Err(failure(
                "ordered JSON field list has an unknown or duplicate field",
            ));
        }
        if idx > 0 {
            out.push(b',');
        }
        if split_offset.is_none()
            && (name == "character" || !ASSESSMENT_SHARED_KEYS.contains(&name.as_str()))
        {
            split_offset = Some(out.len());
        }
        serde_json::to_writer(&mut out, name)?;
        out.push(b':');
        serde_json::to_writer(&mut out, &fields[name])?;
    }
    if !remaining.is_empty() {
        return Err(failure("ordered JSON field list omits fields"));
    }
    out.push(b'}');
    let rendered =
        String::from_utf8(out).map_err(|_| failure("rendered assessment JSON invalid UTF-8"))?;
    Ok((rendered, split_offset))
}

fn resolve_pinned_assessment_provider(
    provider: &provider::DirectSettings,
) -> provider::DirectSettings {
    if provider.mode != provider::AccessMode::Acp {
        return provider.clone();
    }
    let is_auto = provider
        .acp_agent
        .as_deref()
        .map(str::trim)
        .is_none_or(|a| a.is_empty() || a.eq_ignore_ascii_case("auto"));
    if !is_auto {
        return provider.clone();
    }
    let installed = provider::acp::list_installed_acp_brain_agents();
    if installed.is_empty() {
        return provider.clone();
    }
    let now_ms = now_unix_ms();
    let now_unix = now_ms / 1000;
    let registry = crate::fabric::FabricRegistry::open_default().ok();
    let pools = registry
        .as_ref()
        .and_then(|r| r.list_pools().ok())
        .unwrap_or_default();
    let safety_map: std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    > = registry
        .as_ref()
        .and_then(|r| r.list_surface_safety(now_ms).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.surface, s))
        .collect();

    let mut chosen_idle: Option<&crate::protocol::acp::AcpAgentDescriptor> = None;
    let mut chosen_busy: Option<&crate::protocol::acp::AcpAgentDescriptor> = None;
    for desc in &installed {
        if let Some(kind) = crate::fabric::parse_installed_cli_acp_surface(&desc.id) {
            if acp_surface_disabled_by_enrolled_pools(&pools, kind) {
                continue;
            }
            let snap = safety_map.get(&kind).cloned().or_else(|| {
                registry
                    .as_ref()
                    .and_then(|r| r.surface_safety_snapshot(kind, None, now_ms).ok())
            });
            let metrics = surface_metrics_from_snapshot(kind, snap.as_ref(), now_unix);
            if metrics.unavailable {
                continue;
            }
            if metrics.momentarily_busy {
                if chosen_busy.is_none() {
                    chosen_busy = Some(desc);
                }
            } else if chosen_idle.is_none() {
                chosen_idle = Some(desc);
                break;
            }
        } else if chosen_idle.is_none() {
            chosen_idle = Some(desc);
            break;
        }
    }
    let chosen = chosen_idle.or(chosen_busy).unwrap_or(&installed[0]);
    let explicit_model = {
        let m = provider.model.trim();
        if !m.is_empty() && !m.eq_ignore_ascii_case("auto") && !m.eq_ignore_ascii_case("default") {
            Some(m.to_owned())
        } else {
            crate::fabric::parse_installed_cli_acp_surface(&chosen.id).and_then(|kind| {
                pools
                    .iter()
                    .find(|p| p.enabled && crate::fabric::parse_surface_kind(&p.surface) == Some(kind))
                    .and_then(|p| p.default_model.as_deref())
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && !s.eq_ignore_ascii_case("auto")
                            && !s.eq_ignore_ascii_case("default")
                    })
                    .map(str::to_owned)
            })
        }
    };
    let pinned_model = explicit_model.unwrap_or_else(|| provider.model.clone());
    let mut pinned = provider::DirectSettings::acp(&chosen.id, &pinned_model);
    if !provider.effort.trim().is_empty() {
        pinned.effort = provider.effort.clone();
    }
    if pinned.validate().is_ok() {
        pinned
    } else {
        provider.clone()
    }
}

fn is_transient_assess_arm_error(error: &super::Error) -> bool {
    if error.downcast_ref::<InvocationCanceled>().is_some() {
        return false;
    }
    let Some(pe) = error.downcast_ref::<provider::ProviderError>() else {
        return false;
    };
    if recovery::is_hard_quota_provider_error(pe) || provider_error_is_cancelled(pe) {
        return false;
    }
    match pe {
        provider::ProviderError::Attempt { failure, receipt } => {
            matches!(failure, provider::Failure::Timeout | provider::Failure::Network)
                || receipt
                    .http_status
                    .is_some_and(|s| matches!(s, 408 | 429 | 500 | 502 | 503 | 504 | 529))
        }
        provider::ProviderError::Rejected(_) => false,
    }
}

fn transient_assess_retry_delay_secs(error: &super::Error) -> u64 {
    if let Some(provider::ProviderError::Attempt { receipt, .. }) =
        error.downcast_ref::<provider::ProviderError>()
    {
        if let Some(secs) = receipt
            .http_diagnostic
            .as_ref()
            .and_then(|d| d.retry_delay_secs.or_else(|| d.retry_after_ms.map(|ms| ms.saturating_add(999) / 1000)))
            .or_else(|| {
                receipt.stream_error_diagnostic.as_ref().and_then(|d| {
                    d.retry_delay_secs
                        .or_else(|| d.retry_after_ms.map(|ms| ms.saturating_add(999) / 1000))
                })
            })
        {
            return secs.clamp(1, 5);
        }
    }
    2
}

fn blinded_assessment_preview(body: &Value) -> Value {
    let mut preview = body.clone();
    if let Some(obj) = preview.as_object_mut() {
        obj.insert("blind_review_view".to_owned(), json!(true));
        obj.insert(
            "unblinding_hint".to_owned(),
            json!("Review anonymous Arm A / Arm B responses first; call persona.read on the assessment handle when ready to inspect the sealed unblinding map, model identifiers, and verified receipts."),
        );
    }
    if let Some(cases) = preview
        .get_mut("observations")
        .and_then(Value::as_array_mut)
    {
        for case in cases {
            if let Some(case_obj) = case.as_object_mut() {
                case_obj.remove("unblinding");
            }
            if let Some(arms) = case.get_mut("arms").and_then(Value::as_array_mut) {
                for arm in arms {
                    if let Some(arm_obj) = arm.as_object_mut() {
                        for secret_key in [
                            "arm",
                            "model",
                            "evaluation",
                            "invocation",
                            "receipt",
                        ] {
                            arm_obj.remove(secret_key);
                        }
                    }
                }
            }
        }
    }
    preview
}

#[allow(clippy::too_many_arguments)]
async fn run_assessment_arm_with_retry(
    root: PathBuf,
    work: String,
    actor: String,
    source: Snapshot,
    pinned_provider: provider::DirectSettings,
    request: provider::ProviderRequest,
    snapshot_body: Value,
    mut case_cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> (String, Result<provider::ProviderOutput>) {
    let initial_call = request.invocation_id.clone();
    let request_template = serde_json::to_value(&request).ok();
    let first_outcome = invoke_probe_with_cancel(
        &root,
        &work,
        &actor,
        pinned_provider.clone(),
        request,
        case_cancel_rx.clone(),
    )
    .await;
    let Err(first_err) = first_outcome else {
        return (initial_call, first_outcome);
    };
    if !is_transient_assess_arm_error(&first_err)
        || *case_cancel_rx.borrow()
        || crate::process_control::signal().is_some()
    {
        return (initial_call, Err(first_err));
    }
    let Some(mut retry_request) = request_template
        .and_then(|v| serde_json::from_value::<provider::ProviderRequest>(v).ok())
    else {
        return (initial_call, Err(first_err));
    };
    let delay_secs = transient_assess_retry_delay_secs(&first_err);
    let can_retry = async {
        let mut retry_store = AsyncStore::open(&root).await.ok()?;
        let w = work.clone();
        let a = actor.clone();
        let src = source.clone();
        let ok = retry_store
            .retry_busy(move |s| -> Result<bool> {
                Ok(store::stopped(&s.db, &w, &a)?.is_none()
                    && assessment_authority(&s.db, &src).is_ok())
            })
            .await
            .ok()?;
        ok.then_some(retry_store)
    }
    .await;
    let Some(mut retry_store) = can_retry else {
        return (initial_call, Err(first_err));
    };
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_secs(delay_secs)) => {}
        _ = case_cancel_rx.wait_for(|&c| c) => {
            return (initial_call, Err(first_err));
        }
    }
    if *case_cancel_rx.borrow() || crate::process_control::signal().is_some() {
        return (initial_call, Err(first_err));
    }
    let retry_call = match super::id("probe") {
        Ok(id) => id,
        Err(_) => return (initial_call, Err(first_err)),
    };
    let prepared_retry = {
        let w = work.clone();
        let a = actor.clone();
        let src = source.clone();
        let rc = retry_call.clone();
        let body_for_tx = snapshot_body.clone();
        retry_store
            .retry_busy_tx(move |db| -> Result<bool> {
                if store::stopped(db, &w, &a)?.is_some() || assessment_authority(db, &src).is_err() {
                    return Ok(false);
                }
                let snap_digest = store::put(db, &body_for_tx)?;
                let ts = now();
                db.execute(
                    "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
                    params![rc, w, a, snap_digest, ts],
                )?;
                Ok(true)
            })
            .await
            .unwrap_or(false)
    };
    if !prepared_retry {
        return (initial_call, Err(first_err));
    }
    retry_request.invocation_id = retry_call.clone();
    let retry_outcome = invoke_probe_with_cancel(
        &root,
        &work,
        &actor,
        pinned_provider,
        retry_request,
        case_cancel_rx,
    )
    .await;
    (retry_call, retry_outcome)
}

async fn assess(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: &Operation,
) -> Result<Value> {
    let mut store = AsyncStore::open(root).await?;
    let input: tools::AssessModel = serde_json::from_value(op.input.clone())?;
    let operation = &op.id;
    let contract = FeatureContract::standard();
    let assessment_id = super::id("assessment")?;
    let schema = super::assessment::schema();
    let (source, persona, subject, old, new, kind, control_params, cases) = {
        let actor_owned = actor.to_owned();
        let work_owned = work.to_owned();
        let inv_owned = invocation.to_owned();
        let op_owned = op.clone();
        let input_for_setup = input.clone();
        store
            .retry_busy(move |s| -> Result<_> {
                let source = super::assessment::dispatch_source(
                    &s.db,
                    &actor_owned,
                    &work_owned,
                    &inv_owned,
                    &op_owned,
                )?;
                let persona = source_persona(&s.db, &source)?;
                let subject =
                    super::assessment::Subject::resolve(&s.db, &persona, &input_for_setup)?;
                let old = context::model(&s.db, &persona)?;
                let new = subject
                    .candidate()
                    .map(|record| {
                        let digest = record.body["model"]
                            .as_str()
                            .ok_or_else(|| failure("Candidate missing model"))?;
                        store::object::<ModelPackage>(&s.db, digest)
                    })
                    .transpose()?;
                let kind = subject.kind();
                let control_params = super::assessment::control::matched_control_params(&persona)?;
                let cases = input_for_setup
                    .probes
                    .iter()
                    .map(|probe| subject.prepare(&s.db, &persona, probe))
                    .collect::<Result<Vec<_>>>()?;
                Ok((
                    source,
                    persona,
                    subject,
                    old,
                    new,
                    kind,
                    control_params,
                    cases,
                ))
            })
            .await?
    };
    let schema_digest = {
        let schema_for_tx = schema.clone();
        store
            .retry_busy_tx(move |db| store::put(db, &schema_for_tx))
            .await?
    };
    let mut observations = Vec::new();
    let mut interrupted = None;
    struct PreparedArmMeta {
        call: String,
        expected_prompt: String,
        arm: Value,
    }
    for (case_index, (probe, case)) in input.probes.iter().zip(cases).enumerate() {
        let images = {
            let case_images = case.images.clone();
            store
                .retry_busy(move |s| context::retained_images(&s.db, &case_images))
                .await?
        };
        let image_audit: Vec<_> = images.iter().map(provider::ImageInput::audit).collect();
        let fixed = json!({"situation":case.scenario,"resources":case.resources,"output_meanings":contract.outputs});
        let matched_body = json!({
            "data": fixed,
            "instructions": super::assessment::INSTRUCTIONS,
            "appraisal": case.appraisal,
            "replay_projection": super::assessment::REPLAY_PROJECTION,
            "output_schema": format!("object:{schema_digest}"),
            "image_blobs": case.images,
            "image_audit": image_audit,
            "provider_model": persona.provider.model,
            "reasoning_effort": persona.provider.effort,
            "tool_specs": control_params["tool_specs"],
            "tool_specs_digest": control_params["tool_specs_digest"],
            "temperature": control_params["temperature"],
            "presence_penalty": control_params["presence_penalty"],
            "seed": control_params["seed"],
            "configuration_sha256": control_params["configuration_sha256"],
        });
        let (matched, auth_err) = {
            let source_for_tx = source.clone();
            store
                .retry_busy_tx(move |db| {
                    let matched = store::put(db, &matched_body)?;
                    let auth_err = assessment_authority(db, &source_for_tx)
                        .err()
                        .map(|e| sanitize_user_facing_error_for_db(db, &e.to_string()));
                    Ok((matched, auth_err))
                })
                .await?
        };
        let conditions = subject.arms(probe.include_no_character)?;
        let (assignments, unblinding) = super::assessment::control::blind_arm_presentation(
            &assessment_id,
            case_index,
            conditions,
        );
        let mut arms = Vec::new();
        if let Some(err_msg) = auth_err {
            interrupted = Some(err_msg);
            observations.push(json!({
                "probe": probe,
                "origin": case.origin,
                "matched_input": format!("object:{matched}"),
                "image_count": case.images.len(),
                "unblinding": unblinding,
                "arms": arms,
            }));
            break;
        }
        // Resolve and pin ONE concrete installed (acp_agent, model) across ALL arms of
        // this case so blind-twin arms never split across different ACP harnesses.
        let pinned_provider = {
            let base_provider = persona.provider.clone();
            tokio::task::spawn_blocking(move || resolve_pinned_assessment_provider(&base_provider))
                .await
                .unwrap_or_else(|_| persona.provider.clone())
        };
        let mut prepared_metas = Vec::with_capacity(assignments.len());
        let mut arm_snapshots = Vec::with_capacity(assignments.len());
        let mut arm_requests = Vec::with_capacity(assignments.len());
        for assignment in assignments {
            let condition = assignment.condition;
            let blind_label = assignment.label;
            let name = condition.name();
            let package = condition.package(&old, new.as_ref())?;
            let numbers = case.numerics(condition, &contract, package)?;
            let model = package.map(|p| p.digest().map_err(failure)).transpose()?;
            let data = numbers.data(&fixed);
            let data_order = super::assessment::arm_data_order(&data);
            let call = super::id("probe")?;
            let prefix = super::assessment::INSTRUCTIONS;
            let (rendered_data, arm_split) = render_arm_data_with_split(&data, &data_order)?;
            let prompt = format!("{prefix}{rendered_data}");
            let stable_user_prefix_bytes = arm_split.and_then(|rel| {
                let split = prefix.len().checked_add(rel)?;
                (split > prefix.len() && split < prompt.len() && prompt.is_char_boundary(split))
                    .then_some(split)
            });
            let expected_prompt = crate::store::sha256_bytes(prompt.as_bytes());
            // Keep blind arm input free of unblinding metadata and arm labels.
            let snapshot_body = json!({"purpose":"isolated_character_assessment","source_invocation":invocation,
                "source_operation":operation,"comparison_kind":kind,"active_model":persona.model,
                "candidate":input.candidate,"arm":name,"model":model,"prompt":prompt,"data":data,
                "data_order":data_order,
                "matched_input":format!("object:{matched}"),"image_blobs":case.images,"origin":case.origin});
            let request = provider::ProviderRequest {
                prompt,
                reusable_prefix_bytes: Some(prefix.len()),
                stable_user_prefix_bytes,
                user_checkpoint_boundaries: Vec::new(),
                input_history: None,
                images: images.clone(),
                output_schema: schema.clone(),
                invocation_id: call.clone(),
                max_output_tokens_cap: Some(2_048),
                preferred_slot_id: None,
            };
            let arm = json!({
                "blind_label": blind_label,
                "arm": name,
                "model": model,
                "evaluation": numbers.evaluation,
                "invocation": call,
            });
            arm_snapshots.push((call.clone(), snapshot_body));
            prepared_metas.push(PreparedArmMeta {
                call,
                expected_prompt,
                arm,
            });
            arm_requests.push(request);
        }
        {
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let snaps_for_tx = arm_snapshots.clone();
            store
                .retry_busy_tx(move |db| {
                    let ts = now();
                    for (call, snapshot_body) in &snaps_for_tx {
                        let snapshot = store::put(db, snapshot_body)?;
                        db.execute(
                            "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
                            params![call, &work_owned, &actor_owned, snapshot, ts],
                        )?;
                    }
                    Ok(())
                })
                .await?;
        }
        let (case_cancel_tx, case_cancel_rx) = tokio::sync::watch::channel(false);
        let mut outcomes: Vec<Option<(String, Result<provider::ProviderOutput>)>> =
            (0..prepared_metas.len()).map(|_| None).collect();
        if pinned_provider.mode == provider::AccessMode::Acp {
            // Serialize arms on the pinned ACP harness so Arm B never collides on
            // single-slot CLI concurrency and spills onto a different LLM backend.
            for (idx, (request, (_, snap_body))) in arm_requests
                .into_iter()
                .zip(arm_snapshots)
                .enumerate()
            {
                if *case_cancel_rx.borrow() {
                    let canceled_call = request.invocation_id.clone();
                    outcomes[idx] = Some((
                        canceled_call,
                        Err(Box::new(InvocationCanceled(
                            "assessment case canceled after sibling arm failure".into(),
                        ))),
                    ));
                    continue;
                }
                let (final_call, outcome) = run_assessment_arm_with_retry(
                    root.to_owned(),
                    work.to_owned(),
                    actor.to_owned(),
                    source.clone(),
                    pinned_provider.clone(),
                    request,
                    snap_body,
                    case_cancel_rx.clone(),
                )
                .await;
                if outcome.is_err() {
                    let _ = case_cancel_tx.send(true);
                }
                outcomes[idx] = Some((final_call, outcome));
            }
        } else {
            // Run independent comparison arms concurrently with shared per-case
            // cancellation so the first fatal failure aborts sibling arms immediately.
            let mut arm_tasks = tokio::task::JoinSet::new();
            let mut task_indices: std::collections::HashMap<tokio::task::Id, usize> =
                std::collections::HashMap::with_capacity(arm_requests.len());
            for (idx, (request, (_, snap_body))) in arm_requests
                .into_iter()
                .zip(arm_snapshots)
                .enumerate()
            {
                let root_owned = root.to_owned();
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                let source_owned = source.clone();
                let provider_settings = pinned_provider.clone();
                let cancel_rx = case_cancel_rx.clone();
                let handle = arm_tasks.spawn(async move {
                    run_assessment_arm_with_retry(
                        root_owned,
                        work_owned,
                        actor_owned,
                        source_owned,
                        provider_settings,
                        request,
                        snap_body,
                        cancel_rx,
                    )
                    .await
                });
                task_indices.insert(handle.id(), idx);
            }
            while let Some(joined) = arm_tasks.join_next_with_id().await {
                match joined {
                    Ok((id, (final_call, outcome))) => {
                        if let Some(idx) = task_indices.remove(&id) {
                            let fatal = match &outcome {
                                Ok(output) => {
                                    !output.attempt.response_completed
                                        || output.attempt.audit.prompt_sha256
                                            != prepared_metas[idx].expected_prompt
                                        || output.attempt.audit.image_inputs != image_audit
                                        || super::assessment::response(output.response.as_bytes())
                                            .is_err()
                                }
                                Err(_) => true,
                            };
                            if fatal {
                                let _ = case_cancel_tx.send(true);
                            }
                            outcomes[idx] = Some((final_call, outcome));
                        }
                    }
                    Err(join_err) => {
                        let _ = case_cancel_tx.send(true);
                        if let Some(idx) = task_indices.remove(&join_err.id()) {
                            let call = prepared_metas[idx].call.clone();
                            outcomes[idx] = Some((
                                call,
                                Err(failure(format!(
                                    "comparison arm task panicked or aborted: {join_err}"
                                ))),
                            ));
                        }
                    }
                }
            }
        }
        let mut arm_results: Vec<(String, Value, Option<String>)> =
            Vec::with_capacity(prepared_metas.len());
        let mut observed_acp_identities: Vec<(Option<String>, Option<String>)> = Vec::new();
        for (mut meta, outcome_opt) in prepared_metas.into_iter().zip(outcomes) {
            let (final_call, outcome) = outcome_opt.unwrap_or_else(|| {
                (
                    meta.call.clone(),
                    Err(failure("comparison arm produced no outcome")),
                )
            });
            meta.call = final_call.clone();
            meta.arm["invocation"] = json!(final_call);
            let valid = match outcome {
                Ok(output) => {
                    if pinned_provider.mode == provider::AccessMode::Acp {
                        let acp_agent_used = output
                            .attempt
                            .stream_progress
                            .as_ref()
                            .and_then(|sp| sp.get("acp_agent"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        observed_acp_identities
                            .push((acp_agent_used, output.reported_model.clone()));
                    }
                    meta.arm["reported_model"] = json!(output.reported_model);
                    meta.arm["wire_sha256"] = json!(output.attempt.audit.request_sha256);
                    if !output.attempt.response_completed
                        || output.attempt.audit.prompt_sha256 != meta.expected_prompt
                        || output.attempt.audit.image_inputs != image_audit
                    {
                        Err(failure("The completed comparison receipt differs from the prepared prompt or images"))
                    } else {
                        super::assessment::response(output.response.as_bytes())
                    }
                }
                Err(error) => Err(error),
            };
            let error = match valid {
                Ok(response) => {
                    meta.arm["response"] = response;
                    None
                }
                Err(error) => Some(sanitize_user_facing_error(&error.to_string())),
            };
            arm_results.push((meta.call, meta.arm, error));
        }
        let acp_confounded = pinned_provider.mode == provider::AccessMode::Acp
            && observed_acp_identities.windows(2).any(|pair| pair[0] != pair[1]);
        let arm_results = store
            .retry_busy_tx(move |db| {
                let mut results = arm_results.clone();
                let ts = now();
                for (call, arm, error) in &mut results {
                    if let Some(reason) = error.as_deref() {
                        let safe_reason = sanitize_user_facing_error_for_db(db, reason);
                        db.execute(
                            "UPDATE invocations SET state=CASE state WHEN 'probe_complete' THEN 'probe_invalid'
                             WHEN 'probe_prepared' THEN 'abandoned_preparation'
                             WHEN 'probe_dispatched' THEN 'uncertain' ELSE state END, updated=?2 WHERE id=?1",
                            params![call.as_str(), ts],
                        )?;
                        arm["error"] = json!(&safe_reason);
                        *error = Some(safe_reason);
                    }
                    let (state, receipt, response): (String, Option<String>, Option<String>) =
                        db.query_row(
                            "SELECT state,receipt,response FROM invocations WHERE id=?1",
                            [call.as_str()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?;
                    arm["state"] = json!(state);
                    arm["receipt"] = json!(receipt.map(|v| format!("object:{v}")));
                    arm["returned_bytes"] = json!(response.map(|v| format!("object:{v}")));
                }
                Ok(results)
            })
            .await?;
        let mut errored_calls = Vec::new();
        for (call, arm, error) in arm_results {
            if error.is_some() {
                errored_calls.push(call);
                if interrupted.is_none() {
                    interrupted = error;
                }
            }
            arms.push(arm);
        }
        if acp_confounded && interrupted.is_none() {
            interrupted = Some(
                "Comparison arms resolved to different ACP agents or models; aborted to prevent cross-model confounding".to_owned(),
            );
        }
        remove_live_progress_batch_async(&store.root, errored_calls).await;
        observations.push(json!({
            "probe": probe,
            "origin": case.origin,
            "matched_input": format!("object:{matched}"),
            "image_count": case.images.len(),
            "unblinding": unblinding,
            "arms": arms,
        }));
        if interrupted.is_some() {
            break;
        }
    }
    let actor_owned = actor.to_owned();
    let inv_owned = invocation.to_owned();
    let operation_owned = operation.clone();
    let candidate = input.candidate;
    let probes_len = input.probes.len();
    let active_model = persona.model;
    store
        .retry_busy_tx(move |db| {
            let final_interrupted = interrupted.clone().or_else(|| {
                assessment_authority(db, &source)
                    .err()
                    .map(|e| sanitize_user_facing_error_for_db(db, &e.to_string()))
            });
            let completed = final_interrupted.is_none() && observations.len() == probes_len;
            let body = json!({
                "owner": actor_owned,
                "candidate": candidate,
                "predecessor": active_model,
                "completed": completed,
                "format": "matched-behavior-v3",
                "source_operation": operation_owned,
                "comparison_kind": kind,
                "active_model": active_model,
                "interruption": final_interrupted,
                "observations": observations,
                "meaning": "Isolated hypothetical choices under matched inputs. A live outcome and its interpretation require their own evidence.",
            });
            let r = store::write(db, "assessment", &assessment_id, 0, &body, Some(&inv_owned))?;
            Ok(json!({"assessment":r.handle(),"success":completed,"result":blinded_assessment_preview(&body)}))
        })
        .await
}

async fn external(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: &Operation,
) -> Result<Value> {
    if op.tool == "persona.assess" {
        return assess(root, work, actor, invocation, op).await;
    }
    let mut store = AsyncStore::open(root).await?;
    let cfg = store.retry_busy(|s| config(s)).await?;
    match op.tool.as_str() {
        "command.install" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::commands::install(
                root,
                actor,
                Some(invocation),
                &input,
                None,
                move || control_observation(&raw_store, work, actor).is_some(),
            )
            .await
        }
        "command.run" => {
            let input = serde_json::from_value(op.input.clone())?;
            let origin = super::commands::Origin {
                actor,
                work: Some(work),
                invocation: Some(invocation),
                operation: Some(&op.id),
            };
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::commands::run(root, origin, &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
        }
        "command.local" => {
            let input: super::commands::local::Run = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let (root, work, actor, call, operation) = (
                root.to_owned(),
                work.to_owned(),
                actor.to_owned(),
                invocation.to_owned(),
                op.id.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let directory = if input.effective_directory()
                    == super::commands::local::Directory::Workspace
                {
                    let source = source_snapshot(&raw_store.db, &call)?;
                    PathBuf::from(source.data["host_working_directory"].as_str().ok_or_else(
                        || failure("The admitted decision did not name a shared working directory"),
                    )?)
                } else {
                    cfg.working_directory
                };
                let origin = super::commands::Origin {
                    actor: &actor,
                    work: Some(&work),
                    invocation: Some(&call),
                    operation: Some(&operation),
                };
                super::commands::local::run(&root, &directory, origin, input, || {
                    control_observation(&raw_store, &work, &actor).is_some()
                })
            })
            .await?
        }
        "geometry.install" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::geometry::install(root, actor, Some(invocation), &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
        }
        "geometry.render" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            match super::geometry::render_for(root, Some(actor), &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
            {
                Ok(result) => Ok(result),
                Err(error) => Ok(json!({
                    "success": false,
                    "source": input.reference,
                    "companions": input.companions,
                    "parameters": input.parameters,
                    "error": sanitize_user_facing_error(&error.to_string()),
                })),
            }
        }
        "geometry.profile_stl" => {
            let input = serde_json::from_value(op.input.clone())?;
            super::geometry::profile::run(root, input, actor, Some(work), Some(invocation)).await
        }
        "geometry.inspect_stl" => {
            let input: super::geometry::Inspect = serde_json::from_value(op.input.clone())?;
            super::geometry::inspect_for(root, Some(actor), input).await
        }
        "workspace.list" => {
            let page: tools::ListDirectory = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::list(
                    &directory,
                    &page.directory,
                    page.offset,
                    page.page_size,
                    page.recursive,
                    page.max_depth,
                    page.include_hidden,
                )
            })
            .await?
        }
        "workspace.write" => {
            let input: tools::WorkspaceWrite = serde_json::from_value(op.input.clone())?;
            let path = super::workspace::normalize_relative_path(&input.path)?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::write_file(
                    &raw_store.db,
                    &directory,
                    &path,
                    &input.text,
                    input.overwrite,
                    input.expected_sha256.as_deref(),
                )
            })
            .await?
        }
        "workspace.edit" => {
            let input: tools::WorkspaceEdit = serde_json::from_value(op.input.clone())?;
            let path = super::workspace::normalize_relative_path(&input.path)?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::edit_file(
                    &raw_store.db,
                    &directory,
                    &path,
                    &input.old_text,
                    &input.new_text,
                    input.replace_all,
                    input.expected_sha256.as_deref(),
                )
            })
            .await?
        }
        "workspace.find" => {
            let input: tools::WorkspaceFind = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::find_text(
                    &directory,
                    &input.query,
                    input.regex,
                    input.path_prefix.as_deref(),
                    input.include_hidden,
                    input.max_matches,
                )
            })
            .await?
        }
        "workspace.open" => {
            let _: super::workspace::open::Open = serde_json::from_value(op.input.clone())?;
            let call_for_dir = invocation.to_owned();
            let directory = store
                .retry_busy(move |s| -> Result<PathBuf> {
                    let source = source_snapshot(&s.db, &call_for_dir)?;
                    Ok(PathBuf::from(
                        source.data["host_working_directory"]
                            .as_str()
                            .ok_or_else(|| {
                                failure(
                                    "The admitted decision did not name a shared working directory",
                                )
                            })?,
                    ))
                })
                .await?;
            let input_json = op.input.clone();
            let (work_owned, actor_owned, call_owned, operation_owned) = (
                work.to_owned(),
                actor.to_owned(),
                invocation.to_owned(),
                op.id.clone(),
            );
            store
                .retry_busy_write(move |s| {
                    let input: super::workspace::open::Open =
                        serde_json::from_value(input_json.clone())?;
                    super::workspace::open::capture(
                        s,
                        &directory,
                        &work_owned,
                        &actor_owned,
                        &call_owned,
                        &operation_owned,
                        input,
                    )
                })
                .await
        }
        "compute.inspect" => {
            let input: tools::InspectProgram = serde_json::from_value(op.input.clone())?;
            let prog_ref = input.program.clone();
            let program = store
                .retry_busy(move |s| super::workspace::program(&s.db, &prog_ref))
                .await?;
            let format = program.format();
            let size = program.bytes.len();
            let interface = tokio::task::spawn_blocking(move || {
                crate::computation::module_interface(&program.bytes)
            })
            .await?
            .map_err(failure)?;
            Ok(json!({
                "program": input.program,
                "source": program.source,
                "format": format,
                "bytes": size,
                "engine": crate::computation::engine_revision(),
                "imports": interface.imports,
                "exports": interface.exports,
                "declares_compute_interface": interface.compute_exports && interface.imports.is_empty(),
                "executed": false,
            }))
        }
        "compute.run" => {
            let input: tools::Compute = serde_json::from_value(op.input.clone())?;
            let prog_ref = input.program.clone();
            let program = store
                .retry_busy(move |s| super::workspace::program(&s.db, &prog_ref))
                .await?;
            let evidence = json!({
                "format": program.format(),
                "source": program.source,
                "bytes": program.bytes.len(),
                "profile": crate::computation::PROFILE,
                "arch": std::env::consts::ARCH,
                "os": std::env::consts::OS,
                "input_sha256": crate::store::sha256_bytes(input.input.as_bytes()),
                "input_bytes": input.input.len(),
            });
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let outcome = super::workspace::compute(program, input.input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await?;
            Ok(json!({
                "program": input.program,
                "engine": crate::computation::engine_revision(),
                "execution": evidence,
                "outcome": outcome,
            }))
        }
        "asset.import" => {
            let input: tools::Import = serde_json::from_value(op.input.clone())?;
            let call_for_read = invocation.to_owned();
            let host_path = input.host_path.clone();
            let (path, bytes, blob) = store
                .retry_busy(move |s| -> Result<_> {
                    let source = source_snapshot(&s.db, &call_for_read)?;
                    let directory = source.data["host_working_directory"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| cfg.working_directory.clone());
                    let (path, bytes) = super::workspace::read_file(&directory, &host_path)?;
                    let live_secrets =
                        crate::secret_hygiene::collect_live_secrets_for_db(&s.db, &[]);
                    let scan =
                        crate::secret_hygiene::scan_bytes(&host_path, &bytes, &live_secrets);
                    if !scan.is_clean() {
                        return Err(failure(scan.format_block_error(
                            "asset.import",
                            "Remove or redact credentials from the host file before importing into the shared asset vault.",
                        )));
                    }
                    let blob = crate::store::sha256_bytes(&bytes);
                    Ok((path, bytes, blob))
                })
                .await?;
            let (actor_owned, call_owned, operation_owned) =
                (actor.to_owned(), invocation.to_owned(), op.id.clone());
            store
                .retry_busy_tx(move |db| {
                    store::put_prehashed_bytes(db, &blob, "application/octet-stream", &bytes)?;
                    db.execute_batch("SAVEPOINT import_metadata")?;
                    let saved = operations::save_asset(
                        db,
                        &actor_owned,
                        &call_owned,
                        &operation_owned,
                        &input.path,
                        input.base.as_deref(),
                        &blob,
                        &input.cues,
                        &input.qualifications,
                        input.resource.as_ref(),
                        input.pegboard.as_ref(),
                    );
                    if saved.is_err() {
                        db.execute_batch("ROLLBACK TO import_metadata")?;
                    }
                    db.execute_batch("RELEASE import_metadata")?;
                    // A stale metadata base cannot erase the already observed read.
                    match saved {
                        Ok(asset) => {
                            let mut result = json!({"reference":asset.handle(),"blob":blob,"bytes":bytes.len(),"source":path});
                            if let Some(other) =
                                super::discovery::other_registrations(db, &blob, &asset.id)?
                            {
                                result["existing_content"] = other;
                            }
                            Ok(result)
                        }
                        Err(error) => Ok(json!({"retained_blob":format!("object:{blob}"),"bytes":bytes.len(),"source":path,"asset_update_failed":sanitize_user_facing_error_for_db(db,&error.to_string())})),
                    }
                })
                .await
        }
        "image.render_svg" => {
            let x: tools::RenderSvg = serde_json::from_value(op.input.clone())?;
            let ref_owned = x.reference.clone();
            let (source, bytes) = store
                .retry_busy(move |s| -> Result<_> {
                    let asset = store::exact(&s.db, &ref_owned)?;
                    let source = asset.body["blob"]
                        .as_str()
                        .ok_or_else(|| failure("Missing SVG source bytes"))?
                        .to_owned();
                    let bytes = store::bytes(&s.db, &source)?;
                    Ok((source, bytes))
                })
                .await?;
            let (png, blob, width, height, omitted, source_width, source_height, scale, downscaled) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let image = crate::vector_preview::render(&bytes, 1.0, None).map_err(failure)?;
                    let png = image.pixels.encode_png()?;
                    let blob = crate::store::sha256_bytes(&png);
                    Ok((
                        png,
                        blob,
                        image.pixels.width(),
                        image.pixels.height(),
                        image.omitted_external_images,
                        image.source_width,
                        image.source_height,
                        image.scale,
                        image.downscaled,
                    ))
                })
                .await??;
            let png_len = png.len();
            let blob_for_tx = blob.clone();
            store
                .retry_busy_tx(move |db| {
                    store::put_prehashed_bytes(db, &blob_for_tx, "image/png", &png)
                })
                .await?;
            Ok(json!({
                "reference": format!("object:{blob}"),
                "source": x.reference,
                "source_bytes": format!("object:{source}"),
                "renderer": "resvg 0.45.1",
                "width": width,
                "height": height,
                "source_width": source_width,
                "source_height": source_height,
                "scale": scale,
                "downscaled": downscaled,
                "omitted_external_images": omitted,
                "image_blob": blob,
                "mime": "image/png",
                "bytes": png_len,
            }))
        }
        "image.read" => {
            let input: tools::ImageRead = serde_json::from_value(op.input.clone())?;
            let call_for_read = invocation.to_owned();
            let read_path = input.path.clone();
            let (path, bytes, mime, blob) = store
                .retry_busy(move |s| -> Result<_> {
                    let source = source_snapshot(&s.db, &call_for_read)?;
                    let directory = source.data["host_working_directory"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| cfg.working_directory.clone());
                    let (path, bytes) = super::workspace::read_file(&directory, &read_path)?;
                    let mime = context::image_media(&bytes).ok_or_else(|| {
                        failure("unsupported image bytes: PNG, JPEG, GIF or WebP required")
                    })?;
                    let blob = crate::store::sha256_bytes(&bytes);
                    Ok((path, bytes, mime, blob))
                })
                .await?;
            let byte_len = bytes.len();
            let blob_for_tx = blob.clone();
            store
                .retry_busy_tx(move |db| store::put_prehashed_bytes(db, &blob_for_tx, mime, &bytes))
                .await?;
            Ok(
                json!({"path":path,"reference":format!("object:{blob}"),"image_blob":blob,"mime":mime,"bytes":byte_len,"next_context":"Exact captured bytes are supplied as image input. Select reference in next_context.references to keep this image in later decisions without recapturing its host file."}),
            )
        }
        _ => Err(failure("unrecognized external effect")),
    }
}

async fn bundle_project(
    root: &Path,
    work: &str,
    actor: &str,
    call: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let selection = serde_json::from_value(input)?;
    let root = root.to_owned();
    let work = work.to_owned();
    let actor = actor.to_owned();
    let call = call.to_owned();
    let capture = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = Store::open(&root)?;
        let source = source_snapshot(&store.db, &call)?;
        let directory = PathBuf::from(
            source.data["host_working_directory"]
                .as_str()
                .ok_or_else(|| {
                    failure("The admitted decision did not name a shared working directory")
                })?,
        );
        let mut polled = None::<std::time::Instant>;
        super::workspace::bundle::capture(&directory, selection, || {
            if polled.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(100)) {
                return false;
            }
            polled = Some(std::time::Instant::now());
            control_observation(&store, &work, &actor).is_some()
        })
    })
    .await??;
    let receipt = capture.receipt();
    Ok((receipt, Some(ReturnedFile::ProjectZip(capture))))
}

const WEB_CACHE_TTL_SECONDS: i64 = 1800;

#[derive(Clone)]
enum SingleflightOutcome {
    Cached,
    FailureReceipt {
        receipt: Value,
        actor: String,
        observed_at: i64,
    },
    Aborted,
}

struct SingleflightSlot {
    notify: Arc<tokio::sync::Notify>,
    outcome: std::sync::Mutex<Option<SingleflightOutcome>>,
}

type WebSingleflightKey = (PathBuf, String, String, String);

static WEB_SINGLEFLIGHT: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<WebSingleflightKey, Arc<SingleflightSlot>>>,
> = std::sync::OnceLock::new();

struct SingleflightLeaderGuard {
    key: WebSingleflightKey,
    slot: Arc<SingleflightSlot>,
}

impl SingleflightLeaderGuard {
    fn finish(self, outcome: SingleflightOutcome) {
        {
            let mut guard = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(outcome);
            }
        }
    }
}

impl Drop for SingleflightLeaderGuard {
    fn drop(&mut self) {
        if let Some(map) = WEB_SINGLEFLIGHT.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                guard.remove(&self.key);
            }
        }
        {
            let mut guard = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(SingleflightOutcome::Aborted);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

enum SingleflightClaim {
    Leader(SingleflightLeaderGuard),
    Wait(Arc<SingleflightSlot>),
}

fn claim_web_singleflight(key: WebSingleflightKey) -> SingleflightClaim {
    let map =
        WEB_SINGLEFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return SingleflightClaim::Wait(Arc::clone(existing));
    }
    let slot = Arc::new(SingleflightSlot {
        notify: Arc::new(tokio::sync::Notify::new()),
        outcome: std::sync::Mutex::new(None),
    });
    guard.insert(key.clone(), Arc::clone(&slot));
    SingleflightClaim::Leader(SingleflightLeaderGuard { key, slot })
}

fn should_cache_web_receipt(tool: &str, receipt: &Value) -> bool {
    match tool {
        "web.search" => super::web_search::is_cacheable_receipt(receipt),
        "web.fetch" | "web.browse" => receipt["success"] == true,
        _ => receipt["success"] == true,
    }
}

fn stamp_cached_web_receipt(cached: &mut Value, entry: &store::WebCacheEntry, actor: &str) {
    if let Some(obj) = cached.as_object_mut() {
        obj.insert("cached".into(), json!(true));
        obj.insert("cached_from_actor".into(), json!(entry.actor));
        obj.insert("cached_from_peer".into(), json!(entry.actor != actor));
        obj.insert("original_observed_at".into(), json!(entry.stored_at));
        obj.insert(
            "cache_age_seconds".into(),
            json!(now().saturating_sub(entry.stored_at)),
        );
        if !obj.contains_key("original_elapsed_ms") {
            if let Some(elapsed) = obj.get("elapsed_ms").cloned() {
                obj.insert("original_elapsed_ms".into(), elapsed);
            }
        }
        obj.insert("elapsed_ms".into(), json!(0));
    }
}

fn lookup_cached_web_receipt(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    tool: &str,
    cache_keys: &[String],
) -> Result<Option<Value>> {
    if cache_keys.is_empty() {
        return Ok(None);
    }
    let min_stored_at = now().saturating_sub(WEB_CACHE_TTL_SECONDS);
    let Some(entry) = store::get_web_cache_any(db, work, tool, cache_keys, min_stored_at)? else {
        return Ok(None);
    };
    let Ok(mut cached) = store::object::<Value>(db, &entry.receipt_digest) else {
        return Ok(None);
    };
    if !should_cache_web_receipt(tool, &cached) {
        return Ok(None);
    }
    stamp_cached_web_receipt(&mut cached, &entry, actor);
    Ok(Some(cached))
}

async fn lookup_web_cache_async(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    cache_keys: &[String],
) -> Result<Option<Value>> {
    if cache_keys.is_empty() {
        return Ok(None);
    }
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        let root_owned = root.to_path_buf();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let tool_owned = tool.to_owned();
        let keys_owned = cache_keys.to_vec();
        let res = tokio::task::spawn_blocking(move || {
            let db = store::open_inspection(&root_owned)?;
            lookup_cached_web_receipt(&db, &work_owned, &actor_owned, &tool_owned, &keys_owned)
        })
        .await
        .map_err(|e| failure(format!("blocking web cache lookup task panicked: {e}")))?;
        match res {
            Ok(val) => return Ok(val),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                drop(err);
                tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

#[allow(clippy::too_many_arguments)]
async fn persist_web_cache_entry(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    cache_key: &str,
    browse_alias_input: Option<super::web_browse::Browse>,
    receipt: Value,
    file: Option<ReturnedFile>,
) -> Result<Value> {
    let prepared_file = match file {
        Some(returned) => {
            let prepared = tokio::task::spawn_blocking(move || returned.prepare())
                .await
                .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))??;
            Some(prepared)
        }
        None => None,
    };
    let mut store = AsyncStore::open(root).await?;
    let work_owned = work.to_owned();
    let tool_owned = tool.to_owned();
    let key_owned = cache_key.to_owned();
    let actor_owned = actor.to_owned();
    store
        .retry_busy_tx(move |db| {
            let mut attempt_receipt = receipt.clone();
            if let Some(returned) = prepared_file.as_ref() {
                returned.retain(db, &mut attempt_receipt)?;
            }
            let receipt_digest = store::put(db, &attempt_receipt)?;
            let stored_at = now();
            store::put_web_cache(
                db,
                &work_owned,
                &tool_owned,
                &key_owned,
                &receipt_digest,
                &actor_owned,
                stored_at,
            )?;
            if let Some(browse_input) = browse_alias_input.as_ref() {
                let requested = attempt_receipt["requested_url"]
                    .as_str()
                    .unwrap_or(&browse_input.url);
                if let Some(final_url) = attempt_receipt["final_url"].as_str() {
                    let norm_req = super::web_browse::normalize_cache_url(requested);
                    if let Some(norm_final) = super::web_browse::normalize_cache_url(final_url) {
                        if norm_req.as_deref() != Some(norm_final.as_str()) {
                            if let Some(alias_key) =
                                super::web_browse::cache_key_for_url(&norm_final, browse_input)
                            {
                                if alias_key != key_owned {
                                    store::put_web_cache(
                                        db,
                                        &work_owned,
                                        &tool_owned,
                                        &alias_key,
                                        &receipt_digest,
                                        &actor_owned,
                                        stored_at,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
            Ok(attempt_receipt)
        })
        .await
}

async fn persist_returned_file_for_receipt(
    root: &Path,
    receipt: Value,
    file: ReturnedFile,
) -> Result<Value> {
    let prepared = tokio::task::spawn_blocking(move || file.prepare())
        .await
        .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))??;
    let mut store = AsyncStore::open(root).await?;
    store
        .retry_busy_tx(move |db| {
            let mut attempt_receipt = receipt.clone();
            prepared.retain(db, &mut attempt_receipt)?;
            Ok(attempt_receipt)
        })
        .await
}

#[allow(clippy::too_many_arguments)]
async fn run_cached_web_effect<F, Fut>(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    store_key: Option<String>,
    lookup_keys: Vec<String>,
    singleflight_key: Option<String>,
    mut browse_alias_input: Option<super::web_browse::Browse>,
    bypass_read: bool,
    execute: F,
) -> Result<(Value, Option<ReturnedFile>)>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(Value, Option<ReturnedFile>)>>,
{
    if store_key.is_none() && lookup_keys.is_empty() {
        return execute().await;
    }
    if bypass_read {
        let (receipt, file) = execute().await?;
        if should_cache_web_receipt(tool, &receipt) {
            if let Some(key) = store_key.as_deref() {
                let retained = persist_web_cache_entry(
                    root,
                    work,
                    actor,
                    tool,
                    key,
                    browse_alias_input.take(),
                    receipt,
                    file,
                )
                .await?;
                return Ok((retained, None));
            }
        }
        return Ok((receipt, file));
    }
    let sf_token = singleflight_key
        .or_else(|| store_key.clone())
        .or_else(|| lookup_keys.first().cloned())
        .expect("non-empty cache key");
    let sf_key = (
        root.to_path_buf(),
        work.to_owned(),
        tool.to_owned(),
        sf_token,
    );
    let mut execute = Some(execute);
    loop {
        if control_stopped_async(root, work, actor).await {
            return Err(failure("Operation interrupted by workspace control"));
        }
        if let Some(cached) = lookup_web_cache_async(root, work, actor, tool, &lookup_keys).await? {
            return Ok((cached, None));
        }
        match claim_web_singleflight(sf_key.clone()) {
            SingleflightClaim::Leader(leader_guard) => {
                if let Some(cached) =
                    lookup_web_cache_async(root, work, actor, tool, &lookup_keys).await?
                {
                    leader_guard.finish(SingleflightOutcome::Cached);
                    return Ok((cached, None));
                }
                let run = execute.take().expect("web effect executes once");
                // Do NOT hold any SQLite connection across 30-90s network/browser I/O.
                let (receipt, file) = run().await?;
                if should_cache_web_receipt(tool, &receipt) {
                    if let Some(key) = store_key.as_deref() {
                        let retained_receipt = persist_web_cache_entry(
                            root,
                            work,
                            actor,
                            tool,
                            key,
                            browse_alias_input.take(),
                            receipt,
                            file,
                        )
                        .await?;
                        leader_guard.finish(SingleflightOutcome::Cached);
                        return Ok((retained_receipt, None));
                    }
                    leader_guard.finish(SingleflightOutcome::Aborted);
                    return Ok((receipt, file));
                }
                if receipt["failure"].as_str() == Some("cancelled") {
                    leader_guard.finish(SingleflightOutcome::Aborted);
                    return Ok((receipt, file));
                }
                let final_receipt = match file {
                    Some(returned) => {
                        persist_returned_file_for_receipt(root, receipt, returned).await?
                    }
                    None => receipt,
                };
                leader_guard.finish(SingleflightOutcome::FailureReceipt {
                    receipt: final_receipt.clone(),
                    actor: actor.to_owned(),
                    observed_at: now(),
                });
                return Ok((final_receipt, None));
            }
            SingleflightClaim::Wait(slot) => {
                let outcome = loop {
                    let notified = slot.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if let Some(outcome) = slot
                        .outcome
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    {
                        break outcome;
                    }
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(root, work, actor).await {
                                return Err(failure("Operation interrupted by workspace control"));
                            }
                        }
                    }
                };
                match outcome {
                    SingleflightOutcome::Cached | SingleflightOutcome::Aborted => continue,
                    SingleflightOutcome::FailureReceipt {
                        mut receipt,
                        actor: from_actor,
                        observed_at,
                    } => {
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.insert("coalesced".into(), json!(true));
                            obj.insert("coalesced_from_actor".into(), json!(from_actor));
                            obj.insert("original_observed_at".into(), json!(observed_at));
                        }
                        return Ok((receipt, None));
                    }
                }
            }
        }
    }
}

async fn working_directory_async(root: &Path) -> Option<PathBuf> {
    let root_owned = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        store::open_inspection(&root_owned)
            .ok()
            .and_then(|db| store::required(&db, "config", "runtime").ok())
            .and_then(|record| serde_json::from_value::<Config>(record.body).ok())
            .map(|c| c.working_directory)
    })
    .await
    .ok()
    .flatten()
}

fn canonicalize_git_remote_for_match(remote: &str) -> Option<String> {
    let normalized = super::web_browse::normalize_cache_url(remote)
        .unwrap_or_else(|| remote.trim().to_owned());
    let trimmed = normalized.trim_end_matches('/');
    let without_git = trimmed
        .strip_suffix(".git")
        .or_else(|| trimmed.strip_suffix(".GIT"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    (!without_git.is_empty()).then(|| without_git.to_owned())
}

fn url_matches_git_remote(browsed_url: &str, canonical_remote: &str) -> bool {
    let Some(norm_browsed) = super::web_browse::normalize_cache_url(browsed_url) else {
        return false;
    };
    let Some(norm_remote) = canonicalize_git_remote_for_match(canonical_remote) else {
        return false;
    };
    let browsed = norm_browsed.trim_end_matches('/');
    if browsed.eq_ignore_ascii_case(&norm_remote) {
        return true;
    }
    if browsed.len() > norm_remote.len()
        && browsed
            .get(..norm_remote.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&norm_remote))
    {
        matches!(browsed.as_bytes()[norm_remote.len()], b'/' | b'?' | b'#')
    } else {
        false
    }
}

async fn fetch_source(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web::Fetch = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let key = super::web::cache_key(&parsed);
    let lookup_keys: Vec<String> = key.clone().into_iter().collect();
    parsed.fresh = bypass_read;
    run_cached_web_effect(
        root,
        work,
        actor,
        "web.fetch",
        key.clone(),
        lookup_keys,
        key,
        None,
        bypass_read,
        || async move {
            let (receipt, body) =
                super::web::fetch(parsed, || control_stopped_async(root, work, actor)).await?;
            Ok((receipt, body.map(ReturnedFile::Web)))
        },
    )
    .await
}

async fn search_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web_search::Search = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let key = super::web_search::cache_key(&parsed);
    let lookup_keys: Vec<String> = key.clone().into_iter().collect();
    parsed.fresh = bypass_read;
    run_cached_web_effect(
        root,
        work,
        actor,
        "web.search",
        key.clone(),
        lookup_keys,
        key,
        None,
        bypass_read,
        || async move {
            let ws = working_directory_async(root).await;
            let (receipt, output) = super::web_search::search(parsed, ws.as_deref(), || {
                control_stopped_async(root, work, actor)
            })
            .await?;
            Ok((receipt, output.map(ReturnedFile::WebSearch)))
        },
    )
    .await
}

async fn browse_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web_browse::Browse = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let store_key = super::web_browse::cache_key(&parsed);
    let lookup_keys = super::web_browse::lookup_cache_keys(&parsed);
    let singleflight_key =
        super::web_browse::singleflight_key(&parsed).or_else(|| store_key.clone());
    let alias_input = parsed.clone();
    let projection_input = parsed.clone();
    let requested_url_for_match = parsed.url.clone();
    parsed.fresh = bypass_read;
    let (mut receipt, file) = run_cached_web_effect(
        root,
        work,
        actor,
        "web.browse",
        store_key,
        lookup_keys,
        singleflight_key,
        Some(alias_input),
        bypass_read,
        || async move {
            let ws = working_directory_async(root).await;
            let (receipt, output) =
                super::web_browse::browse_async(parsed, ws.as_deref(), || {
                    control_stopped_async(root, work, actor)
                })
                .await?;
            Ok((receipt, output.map(ReturnedFile::WebBrowse)))
        },
    )
    .await?;
    if receipt["cached"] == true {
        let base_receipt = receipt.clone();
        let reproject_res: Result<Value> = async {
            let mut store = AsyncStore::open(root).await?;
            store
                .retry_busy(move |s| {
                    let mut projected = base_receipt.clone();
                    super::web_browse::reproject_cached_receipt_for_browse(
                        &s.db,
                        &mut projected,
                        &projection_input,
                    )?;
                    Ok(projected)
                })
                .await
        }
        .await;
        match reproject_res {
            Ok(projected) => receipt = projected,
            Err(err) => {
                emit_runner_jsonl(json!({
                    "event": "web_browse_reproject_error",
                    "work": work,
                    "actor": actor,
                    "error": sanitize_user_facing_error(&err.to_string()),
                }));
            }
        }
    }
    if let Some(working_dir) = working_directory_async(root).await {
        let remote_opt = tokio::task::spawn_blocking(move || {
            context::canonical_git_remote_origin(&working_dir)
        })
        .await
        .ok()
        .flatten();
        if let Some(remote) = remote_opt {
            let final_url = receipt["final_url"].as_str().unwrap_or("");
            if url_matches_git_remote(&requested_url_for_match, &remote)
                || (!final_url.is_empty() && url_matches_git_remote(final_url, &remote))
            {
                if let Some(obj) = receipt.as_object_mut() {
                    obj.insert(
                        "local_checkout_match".into(),
                        json!({
                            "remote": remote,
                            "hint": "Already checked out locally in host_working_directory; prefer workspace.list/workspace.find/workspace.open/command.local.",
                        }),
                    );
                }
            }
        }
    }
    Ok((receipt, file))
}

const MAX_CONCURRENT_READ_WEB_EFFECTS: usize = 4;

fn is_parallel_safe_outbox_tool(tool: &str) -> bool {
    matches!(
        tool,
        "web.search"
            | "web.fetch"
            | "web.browse"
            | "workspace.list"
            | "workspace.find"
            | "image.read"
            | "image.render_svg"
            | "document.print_html"
            | "document.render_pdf"
            | "compute.inspect"
            | "geometry.inspect_stl"
            | "geometry.render"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceLockMode {
    None,
    Read,
    Write,
}

fn workspace_lock_mode(op: &Operation) -> WorkspaceLockMode {
    match op.tool.as_str() {
        "command.local" => {
            match serde_json::from_value::<super::commands::local::Run>(op.input.clone()) {
                Ok(run)
                    if run.receiving.is_some()
                        || run.effective_directory()
                            == super::commands::local::Directory::Scratch =>
                {
                    WorkspaceLockMode::None
                }
                _ => WorkspaceLockMode::Write,
            }
        }
        "command.run" | "command.install" | "geometry.install" | "workspace.bundle" => {
            WorkspaceLockMode::Write
        }
        "workspace.write"
        | "workspace.edit"
        | "workspace.list"
        | "workspace.find"
        | "workspace.open"
        | "asset.import"
        | "image.read" => WorkspaceLockMode::Read,
        _ => WorkspaceLockMode::None,
    }
}

#[allow(dead_code)]
enum WorkspaceLockGuard {
    Read(tokio::sync::OwnedRwLockReadGuard<()>),
    Write(tokio::sync::OwnedRwLockWriteGuard<()>),
}

static WORKSPACE_MUTATION_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::RwLock<()>>>>,
> = std::sync::OnceLock::new();

fn workspace_mutation_lock(root: &Path) -> Arc<tokio::sync::RwLock<()>> {
    let map = WORKSPACE_MUTATION_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    let lock = Arc::new(tokio::sync::RwLock::new(()));
    guard.insert(key, Arc::clone(&lock));
    lock
}

fn collect_object_digest(val: Option<&Value>, out: &mut BTreeSet<String>) {
    if let Some(s) = val.and_then(Value::as_str) {
        if let Some(digest) = s.strip_prefix("object:") {
            if !digest.is_empty() {
                out.insert(digest.to_owned());
            }
        }
    }
}

fn record_tool_result_provenance(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    tool: &str,
    receipt_digest: &str,
    value: &Value,
    source_event_seq: i64,
) -> Result<()> {
    let visibility = if tool == "persona.assess" {
        "private"
    } else {
        "work"
    };
    store::record_object_provenance(
        db,
        receipt_digest,
        work,
        actor,
        "tool_result",
        Some(tool),
        visibility,
        source_event_seq,
    )?;
    let mut inner = BTreeSet::new();
    for key in [
        "reference",
        "links_reference",
        "screenshot_reference",
        "manifest",
        "object",
        "retained_blob",
        "mesh",
        "diagnostics",
        "dependencies",
        "receipt",
    ] {
        collect_object_digest(value.get(key), &mut inner);
    }
    collect_object_digest(value.pointer("/stdout/object"), &mut inner);
    collect_object_digest(value.pointer("/stderr/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stdout/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stderr/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stdin_text/object"), &mut inner);
    if let Some(outputs) = value.pointer("/result/outputs").and_then(Value::as_object) {
        for item in outputs.values() {
            collect_object_digest(item.get("object"), &mut inner);
        }
    }
    if let Some(files) = value.get("files").and_then(Value::as_array) {
        for item in files {
            collect_object_digest(item.get("object"), &mut inner);
            collect_object_digest(item.get("reference"), &mut inner);
        }
    }
    for digest in inner {
        if digest != receipt_digest {
            store::record_object_provenance(
                db,
                &digest,
                work,
                actor,
                "tool_output",
                Some(tool),
                visibility,
                source_event_seq,
            )?;
        }
    }
    Ok(())
}

async fn execute_outbox_effect(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: Operation,
) -> Result<(Value, Option<ReturnedFile>)> {
    match op.tool.as_str() {
        "document.print_html" | "document.render_pdf" => pdf::execute(root, work, actor, op).await,
        "web.fetch" => fetch_source(root, work, actor, op.input).await,
        "web.search" => search_web(root, work, actor, op.input).await,
        "web.browse" => browse_web(root, work, actor, op.input).await,
        "workspace.bundle" => bundle_project(root, work, actor, invocation, op.input).await,
        _ => external(root, work, actor, invocation, &op)
            .await
            .map(|value| (value, None)),
    }
}

fn canceled_control_since(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    snapshot_control_versions: &Value,
) -> Result<Option<(String, String, String)>> {
    let Some(base_versions) = snapshot_control_versions.as_object() else {
        return Ok(None);
    };
    let mut stmt = db.prepare_cached(
        "SELECT v.revision, json_extract(CAST(o.bytes AS TEXT), '$.reason')
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'control'
           AND v.id = ?1
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.state') = 'canceled'
           AND CAST(json_extract(CAST(o.bytes AS TEXT), '$.revision') AS INTEGER) > ?2
         ORDER BY v.revision DESC
         LIMIT 1",
    )?;
    for scope in [
        "global".to_owned(),
        format!("work:{work}"),
        format!("persona:{actor}"),
    ] {
        let base_rev = base_versions.get(&scope).and_then(Value::as_i64).unwrap_or(0);
        let row: Option<(i64, Option<String>)> = stmt
            .query_row(params![&scope, base_rev], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((ver_rev, reason)) = row {
            let control_ref = format!("control:{scope}@{ver_rev}");
            let cancel_reason = reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Canceled by execution control before dispatch.".to_owned());
            return Ok(Some((scope, control_ref, cancel_reason)));
        }
    }
    Ok(None)
}

async fn effects_with_store(
    store: &mut AsyncStore,
    actor: &str,
    selected_work: &str,
) -> Result<()> {
    let root = store.root.clone();
    loop {
        type OutboxBatchEntry = (String, String, String, Operation);
        type OutboxBatchPlan = (Vec<OutboxBatchEntry>, WorkspaceLockMode);
        let batch_plan = {
            let actor_owned = actor.to_owned();
            let selected_work_owned = selected_work.to_owned();
            store
                .retry_busy(move |s| -> Result<Option<OutboxBatchPlan>> {
                        let pending_rows: Vec<(String, String, String, String)> = {
                            let mut stmt = s.db.prepare_cached(
                                "SELECT id,work,invocation,operation FROM outbox
                                 WHERE actor=?1 AND work=?2 AND state='pending'
                                 ORDER BY rowid
                                 LIMIT ?3",
                            )?;
                            let rows = stmt
                                .query_map(
                                    params![
                                        &actor_owned,
                                        &selected_work_owned,
                                        MAX_CONCURRENT_READ_WEB_EFFECTS as i64
                                    ],
                                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                                )?
                                .collect::<std::result::Result<Vec<_>, _>>()?;
                            rows
                        };
                        if pending_rows.is_empty() {
                            return Ok(None);
                        }
                        // Batch up to MAX_CONCURRENT_READ_WEB_EFFECTS contiguous parallel-safe
                        // outbox effects that share the exact same `WorkspaceLockMode`, while
                        // keeping mutating tools (`workspace.write`, `command.local`, etc.)
                        // strictly ordered. Never batch `WorkspaceLockMode::Read` workspace ops
                        // with slow lock-free ops (`web.browse`, `web.search`, `web.fetch`, etc.)
                        // so `WORKSPACE_MUTATION_LOCKS.read()` is never held across network/browser I/O.
                        let mut candidate_batch: Vec<(String, String, String, Operation)> =
                            Vec::with_capacity(pending_rows.len());
                        let mut batch_lock_mode = WorkspaceLockMode::None;
                        for (effect, work, invocation, operation_digest) in pending_rows {
                            let op: Operation = store::object(&s.db, &operation_digest)?;
                            let op_lock_mode = workspace_lock_mode(&op);
                            if candidate_batch.is_empty() {
                                let parallel_safe = is_parallel_safe_outbox_tool(&op.tool);
                                batch_lock_mode = op_lock_mode;
                                candidate_batch.push((effect, work, invocation, op));
                                if !parallel_safe {
                                    break;
                                }
                            } else if is_parallel_safe_outbox_tool(&op.tool)
                                && op_lock_mode == batch_lock_mode
                            {
                                candidate_batch.push((effect, work, invocation, op));
                            } else {
                                break;
                            }
                        }
                        let first_work = &candidate_batch[0].1;
                        if control_observation(s, first_work, &actor_owned).is_some() {
                            return Ok(None);
                        }
                        Ok(Some((candidate_batch, batch_lock_mode)))
                    },
                )
                .await?
        };
        let Some((candidate_batch, batch_lock_mode)) = batch_plan else {
            return Ok(());
        };
        let first_work = candidate_batch[0].1.clone();
        // Operation-aware workspace RwLock BEFORE transitioning outbox state to
        // `'dispatched'` so stop signals leave rows cleanly `'pending'`.
        // `batch_lock_mode` is uniform across `candidate_batch`.
        let _ws_mutation_guard = match batch_lock_mode {
            WorkspaceLockMode::None => None,
            WorkspaceLockMode::Read => {
                let lock = workspace_mutation_lock(&root);
                let acquire = lock.read_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(&root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Read(guard))
            }
            WorkspaceLockMode::Write => {
                let lock = workspace_mutation_lock(&root);
                let acquire = lock.write_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(&root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Write(guard))
            }
        };
        let (dispatched_batch, any_superseded) = {
            let actor_owned = actor.to_owned();
            store
                .retry_busy_tx(move |db| {
                    let mut dispatched = Vec::with_capacity(candidate_batch.len());
                    let mut superseded = false;
                    for (effect, work, invocation, op) in &candidate_batch {
                        if store::stopped(db, work, &actor_owned)?.is_some()
                            || crate::process_control::signal().is_some()
                        {
                            break;
                        }
                        let source = source_snapshot(db, invocation)?;
                        if let Some((scope, control_ref, cancel_reason)) = canceled_control_since(
                            db,
                            work,
                            &actor_owned,
                            &source.data["control_versions"],
                        )? {
                            let result = store::put(
                                db,
                                &json!({
                                    "dispatched": false,
                                    "success": false,
                                    "canceled": true,
                                    "automatic_retry": false,
                                    "control": control_ref,
                                    "scope": scope,
                                    "reason": cancel_reason,
                                }),
                            )?;
                            let changed = db.execute(
                                "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
                                params![effect, result],
                            )?;
                            if changed == 1 {
                                store::clear_outbox_claims_for(db, effect)?;
                                store::event(
                                    db,
                                    work,
                                    &actor_owned,
                                    &actor_owned,
                                    "tool_result",
                                    &json!({
                                        "operation": op.id,
                                        "tool": op.tool,
                                        "effect": effect,
                                        "result": format!("object:{result}"),
                                        "context": "complete",
                                        "canceled_by_control": control_ref,
                                    }),
                                    Some(invocation),
                                )?;
                            }
                            superseded = true;
                            continue;
                        }
                        let current = store::required(db, "persona", &actor_owned)?;
                        let mandate = store::required(db, "work", work)?;
                        let persona_changed = current.reference.revision != source.persona_revision
                            && !(op.tool != "persona.assess"
                                && source.persona_revision.checked_add(1)
                                    == Some(current.reference.revision)
                                && store::written_by(db, &current, invocation)?);
                        let work_changed = snapshot_work_reference(&source.data)
                            != Some(mandate.reference.handle().as_str());
                        if persona_changed || work_changed {
                            let result = store::put(
                                db,
                                &json!({
                                    "dispatched": false,
                                    "success": false,
                                    "reason": "The mandate or the persona configuration changed before dispatch. Reconsider the effect in a fresh decision.",
                                    "current_persona": current.reference.handle(),
                                    "current_work": mandate.reference.handle(),
                                }),
                            )?;
                            let changed = db.execute(
                                "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
                                params![effect, result],
                            )?;
                            if changed > 0 {
                                store::clear_outbox_claims_for(db, effect)?;
                                store::event(
                                    db,
                                    work,
                                    &actor_owned,
                                    &actor_owned,
                                    "tool_result",
                                    &json!({
                                        "operation": op.id,
                                        "tool": op.tool,
                                        "effect": effect,
                                        "result": format!("object:{result}"),
                                        "context": "complete",
                                    }),
                                    Some(invocation),
                                )?;
                                superseded = true;
                            }
                            continue;
                        }
                        let changed = db.execute(
                            "UPDATE outbox SET state='dispatched' WHERE id=?1 AND state='pending'",
                            [effect.as_str()],
                        )?;
                        if changed != 1 {
                            return Err(failure("effect dispatch lost ownership"));
                        }
                        dispatched.push((
                            effect.clone(),
                            work.clone(),
                            invocation.clone(),
                            op.clone(),
                        ));
                    }
                    Ok((dispatched, superseded))
                })
                .await?
        };
        if any_superseded {
            notify_workspace_wakeup(&root);
        }
        if dispatched_batch.is_empty() {
            let fw = first_work;
            let act = actor.to_owned();
            if store
                .run(move |s| Ok(control_observation(s, &fw, &act).is_some()))
                .await?
            {
                return Ok(());
            }
            continue;
        }
        let completed_batch: Vec<(String, String, String, Operation, Value, Option<ReturnedFile>)> =
            if dispatched_batch.len() == 1 {
                let (effect, work, invocation, op) = dispatched_batch.into_iter().next().unwrap();
                let result =
                    execute_outbox_effect(&root, &work, actor, &invocation, op.clone()).await;
                let (value, file) = match result {
                    Ok(pair) => pair,
                    Err(error) => (
                        json!({"error":sanitize_user_facing_error(&error.to_string()),"success":false,"automatic_retry":false}),
                        None,
                    ),
                };
                vec![(effect, work, invocation, op, value, file)]
            } else {
                let mut effect_tasks = tokio::task::JoinSet::new();
                let mut task_indices: std::collections::HashMap<tokio::task::Id, usize> =
                    std::collections::HashMap::with_capacity(dispatched_batch.len());
                for (idx, (_, work, invocation, op)) in dispatched_batch.iter().enumerate() {
                    let root_owned = root.clone();
                    let work_owned = work.clone();
                    let actor_owned = actor.to_owned();
                    let invocation_owned = invocation.clone();
                    let op_owned = op.clone();
                    let handle = effect_tasks.spawn(async move {
                        execute_outbox_effect(
                            &root_owned,
                            &work_owned,
                            &actor_owned,
                            &invocation_owned,
                            op_owned,
                        )
                        .await
                    });
                    task_indices.insert(handle.id(), idx);
                }
                type OutboxEffectOutcome = Result<(Value, Option<ReturnedFile>)>;
                let mut outcomes: Vec<Option<OutboxEffectOutcome>> =
                    (0..dispatched_batch.len()).map(|_| None).collect();
                while let Some(joined) = effect_tasks.join_next_with_id().await {
                    match joined {
                        Ok((id, res)) => {
                            if let Some(idx) = task_indices.remove(&id) {
                                outcomes[idx] = Some(res);
                            }
                        }
                        Err(join_err) => {
                            if let Some(idx) = task_indices.remove(&join_err.id()) {
                                outcomes[idx] = Some(Err(failure(format!(
                                    "outbox effect task panicked or aborted: {join_err}"
                                ))));
                            }
                        }
                    }
                }
                dispatched_batch
                    .into_iter()
                    .zip(outcomes)
                    .map(|((effect, work, invocation, op), res_opt)| {
                        let (value, file) = match res_opt.unwrap_or_else(|| {
                            Err(failure("outbox effect produced no outcome"))
                        }) {
                            Ok(pair) => pair,
                            Err(error) => (
                                json!({"error":sanitize_user_facing_error(&error.to_string()),"success":false,"automatic_retry":false}),
                                None,
                            ),
                        };
                        (effect, work, invocation, op, value, file)
                    })
                    .collect()
            };
        // Pre-hash ReturnedFile payloads completely outside SQLite's BEGIN IMMEDIATE lock.
        let has_any_file = completed_batch.iter().any(|(_, _, _, _, _, f)| f.is_some());
        type PreparedOutboxEntry = (
            String,
            String,
            String,
            Operation,
            Value,
            Option<PreparedReturnedFile>,
            Option<String>,
        );
        let prepared_batch: Vec<PreparedOutboxEntry> = if has_any_file {
            tokio::task::spawn_blocking(move || {
                completed_batch
                    .into_iter()
                    .map(|(effect, work, invocation, op, value, file)| match file {
                        Some(returned) => match returned.prepare() {
                            Ok(prepared) => {
                                (effect, work, invocation, op, value, Some(prepared), None)
                            }
                            Err(err) => (
                                effect,
                                work,
                                invocation,
                                op,
                                value,
                                None,
                                Some(err.to_string()),
                            ),
                        },
                        None => (effect, work, invocation, op, value, None, None),
                    })
                    .collect()
            })
            .await
            .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))?
        } else {
            completed_batch
                .into_iter()
                .map(|(effect, work, invocation, op, value, _)| {
                    (effect, work, invocation, op, value, None, None)
                })
                .collect()
        };
        let completed_logs = {
            let actor_owned = actor.to_owned();
            store
                .retry_busy_tx(move |db| {
                    let mut logs = Vec::with_capacity(prepared_batch.len());
                    for (effect, work, invocation, op, base_value, file, prep_err) in
                        &prepared_batch
                    {
                        let mut value = base_value.clone();
                        if let Some(prep_err_msg) = prep_err.as_deref() {
                            let prior = std::mem::take(&mut value);
                            value = json!({
                                "error": sanitize_user_facing_error_for_db(
                                    db,
                                    &format!("Host output retention failed after execution: {prep_err_msg}"),
                                ),
                                "success": false,
                                "automatic_retry": false,
                                "execution_observed": prior,
                            });
                        } else if let Some(file) = file.as_ref() {
                            if let Err(retain_err) = file.retain(db, &mut value) {
                                if is_transient_sqlite_busy(&retain_err) {
                                    return Err(retain_err);
                                }
                                let prior = std::mem::take(&mut value);
                                value = json!({
                                    "error": sanitize_user_facing_error_for_db(
                                        db,
                                        &format!("Host output retention failed after execution: {retain_err}"),
                                    ),
                                    "success": false,
                                    "automatic_retry": false,
                                    "execution_observed": prior,
                                });
                            }
                        }
                        let digest = store::put(db, &value)?;
                        if db.execute(
                            "UPDATE outbox SET state='completed',result=?2 WHERE id=?1 AND state='dispatched'",
                            params![effect, digest],
                        )? != 1
                        {
                            return Err(failure("Effect completion lost its dispatched outbox entry"));
                        }
                        if matches!(op.tool.as_str(), "workspace.write" | "workspace.edit") {
                            let norm_path = op.input["path"]
                                .as_str()
                                .and_then(|p| super::workspace::normalize_relative_path(p).ok());
                            let final_head = value["error"]
                                .is_null()
                                .then(|| {
                                    value["sha256"].as_str().zip(
                                        value["bytes"]
                                            .as_u64()
                                            .and_then(|b| usize::try_from(b).ok()),
                                    )
                                })
                                .flatten();
                            if let Some(path) = norm_path {
                                store::clear_workspace_file_outbox(
                                    db,
                                    &path,
                                    effect,
                                    final_head,
                                    now(),
                                )?;
                            } else {
                                store::clear_outbox_claims_for(db, effect)?;
                            }
                        }
                        let event_seq = store::event(
                            db,
                            work,
                            &actor_owned,
                            &actor_owned,
                            "tool_result",
                            &json!({"operation":op.id,"tool":op.tool,"effect":effect,"result":format!("object:{digest}"),"context":"complete"}),
                            Some(invocation),
                        )?;
                        record_tool_result_provenance(
                            db,
                            work,
                            &actor_owned,
                            &op.tool,
                            &digest,
                            &value,
                            event_seq,
                        )?;
                        if op.tool == "command.local" {
                            if let Err(check_err) = super::commands::local::publish_receiving_check(
                                db,
                                &actor_owned,
                                invocation,
                                effect,
                                &value,
                                &digest,
                            ) {
                                if is_transient_sqlite_busy(&check_err) {
                                    return Err(check_err);
                                }
                                emit_runner_jsonl(json!({
                                    "event": "receiving_check_publish_error",
                                    "work": work,
                                    "actor": &actor_owned,
                                    "effect": effect,
                                    "error": sanitize_user_facing_error_for_db(db, &check_err.to_string()),
                                }));
                            }
                        }
                        logs.push((op.tool.clone(), effect.clone(), digest));
                    }
                    Ok(logs)
                })
                .await?
        };
        notify_workspace_wakeup(&root);
        for (tool, effect, result_digest) in completed_logs {
            emit_runner_jsonl(json!({"event":"effect_completed","actor":actor,"tool":tool,"effect":effect,"result_digest":result_digest}));
        }
    }
}

const GEOMETRY_INSTALL_PACKAGE: &str = "openscad-wasm-0.0.4";
const GEOMETRY_INSTALL_MODULE_SHA256: &str =
    "129a861c3acc1070ea88d8806fa3c1f286fc5a6cb96d9252fd6e4f27a88079ab";

type WorkspaceFileHead = (String, usize);
type ReconciledWorkspaceHead = (String, String, Option<WorkspaceFileHead>);

struct ReconciledOutbox {
    value: Value,
    workspace_head: Option<ReconciledWorkspaceHead>,
}

fn resolve_outbox_workspace_dir(db: &rusqlite::Connection, call: &str) -> Option<PathBuf> {
    source_snapshot(db, call)
        .ok()
        .and_then(|s| s.data["host_working_directory"].as_str().map(PathBuf::from))
        .or_else(|| {
            store::required(db, "config", "runtime")
                .ok()
                .and_then(|c| serde_json::from_value::<Config>(c.body).ok())
                .map(|cfg| cfg.working_directory)
        })
}

fn reconcile_outbox_destination(
    db: &rusqlite::Connection,
    effect: &str,
    work: &str,
    actor: &str,
    call: &str,
    op: &Operation,
) -> Result<Option<ReconciledOutbox>> {
    match op.tool.as_str() {
        "command.local" | "command.run" => {
            let prefix = if op.tool == "command.local" {
                "local-"
            } else {
                "command-"
            };
            let origin = super::commands::Origin {
                actor,
                work: Some(work),
                invocation: Some(call),
                operation: Some(&op.id),
            };
            let Ok(bytes) = serde_json::to_vec(&origin) else {
                return Ok(None);
            };
            let run_id = format!("{prefix}{}", crate::store::sha256_bytes(&bytes));
            if let Some(record) = store::head(db, "command_run", &run_id)? {
                return Ok(Some(ReconciledOutbox {
                    value: json!({"receipt": record.reference.handle(), "result": record.body}),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "command.install" => {
            let Ok(input) = serde_json::from_value::<super::commands::Install>(op.input.clone())
            else {
                return Ok(None);
            };
            let Ok(digest) = super::commands::validate_install(db, &input) else {
                return Ok(None);
            };
            let install_id = match input.engine {
                super::commands::Engine::Ngspice => "ngspice-wasm-0.0.0".to_owned(),
                super::commands::Engine::Python => "cpython-wasi-3.12.0".to_owned(),
                super::commands::Engine::Wasi => format!("wasi-{digest}"),
            };
            let Some(record) = store::head(db, "installation", &install_id)? else {
                return Ok(None);
            };
            let expected_program = format!("object:{digest}");
            if record.body["format"] == "portable-command-v1"
                && record.body["engine"] == json!(input.engine)
                && record.body["program"] == expected_program
                && store::bytes(db, &digest).is_ok()
            {
                let already_installed = !store::written_by(db, &record, call)?;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "installation": record.reference.handle(),
                        "record": record.body,
                        "already_installed": already_installed,
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "geometry.install" => {
            let Some(record) = store::head(db, "installation", GEOMETRY_INSTALL_PACKAGE)? else {
                return Ok(None);
            };
            let expected_module = format!("object:{GEOMETRY_INSTALL_MODULE_SHA256}");
            if record.body["package"] == "openscad-wasm"
                && record.body["module"] == expected_module
                && store::bytes(db, GEOMETRY_INSTALL_MODULE_SHA256).is_ok()
            {
                let already_installed = !store::written_by(db, &record, call)?;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "installation": record.reference.handle(),
                        "already_installed": already_installed,
                        "record": record.body,
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "persona.assess" => {
            let found: Option<(String, i64)> = db
                .query_row(
                    "SELECT v.id, v.revision
                     FROM versions v
                     JOIN objects o ON o.digest = v.digest
                     WHERE v.kind = 'assessment'
                       AND v.invocation = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?2
                       AND json_extract(CAST(o.bytes AS TEXT), '$.source_operation') = ?3
                     ORDER BY v.revision DESC
                     LIMIT 1",
                    params![call, actor, op.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, rev)) = found {
                let record = store::exact(db, &format!("assessment:{id}@{rev}"))?;
                let completed = record.body["completed"] == true;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "assessment": record.reference.handle(),
                        "success": completed,
                        "result": blinded_assessment_preview(&record.body),
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "asset.import" => {
            let found: Option<(String, i64)> = db
                .query_row(
                    "SELECT v.id, v.revision
                     FROM versions v
                     JOIN objects o ON o.digest = v.digest
                     WHERE v.kind = 'asset'
                       AND v.invocation = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.origin_operation') = ?2
                     ORDER BY v.revision DESC
                     LIMIT 1",
                    params![call, op.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, rev)) = found {
                let record = store::exact(db, &format!("asset:{id}@{rev}"))?;
                let blob = record.body["blob"].as_str().unwrap_or_default().to_owned();
                let byte_len = store::bytes(db, &blob).map(|b| b.len()).unwrap_or(0);
                let mut result = json!({
                    "reference": record.reference.handle(),
                    "blob": blob,
                    "bytes": byte_len,
                    "reconciled_from_store": true,
                });
                if !blob.is_empty() {
                    if let Some(other) =
                        super::discovery::other_registrations(db, &blob, &record.reference.id)?
                    {
                        result["existing_content"] = other;
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: result,
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "web.fetch" | "web.search" | "web.browse" => {
            let mut browse_projection: Option<super::web_browse::Browse> = None;
            let cache_keys: Vec<String> = match op.tool.as_str() {
                "web.fetch" => serde_json::from_value::<super::web::Fetch>(op.input.clone())
                    .ok()
                    .and_then(|p| super::web::cache_key(&p))
                    .into_iter()
                    .collect(),
                "web.search" => {
                    serde_json::from_value::<super::web_search::Search>(op.input.clone())
                        .ok()
                        .and_then(|p| super::web_search::cache_key(&p))
                        .into_iter()
                        .collect()
                }
                "web.browse" => {
                    serde_json::from_value::<super::web_browse::Browse>(op.input.clone())
                        .ok()
                        .map(|mut p| {
                            p.fresh = false;
                            let keys = super::web_browse::lookup_cache_keys(&p);
                            browse_projection = Some(p);
                            keys
                        })
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            };
            if cache_keys.is_empty() {
                return Ok(None);
            }
            let inv_created: i64 = db
                .query_row(
                    "SELECT created FROM invocations WHERE id=?1",
                    [call],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let Some(entry) = store::get_web_cache_any(db, work, &op.tool, &cache_keys, 0)? else {
                return Ok(None);
            };
            let Ok(mut cached) = store::object::<Value>(db, &entry.receipt_digest) else {
                return Ok(None);
            };
            if !should_cache_web_receipt(&op.tool, &cached) {
                return Ok(None);
            }
            let min_ttl = now().saturating_sub(WEB_CACHE_TTL_SECONDS);
            if entry.actor == actor && entry.stored_at >= inv_created {
                if let Some(browse_input) = browse_projection.as_ref() {
                    if let Err(err) = super::web_browse::reproject_cached_receipt_for_browse(
                        db,
                        &mut cached,
                        browse_input,
                    ) {
                        if is_transient_sqlite_busy(&err) {
                            return Err(err);
                        }
                        emit_runner_jsonl(json!({
                            "event": "web_browse_reproject_error",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error_for_db(db, &err.to_string()),
                        }));
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: cached,
                    workspace_head: None,
                }));
            }
            if entry.stored_at >= min_ttl {
                stamp_cached_web_receipt(&mut cached, &entry, actor);
                if let Some(browse_input) = browse_projection.as_ref() {
                    if let Err(err) = super::web_browse::reproject_cached_receipt_for_browse(
                        db,
                        &mut cached,
                        browse_input,
                    ) {
                        if is_transient_sqlite_busy(&err) {
                            return Err(err);
                        }
                        emit_runner_jsonl(json!({
                            "event": "web_browse_reproject_error",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error_for_db(db, &err.to_string()),
                        }));
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: cached,
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "workspace.write" => {
            let Ok(input) = serde_json::from_value::<tools::WorkspaceWrite>(op.input.clone())
            else {
                return Ok(None);
            };
            let Some(directory) = resolve_outbox_workspace_dir(db, call) else {
                return Ok(None);
            };
            let Ok(norm_path) = super::workspace::normalize_relative_path(&input.path) else {
                return Ok(None);
            };
            let expected_pre_sha =
                super::workspace::normalize_expected_sha256(input.expected_sha256.as_deref());
            let expected_bytes = input.text.as_bytes();
            let expected_post_sha = crate::store::sha256_bytes(expected_bytes);
            match super::workspace::hash_file_streaming(&directory, &norm_path) {
                Ok((disk_sha, disk_len)) if disk_sha == expected_post_sha => {
                    store::put_bytes(db, "text/plain; charset=utf-8", expected_bytes)?;
                    let byte_len = usize::try_from(disk_len).unwrap_or(expected_bytes.len());
                    let value = json!({
                        "path": &norm_path,
                        "bytes": byte_len,
                        "sha256": disk_sha,
                        "object": format!("object:{disk_sha}"),
                        "created_or_updated": if expected_pre_sha.is_some() { "updated" } else { "created" },
                        "reconciled_from_disk": true,
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), Some((disk_sha, byte_len))));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Ok((disk_sha, disk_len))
                    if expected_pre_sha == Some(disk_sha.as_str()) =>
                {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "actual_sha256": disk_sha,
                        "actual_bytes": disk_len,
                        "error": "Interrupted before disk commit; destination file still matches pre-write SHA-256 (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Err(err)
                    if expected_pre_sha.is_none()
                        && !input.overwrite
                        && err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "error": "Interrupted before disk commit; destination file does not exist on disk (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                _ => Ok(None),
            }
        }
        "workspace.edit" => {
            let Ok(input) = serde_json::from_value::<tools::WorkspaceEdit>(op.input.clone()) else {
                return Ok(None);
            };
            let Some(directory) = resolve_outbox_workspace_dir(db, call) else {
                return Ok(None);
            };
            let Ok(norm_path) = super::workspace::normalize_relative_path(&input.path) else {
                return Ok(None);
            };
            let pre_sha = super::workspace::normalize_expected_sha256(
                input.expected_sha256.as_deref(),
            )
            .map(str::to_owned)
            .or_else(|| {
                store::get_workspace_file(db, &norm_path)
                    .ok()
                    .flatten()
                    .filter(|h| {
                        h.outbox_id.as_deref() == Some(effect) && !h.sha256.is_empty()
                    })
                    .map(|h| h.sha256)
            });
            let Some(pre_sha) = pre_sha else {
                return Ok(None);
            };
            let Ok(pre_bytes) = store::bytes(db, &pre_sha) else {
                return Ok(None);
            };
            let Ok(pre_text) = std::str::from_utf8(&pre_bytes) else {
                return Ok(None);
            };
            let Ok(expected_updated) = super::workspace::apply_exact_edit(
                pre_text,
                &input.old_text,
                &input.new_text,
                input.replace_all,
            ) else {
                return Ok(None);
            };
            let expected_bytes = expected_updated.as_bytes();
            let expected_post_sha = crate::store::sha256_bytes(expected_bytes);
            match super::workspace::hash_file_streaming(&directory, &norm_path) {
                Ok((disk_sha, disk_len)) if disk_sha == expected_post_sha => {
                    store::put_bytes(db, "text/plain; charset=utf-8", expected_bytes)?;
                    let byte_len = usize::try_from(disk_len).unwrap_or(expected_bytes.len());
                    let replacements = if input.replace_all {
                        pre_text.matches(&input.old_text).count()
                    } else {
                        1
                    };
                    let value = json!({
                        "path": &norm_path,
                        "replacements": replacements,
                        "bytes": byte_len,
                        "sha256": disk_sha,
                        "previous_sha256": pre_sha,
                        "object": format!("object:{disk_sha}"),
                        "reconciled_from_disk": true,
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), Some((disk_sha, byte_len))));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Ok((disk_sha, disk_len)) if disk_sha == pre_sha => {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "actual_sha256": disk_sha,
                        "actual_bytes": disk_len,
                        "error": "Interrupted before disk commit; destination file still matches pre-edit SHA-256 (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Reconcile any `state='dispatched'` outbox rows for the given filter:
/// before falling back to `'uncertain'`, inspect destination reality and retained
/// receipts (`command_run`, `installation`, `assessment`, `asset`, `web_cache`,
/// and disk SHA-256 for `workspace.write` / `workspace.edit`). Only when
/// destination state cannot be confirmed either way, transition `dispatched -> uncertain`
/// and emit `uncertain_effect` (never blindly replaying!).
fn reconcile_dispatched_outbox(
    db: &rusqlite::Connection,
    work_filter: Option<&str>,
    actor_filter: Option<&str>,
    pause_on_uncertain: bool,
) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT id,work,actor,invocation,operation FROM outbox
         WHERE state='dispatched'
           AND (?1 IS NULL OR work=?1)
           AND (?2 IS NULL OR actor=?2)",
    )?;
    let rows = statement
        .query_map(params![work_filter, actor_filter], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (effect, work, actor, call, op_digest) in rows {
        let op: Option<Operation> = store::object(db, &op_digest).ok();
        let reconciled = match op.as_ref() {
            Some(op) => reconcile_outbox_destination(db, &effect, &work, &actor, &call, op)?,
            None => None,
        };
        if let (Some(op), Some(reconciled)) = (op.as_ref(), reconciled) {
            let mut value = reconciled.value;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("lane_c_reconciled".into(), json!(true));
            }
            let digest = store::put(db, &value)?;
            if db.execute(
                "UPDATE outbox SET state='completed',result=?2 WHERE id=?1 AND state='dispatched'",
                params![effect, digest],
            )? == 1
            {
                if let Some((path, outbox_id, final_head)) = reconciled.workspace_head {
                    store::clear_workspace_file_outbox(
                        db,
                        &path,
                        &outbox_id,
                        final_head
                            .as_ref()
                            .map(|(sha, len)| (sha.as_str(), *len)),
                        now(),
                    )?;
                } else {
                    store::clear_outbox_claims_for(db, &effect)?;
                }
                let event_seq = store::event(
                    db,
                    &work,
                    &actor,
                    &actor,
                    "tool_result",
                    &json!({"operation":op.id,"tool":op.tool,"effect":effect,"result":format!("object:{digest}"),"context":"complete","lane_c_reconciled":true}),
                    Some(&call),
                )?;
                record_tool_result_provenance(
                    db,
                    &work,
                    &actor,
                    &op.tool,
                    &digest,
                    &value,
                    event_seq,
                )?;
                if op.tool == "command.local" {
                    if let Err(check_err) = super::commands::local::publish_receiving_check(
                        db,
                        &actor,
                        &call,
                        &effect,
                        &value,
                        &digest,
                    ) {
                        emit_runner_jsonl(json!({
                            "event": "receiving_check_publish_error",
                            "work": work,
                            "actor": actor,
                            "effect": effect,
                            "error": sanitize_user_facing_error_for_db(db, &check_err.to_string()),
                        }));
                    }
                }
                continue;
            }
        }
        db.execute(
            "UPDATE outbox SET state='uncertain' WHERE id=?1 AND state='dispatched'",
            [&effect],
        )?;
        store::clear_outbox_claims_for(db, &effect)?;
        let mut uncertain_body = json!({
            "effect": effect,
            "automatic_retry": false,
            "action": "Inspect the actual host state before deciding any new action",
        });
        if let Some(op) = op.as_ref() {
            uncertain_body["operation"] = json!(op.id);
            uncertain_body["tool"] = json!(op.tool);
        }
        store::event(
            db,
            &work,
            "runtime",
            &actor,
            "uncertain_effect",
            &uncertain_body,
            Some(&call),
        )?;
        if pause_on_uncertain {
            pause(
                db,
                &actor,
                "Interrupted host dispatch requires reconciliation; it is never replayed automatically",
                Some(&call),
            )?;
        }
    }
    Ok(())
}

pub(super) fn recover_orphans(store: &mut Store, _lock: &RunnerLock) -> Result<()> {
    recover(store, None, None)
}

fn recover(store: &mut Store,work:Option<&str>,actor:Option<&str>) -> Result<()> {
    let (interrupted, reconciled_workcells) = store.transaction(|db|{
        let mut interrupted = Vec::new();
        let mut statement=db.prepare("SELECT id,work,actor,state FROM invocations WHERE state IN ('prepared','dispatched','probe_prepared','probe_dispatched') AND (?1 IS NULL OR work=?1) AND (?2 IS NULL OR actor=?2)")?;
        let rows=statement.query_map(params![work,actor],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
        for (call,work,actor,state) in rows {
            let uncertain=state.ends_with("dispatched");
            db.execute("UPDATE invocations SET state=?2,updated=?3 WHERE id=?1",params![call,if uncertain{"uncertain"}else{"abandoned_preparation"},now()])?;
            store::event(db,&work,"runtime",&actor,"recovered_invocation",&json!({"invocation":call,"prior_state":state,"remote_result_unknown":uncertain,"automatic_retry":false}),Some(&call))?;
            if uncertain{pause(db,&actor,"Interrupted provider dispatch requires explicit review/resume; remote effects or charges may remain",Some(&call))?;}
            interrupted.push(call);
        }
        reconcile_dispatched_outbox(db, work, actor, true)?;
        let reconciled = super::workcell::reconcile_delegated_tasks_scoped(db, work, actor)?;
        Ok((interrupted, reconciled))
    })?;
    for call in interrupted {
        super::live::remove(&store.root, &call);
    }
    for tid in reconciled_workcells {
        super::live::remove_workcell(&store.root, &tid);
    }
    // A complete response can be adopted after a crash only against its exact
    // retained authority. It is never silently replayed against a fresh snapshot.
    let mut statement = store
        .db
        .prepare("SELECT id,work,actor,snapshot FROM invocations WHERE state='responded' AND (?1 IS NULL OR work=?1) AND (?2 IS NULL OR actor=?2)")?;
    let rows = statement
        .query_map(params![work, actor], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);
    for (call, inv_work, inv_actor, source) in rows {
        super::live::remove(&store.root, &call);
        if let Err(error) = retry_busy_store(store, |store| operations::adopt(store, &call)) {
            if is_transient_sqlite_busy(&error) {
                return Err(error);
            }
            if let Some(cause) = concurrent_refresh_cause(&error) {
                cancel_responded_invocation(store, &call)?;
                emit_runner_jsonl(json!({
                    "event": "decision_canceled_concurrent_conflict",
                    "work": inv_work,
                    "actor": inv_actor,
                    "invocation": call,
                    "cause": cause,
                    "reason": sanitize_user_facing_error(&error.to_string()),
                    "recovered_on_startup": true,
                }));
                notify_workspace_wakeup(&store.root);
                continue;
            }
            let snapshot: Snapshot = store::object(&store.db, &source)?;
            if crate::process_control::signal().is_some()
                || store::stopped(&store.db, &snapshot.work, &snapshot.actor)?.is_some()
                || snapshot_is_stale(&store.db, &snapshot)?
            {
                cancel_responded_invocation(store, &call)?;
                continue;
            }
            if let Some(outcome) = reject(store, &snapshot, &error.to_string())? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&store.root);
                }
                emit_rejection_jsonl(
                    &snapshot.work,
                    &snapshot.actor,
                    &snapshot.invocation,
                    &outcome,
                );
            }
        }
    }
    Ok(())
}

fn runtime_pause_blocked_by_existing_control(
    db: &rusqlite::Connection,
    scope: &str,
) -> Result<bool> {
    let Some(existing) = super::controls::current(db, scope)? else {
        return Ok(false);
    };
    let state = existing["state"].as_str();
    let origin_kind = existing["origin"]["kind"].as_str();
    // Human main-breaker cancel/pause always wins over a runtime pause: never
    // downgrade any "canceled" control or overwrite an operator (or unattributed
    // non-runtime) "paused" control with Origin::Runtime.
    Ok(matches!(state, Some("canceled"))
        || (matches!(state, Some("paused")) && origin_kind != Some("runtime")))
}

fn pause(db: &rusqlite::Connection, actor: &str, reason: &str, invocation: Option<&str>) -> Result<()> {
    let scope = format!("persona:{actor}");
    if runtime_pause_blocked_by_existing_control(db, &scope)? {
        return Ok(());
    }
    let reason = sanitize_user_facing_error_for_db(db, reason);
    super::controls::change(
        db,
        &scope,
        "paused",
        &reason,
        super::controls::Origin::Runtime,
        invocation,
    )?;
    Ok(())
}

pub async fn run(root: &Path, watch: bool) -> Result<Value> {
    run_selected(root,watch,None,None,None).await
}

pub async fn run_selected(root:&Path,watch:bool,work:Option<&str>,actor:Option<&str>,from_activity:Option<&str>)->Result<Value> {
    drive(root,watch,work,actor,from_activity,None,true).await
}

/// Keep receiving chosen wake events while a Studio window follows this activity.
/// Releasing the listener finishes work already admitted and releases the runner lock.
pub async fn follow_activity(root:&Path,work:&str,finish:&std::sync::atomic::AtomicBool)->Result<Value> {
    drive(root,true,None,None,Some(work),Some(finish),false).await
}

/// Schedule every eligible participation, including activities opened after the listener starts.
pub async fn follow_workspace(root:&Path,finish:&std::sync::atomic::AtomicBool)->Result<Value> {
    drive(root,true,None,None,None,Some(finish),false).await
}

fn data_version(db: &rusqlite::Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

static WORKSPACE_WAKEUPS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::Notify>>>,
> = std::sync::OnceLock::new();

struct WorkspaceWakeupGuard {
    key: PathBuf,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for WorkspaceWakeupGuard {
    fn drop(&mut self) {
        if let Some(map) = WORKSPACE_WAKEUPS.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&self.key) {
                if existing
                    .upgrade()
                    .is_none_or(|arc| Arc::ptr_eq(&arc, &self.notify))
                {
                    guard.remove(&self.key);
                }
            }
        }
    }
}

fn register_workspace_wakeup(
    canonical_root: PathBuf,
) -> (Arc<tokio::sync::Notify>, WorkspaceWakeupGuard) {
    let notify = Arc::new(tokio::sync::Notify::new());
    let map = WORKSPACE_WAKEUPS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, weak| weak.strong_count() > 0);
        guard.insert(canonical_root.clone(), Arc::downgrade(&notify));
    }
    let guard = WorkspaceWakeupGuard {
        key: canonical_root,
        notify: Arc::clone(&notify),
    };
    (notify, guard)
}

pub(crate) fn notify_workspace_wakeup(root: &Path) {
    let Some(map) = WORKSPACE_WAKEUPS.get() else {
        return;
    };
    let target = {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return;
        }
        guard.get(root).and_then(std::sync::Weak::upgrade)
    };
    let target = target.or_else(|| {
        let canon = canonical_state_root(root);
        if canon == root {
            return None;
        }
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&canon).and_then(std::sync::Weak::upgrade)
    });
    if let Some(notify) = target {
        notify.notify_one();
    }
}

fn direct_wire_admission_permits(mode: provider::AccessMode) -> Option<usize> {
    use crate::fabric::{PoolSurfaceKind, SurfaceSafetyEnvelope};
    match mode {
        provider::AccessMode::ChatgptOAuth => {
            // ToS human-scale cap for ChatGPT OAuth / Codex consumer plans.
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::ChatgptCodexResponses, None);
            Some((env.max_concurrent_inflight as usize).clamp(1, 2))
        }
        provider::AccessMode::PlatformApiKey => {
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::PlatformApi, None);
            Some((env.max_concurrent_inflight as usize).max(1))
        }
        provider::AccessMode::OpenRouterApiKey => {
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::OpenRouterApi, None);
            Some((env.max_concurrent_inflight as usize).max(1))
        }
        provider::AccessMode::AnthropicApiKey => {
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::AnthropicApiKey, None);
            Some((env.max_concurrent_inflight as usize).max(1))
        }
        provider::AccessMode::GeminiApiKey => {
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::GeminiApiCredits, None);
            Some((env.max_concurrent_inflight as usize).max(1))
        }
        provider::AccessMode::RemoteEndpoint => {
            let env = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::RemoteEndpoint, None);
            Some((env.max_concurrent_inflight as usize).max(1))
        }
        _ => None,
    }
}

fn surface_healthy_for_admission(
    safety_map: &std::collections::BTreeMap<
        crate::fabric::PoolSurfaceKind,
        crate::fabric::SurfaceSafetySnapshot,
    >,
    kind: crate::fabric::PoolSurfaceKind,
    now_unix: u64,
) -> bool {
    match safety_map.get(&kind) {
        Some(snap) => {
            !snap.explicitly_disabled
                && snap.circuit_breaker.is_none()
                && snap.health.is_routable_at(now_unix)
                && snap
                    .envelope
                    .max_requests_per_hour
                    .is_none_or(|lim| snap.used_last_hour < lim)
                && snap
                    .envelope
                    .max_requests_per_day
                    .is_none_or(|lim| snap.used_last_day < lim)
                && !snap
                    .effective_headroom_at(now_unix)
                    .is_some_and(|h| h <= 0.01)
        }
        None => true,
    }
}

type SlotActorList = Vec<(i32, Option<String>)>;
type DriveAdmissionBudget = (bool, usize, SlotActorList);

fn compute_drive_admission_budget_with_registry(
    db: &rusqlite::Connection,
    cfg_scan: &Config,
    registry: Option<&crate::fabric::FabricRegistry>,
    now_ms: u64,
) -> Result<DriveAdmissionBudget> {
    use crate::fabric::{PoolSurfaceKind, PrivacyTier};

    if cfg_scan.is_multi_surface() {
        let now_unix = now_ms / 1000;
        let effective_strict = effective_strict_zero_retention(cfg_scan, registry);
        let safety_map: std::collections::BTreeMap<
            PoolSurfaceKind,
            crate::fabric::SurfaceSafetySnapshot,
        > = registry
            .and_then(|reg| reg.list_surface_safety(now_ms).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.surface, s))
            .collect();

        let mut self_hosted_permits = 0usize;
        let mut subscription_permits = 0usize;
        let mut paid_api_permits = 0usize;
        let mut seen_local_eps = BTreeSet::<String>::new();
        let mut seen_colab_eps = BTreeSet::<String>::new();
        let mut seen_remote_eps = BTreeSet::<String>::new();
        let mut seen_surfaces = BTreeSet::<PoolSurfaceKind>::new();
        let mut counted_acp = false;

        let mut add_binding = |binding: &WorkspaceProviderBinding| {
            if effective_strict && !binding.is_confidential_safe() {
                return;
            }
            match binding {
                WorkspaceProviderBinding::LocalLlm(local) => {
                    let mut n = local.clone();
                    n.normalize();
                    let ep = crate::local_llm::normalize_loopback_endpoint_base(&n.endpoint_base)
                        .ok();
                    let key = ep.clone().unwrap_or_else(|| n.endpoint_base.clone());
                    if seen_local_eps.insert(key)
                        && surface_healthy_for_admission(
                            &safety_map,
                            PoolSurfaceKind::LocalLlm,
                            now_unix,
                        )
                    {
                        self_hosted_permits = self_hosted_permits
                            .saturating_add(desired_local_llm_permits(ep.as_deref()));
                    }
                }
                WorkspaceProviderBinding::ColabCli(colab) => {
                    let mut n = colab.clone();
                    n.normalize();
                    let key = crate::colab_cli::normalize_colab_endpoint_base(&n.endpoint_base)
                        .unwrap_or_else(|_| n.endpoint_base.clone());
                    if seen_colab_eps.insert(key)
                        && surface_healthy_for_admission(
                            &safety_map,
                            PoolSurfaceKind::ColabCu,
                            now_unix,
                        )
                    {
                        self_hosted_permits = self_hosted_permits
                            .saturating_add(desired_colab_cli_permits(Some(colab)));
                    }
                }
                WorkspaceProviderBinding::RemoteEndpoint(remote) => {
                    let key = crate::provider::capability_probe::normalize_remote_endpoint_base(
                        &remote.endpoint_base,
                    )
                    .unwrap_or_else(|_| remote.endpoint_base.clone());
                    if seen_remote_eps.insert(key)
                        && surface_healthy_for_admission(
                            &safety_map,
                            PoolSurfaceKind::RemoteEndpoint,
                            now_unix,
                        )
                    {
                        if let Some(p) =
                            direct_wire_admission_permits(provider::AccessMode::RemoteEndpoint)
                        {
                            self_hosted_permits = self_hosted_permits.saturating_add(p);
                        }
                    }
                }
                WorkspaceProviderBinding::AcpCli(_) => {
                    if !counted_acp {
                        counted_acp = true;
                        let raw_permits =
                            healthy_acp_cli_permits_raw(registry, &safety_map, now_ms);
                        if let Some(g) = ACP_CLI_DISPATCH_GATE.get() {
                            g.sync_permits(raw_permits.max(1));
                        }
                        subscription_permits = subscription_permits.saturating_add(raw_permits);
                    }
                }
                other => {
                    if let Some(kind) = binding_surface_kind(other) {
                        if seen_surfaces.insert(kind)
                            && surface_healthy_for_admission(&safety_map, kind, now_unix)
                        {
                            if let Some(p) = direct_wire_admission_permits(other.access_mode()) {
                                match other.privacy_tier() {
                                    PrivacyTier::SelfHostedPrivate => {
                                        self_hosted_permits =
                                            self_hosted_permits.saturating_add(p);
                                    }
                                    PrivacyTier::ConsumerPlan => {
                                        subscription_permits =
                                            subscription_permits.saturating_add(p);
                                    }
                                    PrivacyTier::PaidApiZeroRetention => {
                                        paid_api_permits = paid_api_permits.saturating_add(p);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        if let Some(local) = &cfg_scan.local_llm {
            add_binding(&WorkspaceProviderBinding::LocalLlm(local.clone()));
        }
        if let Some(colab) = &cfg_scan.colab_cli {
            add_binding(&WorkspaceProviderBinding::ColabCli(colab.clone()));
        }
        if let Some(acp) = &cfg_scan.acp_cli {
            add_binding(&WorkspaceProviderBinding::AcpCli(acp.clone()));
        }
        if let Some(remote) = &cfg_scan.remote_endpoint {
            add_binding(&WorkspaceProviderBinding::RemoteEndpoint(remote.clone()));
        }
        if let Some(route) = &cfg_scan.auth_route {
            add_binding(&WorkspaceProviderBinding::Codex(route.clone()));
        }
        if let Some(path) = &cfg_scan.platform_key_file {
            add_binding(&WorkspaceProviderBinding::PlatformKeyFile { path: path.clone() });
        }
        if let Some(path) = &cfg_scan.openrouter_key_file {
            add_binding(&WorkspaceProviderBinding::OpenRouterKeyFile { path: path.clone() });
        }
        if let Some(path) = &cfg_scan.anthropic_key_file {
            add_binding(&WorkspaceProviderBinding::AnthropicKeyFile { path: path.clone() });
        }
        if let Some(path) = &cfg_scan.gemini_key_file {
            add_binding(&WorkspaceProviderBinding::GeminiKeyFile { path: path.clone() });
        }
        for binding in cfg_scan.provider_bindings.values() {
            add_binding(binding);
        }
        if cfg_scan.elastic_pool_routing {
            if let Some(reg) = registry {
                for (_, binding) in super::connection::discover_elastic_bindings_from_fabric(
                    cfg_scan,
                    reg,
                    effective_strict,
                ) {
                    add_binding(&binding);
                }
            }
        }

        for rec in store::list(db, "persona")? {
            let Ok(p) = serde_json::from_value::<Persona>(rec.body) else {
                continue;
            };
            if p.lifecycle == "retired" {
                continue;
            }
            match p.provider.mode {
                provider::AccessMode::LocalLlm => {
                    let ep = p
                        .provider
                        .endpoint_url
                        .as_deref()
                        .and_then(|u| crate::local_llm::normalize_loopback_endpoint_base(u).ok());
                    let key = ep.clone().unwrap_or_else(|| "local_default".to_owned());
                    if seen_local_eps.insert(key)
                        && surface_healthy_for_admission(
                            &safety_map,
                            PoolSurfaceKind::LocalLlm,
                            now_unix,
                        )
                    {
                        self_hosted_permits = self_hosted_permits
                            .saturating_add(desired_local_llm_permits(ep.as_deref()));
                    }
                }
                provider::AccessMode::ColabCli => {
                    let key = p
                        .provider
                        .endpoint_url
                        .as_deref()
                        .and_then(|u| crate::colab_cli::normalize_colab_endpoint_base(u).ok())
                        .unwrap_or_else(|| "colab_default".to_owned());
                    if seen_colab_eps.insert(key)
                        && surface_healthy_for_admission(
                            &safety_map,
                            PoolSurfaceKind::ColabCu,
                            now_unix,
                        )
                    {
                        self_hosted_permits = self_hosted_permits
                            .saturating_add(desired_colab_cli_permits(None));
                    }
                }
                provider::AccessMode::Acp if !effective_strict => {
                    if !counted_acp {
                        counted_acp = true;
                        let raw_permits =
                            healthy_acp_cli_permits_raw(registry, &safety_map, now_ms);
                        if let Some(g) = ACP_CLI_DISPATCH_GATE.get() {
                            g.sync_permits(raw_permits.max(1));
                        }
                        subscription_permits = subscription_permits.saturating_add(raw_permits);
                    }
                }
                mode => {
                    if let Some(kind) = direct_wire_lease_surface(mode) {
                        if effective_strict && !kind.privacy_tier().is_confidential_safe() {
                            continue;
                        }
                        let not_seen = if kind == PoolSurfaceKind::RemoteEndpoint {
                            let key = p
                                .provider
                                .endpoint_url
                                .as_deref()
                                .and_then(|u| {
                                    crate::provider::capability_probe::normalize_remote_endpoint_base(
                                        u,
                                    )
                                    .ok()
                                })
                                .unwrap_or_else(|| "remote_default".to_owned());
                            seen_remote_eps.insert(key)
                        } else {
                            seen_surfaces.insert(kind)
                        };
                        if not_seen && surface_healthy_for_admission(&safety_map, kind, now_unix) {
                            if let Some(perm) = direct_wire_admission_permits(mode) {
                                match kind.privacy_tier() {
                                    PrivacyTier::SelfHostedPrivate => {
                                        self_hosted_permits =
                                            self_hosted_permits.saturating_add(perm);
                                    }
                                    PrivacyTier::ConsumerPlan => {
                                        subscription_permits =
                                            subscription_permits.saturating_add(perm);
                                    }
                                    PrivacyTier::PaidApiZeroRetention => {
                                        paid_api_permits = paid_api_permits.saturating_add(perm);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let total_permits = if effective_strict {
            self_hosted_permits.saturating_add(paid_api_permits)
        } else {
            self_hosted_permits
                .saturating_add(subscription_permits)
                .saturating_add(paid_api_permits)
        };
        return Ok((true, total_permits.max(1), Vec::new()));
    }

    if cfg_scan.colab_cli.is_some() {
        let permits = desired_colab_cli_permits(cfg_scan.colab_cli.as_ref());
        let free = COLAB_CLI_DISPATCH_GATE
            .get()
            .map(|g| {
                g.sync_permits(permits);
                g.semaphore.free_slot_actors()
            })
            .unwrap_or_default();
        return Ok((true, permits, free));
    }
    if cfg_scan.local_llm.is_some() {
        let ep = cfg_scan.local_llm.as_ref().and_then(|l| {
            let mut n = l.clone();
            n.normalize();
            crate::local_llm::normalize_loopback_endpoint_base(&n.endpoint_base).ok()
        });
        let permits = desired_local_llm_permits(ep.as_deref());
        let free = LOCAL_LLM_DISPATCH_GATE
            .get()
            .map(|g| {
                g.sync_permits(permits);
                g.semaphore.free_slot_actors()
            })
            .unwrap_or_default();
        return Ok((true, permits, free));
    }
    if cfg_scan.acp_cli.is_some() {
        let permits = desired_acp_cli_permits_dynamic();
        let free = ACP_CLI_DISPATCH_GATE
            .get()
            .map(|g| {
                g.sync_permits(permits);
                g.semaphore.free_slot_actors()
            })
            .unwrap_or_default();
        return Ok((true, permits, free));
    }
    if cfg_scan.auth_route.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::ChatgptOAuth).unwrap_or(2);
        return Ok((true, permits, Vec::new()));
    }
    if cfg_scan.platform_key_file.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::PlatformApiKey).unwrap_or(6);
        return Ok((true, permits, Vec::new()));
    }
    if cfg_scan.openrouter_key_file.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::OpenRouterApiKey).unwrap_or(4);
        return Ok((true, permits, Vec::new()));
    }
    if cfg_scan.anthropic_key_file.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::AnthropicApiKey).unwrap_or(4);
        return Ok((true, permits, Vec::new()));
    }
    if cfg_scan.gemini_key_file.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::GeminiApiKey).unwrap_or(6);
        return Ok((true, permits, Vec::new()));
    }
    if cfg_scan.remote_endpoint.is_some() {
        let permits =
            direct_wire_admission_permits(provider::AccessMode::RemoteEndpoint).unwrap_or(6);
        return Ok((true, permits, Vec::new()));
    }

    let first_mode = store::list(db, "persona")?
        .into_iter()
        .filter_map(|rec| serde_json::from_value::<Persona>(rec.body).ok())
        .find(|p| p.lifecycle != "retired")
        .map(|p| p.provider.mode);
    match first_mode {
        Some(provider::AccessMode::ColabCli) => {
            let permits = desired_colab_cli_permits(None);
            let free = COLAB_CLI_DISPATCH_GATE
                .get()
                .map(|g| {
                    g.sync_permits(permits);
                    g.semaphore.free_slot_actors()
                })
                .unwrap_or_default();
            Ok((true, permits, free))
        }
        Some(provider::AccessMode::LocalLlm) => {
            let permits = desired_local_llm_permits(None);
            let free = LOCAL_LLM_DISPATCH_GATE
                .get()
                .map(|g| {
                    g.sync_permits(permits);
                    g.semaphore.free_slot_actors()
                })
                .unwrap_or_default();
            Ok((true, permits, free))
        }
        Some(provider::AccessMode::Acp) => {
            let permits = desired_acp_cli_permits_dynamic();
            let free = ACP_CLI_DISPATCH_GATE
                .get()
                .map(|g| {
                    g.sync_permits(permits);
                    g.semaphore.free_slot_actors()
                })
                .unwrap_or_default();
            Ok((true, permits, free))
        }
        Some(mode) => match direct_wire_admission_permits(mode) {
            Some(permits) => Ok((true, permits, Vec::new())),
            None => Ok((false, usize::MAX, Vec::new())),
        },
        None => Ok((false, usize::MAX, Vec::new())),
    }
}

fn compute_drive_admission_budget(
    db: &rusqlite::Connection,
    cfg_scan: &Config,
) -> Result<DriveAdmissionBudget> {
    let now_ms = now_unix_ms();
    let registry = if cfg_scan.is_multi_surface() {
        crate::fabric::FabricRegistry::open_default().ok()
    } else {
        None
    };
    compute_drive_admission_budget_with_registry(db, cfg_scan, registry.as_ref(), now_ms)
}

struct BrowserWorkersShutdownGuard;

static ACTIVE_RUNNER_DRIVES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl BrowserWorkersShutdownGuard {
    fn enter() -> Self {
        ACTIVE_RUNNER_DRIVES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for BrowserWorkersShutdownGuard {
    fn drop(&mut self) {
        if ACTIVE_RUNNER_DRIVES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::web_browse::shutdown_browser_workers();
        }
    }
}

struct McpGatewayShutdownGuard {
    root: Option<PathBuf>,
}

impl McpGatewayShutdownGuard {
    /// Ensure a workspace MCP gateway is available for `root`.
    /// When `shutdown_on_drop` is true (standalone CLI `run` / `run_selected`) and this
    /// process did not already own an in-process gateway for `root` (e.g. Studio /
    /// `personas-desktop`), arm an RAII guard that shuts down any in-process gateway
    /// registered for `root` on exit so its port and `.agents/mcp_gateway.json` are
    /// cleaned up. If another process owns the gateway, `shutdown_workspace_mcp_gateway`
    /// is a safe no-op.
    fn acquire(root: &Path, shutdown_on_drop: bool) -> Self {
        let already_owned_in_process =
            super::mcp_gateway::active_workspace_mcp_url(root).is_some();
        let _ = super::mcp_gateway::ensure_workspace_mcp_gateway(root);
        let armed_root = if shutdown_on_drop && !already_owned_in_process {
            Some(root.to_path_buf())
        } else {
            None
        };
        Self { root: armed_root }
    }
}

impl Drop for McpGatewayShutdownGuard {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            super::mcp_gateway::shutdown_workspace_mcp_gateway(&root);
        }
    }
}

struct WorkcellShutdownGuard {
    root: Option<PathBuf>,
}

impl WorkcellShutdownGuard {
    fn arm(root: &Path) -> Self {
        Self {
            root: Some(root.to_path_buf()),
        }
    }

    fn disarm(&mut self) {
        self.root = None;
    }
}

impl Drop for WorkcellShutdownGuard {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let mut store = Store::open(&root).ok();
            let _ = super::workcell::shutdown_active_workcells(
                store.as_mut(),
                &root,
                "runner_drive_dropped",
            );
        }
    }
}

/// Maximum future `wake_at_unix` horizon that a non-watch (`!watch`) run will
/// wait out before exiting. Short timers (e.g. 15s-300s) execute cleanly;
/// long-horizon timers (e.g. 24h) exit cleanly with a `runner_deferred_timers` notice.
const NON_WATCH_MAX_TIMER_WAIT_SECS: i64 = 300;

fn min_timestamp(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

#[derive(Clone, Debug)]
struct EligibleWorkItem {
    actor: String,
    work: String,
    ready_for_decision: bool,
    has_pending_outbox: bool,
    urgency_tier: u8,
    completed_turns: u64,
    #[allow(dead_code)]
    accepted: bool,
    workcell_event: bool,
}

fn promote_dispatch_waiter(actor: &str, tier: u8) {
    if let Some(gate) = LOCAL_LLM_DISPATCH_GATE.get() {
        gate.semaphore.promote_actor(actor, tier);
    }
    if let Some(gate) = COLAB_CLI_DISPATCH_GATE.get() {
        gate.semaphore.promote_actor(actor, tier);
    }
    if let Some(gate) = ACP_CLI_DISPATCH_GATE.get() {
        gate.semaphore.promote_actor(actor, tier);
    }
}

struct DriveScanData {
    version: i64,
    next_finish_requested: bool,
    shutting_down: bool,
    draining: bool,
    scan_next_wake: Option<i64>,
    scan_retry_wake: Option<i64>,
    scan_short_timer_wake: Option<i64>,
    scan_deferred_timer_wake: Option<i64>,
    orphan_responded: Vec<(String, String, String, String, bool)>,
    eligible: Vec<EligibleWorkItem>,
    promotions: Vec<(String, u8)>,
    work_closures: std::collections::HashMap<String, Value>,
    slot_constrained: bool,
    desired_permits: usize,
    free_slot_actors: Vec<(i32, Option<String>)>,
}

enum DriveScanOutcome {
    NewTreeChildren(Vec<String>),
    Ready(Box<DriveScanData>),
}

const KV_COHORT_WAVE_TURNS: u64 = 2;

fn effective_wave_size(slot_constrained: bool, decision_eligible_count: usize, permits: usize) -> u64 {
    if slot_constrained && decision_eligible_count > permits {
        KV_COHORT_WAVE_TURNS
    } else {
        1
    }
}

fn sort_eligible_work_items(
    eligible: &mut [EligibleWorkItem],
    ready_since: &std::collections::HashMap<(String, String), u64>,
    free_slot_actors: &[(i32, Option<String>)],
    slot_constrained: bool,
    permits: usize,
) -> u64 {
    let decision_eligible_count = eligible.iter().filter(|i| i.ready_for_decision).count();
    let wave_size = effective_wave_size(slot_constrained, decision_eligible_count, permits);
    let mut min_ready_turn_by_work: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    for item in eligible.iter() {
        if !item.ready_for_decision || item.urgency_tier == DISPATCH_TIER_DIRECT_OPERATOR {
            continue;
        }
        min_ready_turn_by_work
            .entry(item.work.clone())
            .and_modify(|m| {
                if item.completed_turns < *m {
                    *m = item.completed_turns;
                }
            })
            .or_insert(item.completed_turns);
    }
    eligible.sort_by_key(|item| {
        let wave = item.completed_turns / wave_size;
        let effective_tier = if item.urgency_tier == DISPATCH_TIER_URGENT_OR_BROADCAST {
            let ahead_of_cohort = min_ready_turn_by_work
                .get(item.work.as_str())
                .is_some_and(|&min_t| {
                    wave > (min_t / wave_size)
                        || item.completed_turns >= min_t.saturating_add(wave_size)
                });
            if ahead_of_cohort {
                DISPATCH_TIER_READY
            } else {
                item.urgency_tier
            }
        } else {
            item.urgency_tier
        };
        let slot_affinity_hit = wave_size > 1
            && item.completed_turns % wave_size != 0
            && free_slot_actors
                .iter()
                .any(|(_, last)| last.as_deref() == Some(item.actor.as_str()));
        let slot_affinity_miss = u8::from(!slot_affinity_hit);
        let ready_since_order = ready_since
            .get(&(item.work.clone(), item.actor.clone()))
            .copied()
            .unwrap_or(u64::MAX);
        (
            effective_tier,
            wave,
            slot_affinity_miss,
            item.completed_turns,
            u8::from(!item.workcell_event),
            ready_since_order,
        )
    });
    wave_size
}

struct InFlightDecisionGuard {
    counter: Arc<std::sync::atomic::AtomicUsize>,
    root: PathBuf,
    released: bool,
}

impl InFlightDecisionGuard {
    fn new(counter: Arc<std::sync::atomic::AtomicUsize>, root: PathBuf) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self {
            counter,
            root,
            released: false,
        }
    }

    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.counter
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            notify_workspace_wakeup(&self.root);
        }
    }

    fn release_quiet(mut self) {
        if !self.released {
            self.released = true;
            self.counter
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

impl Drop for InFlightDecisionGuard {
    fn drop(&mut self) {
        self.release();
    }
}

async fn drive(
    root: &Path,
    watch: bool,
    work: Option<&str>,
    actor: Option<&str>,
    from_activity: Option<&str>,
    finish: Option<&std::sync::atomic::AtomicBool>,
    shutdown_mcp_gateway_on_exit: bool,
) -> Result<Value> {
    let mut store = AsyncStore::open(root).await?;
    let _lock = RunnerLock::acquire(&store.root)?;
    let _browser_workers_guard = BrowserWorkersShutdownGuard::enter();
    if from_activity.is_some() && (work.is_some() || actor.is_some()) {
        return Err(failure(
            "Choose an activity tree or an exact work/persona filter",
        ));
    }
    {
        let work_owned = work.map(str::to_owned);
        let from_owned = from_activity.map(str::to_owned);
        let actor_owned = actor.map(str::to_owned);
        store
            .run(move |s| -> Result<()> {
                if let Some(id) = work_owned.as_deref().or(from_owned.as_deref()) {
                    store::required(&s.db, "work", id)?;
                }
                if let Some(id) = actor_owned.as_deref() {
                    store::required(&s.db, "persona", id)?;
                }
                if let (Some(w), Some(a)) = (work_owned.as_deref(), actor_owned.as_deref()) {
                    store::required(&s.db, "participation", &format!("{w}/{a}"))?;
                }
                Ok(())
            })
            .await?;
    }
    let scope = super::live::RunScope::selected(work, actor, from_activity);
    // A failure to publish optional Studio observations cannot prevent work.
    let mut owner = super::live::SessionOwner::publish(&store.root, scope, watch)
        .inspect_err(|e| {
            emit_runner_jsonl(json!({
                "event": "runner_observation_publish_failed",
                "error": sanitize_user_facing_error(&e.to_string()),
            }));
        })
        .ok();
    {
        let recover_work = work.or(from_activity).map(str::to_owned);
        let recover_actor = actor.map(str::to_owned);
        store
            .retry_busy_write(move |s| {
                recover(s, recover_work.as_deref(), recover_actor.as_deref())
            })
            .await?;
    }
    let mut tree = from_activity.map(super::activity_tree::Tree::new);
    let root = store.root.clone();
    let _mcp_gateway_guard = McpGatewayShutdownGuard::acquire(&root, shutdown_mcp_gateway_on_exit);
    let mut workcell_shutdown_guard = WorkcellShutdownGuard::arm(&root);
    let (wakeup, _wakeup_guard) = register_workspace_wakeup(root.clone());
    let (finish_tx, finish_rx) = tokio::sync::watch::channel(false);
    let mut busy = std::collections::BTreeMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    let mut task_owners: std::collections::HashMap<tokio::task::Id, (String, String, Value)> =
        std::collections::HashMap::new();
    let mut ready_since: std::collections::HashMap<(String, String), u64> =
        std::collections::HashMap::new();
    let mut ready_since_seq = 0u64;
    let in_flight_decisions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut observed_signal = None;
    let mut finish_requested = false;
    let mut last_checkpoint = std::time::Instant::now();
    let mut last_data_version: Option<i64> = None;
    let mut last_scan_unix = now();
    let mut next_wake = None::<i64>;
    let mut pending_child_recoveries: Vec<String> = Vec::new();
    let mut pending_leftover_cleanups: std::collections::BTreeMap<(String, String), bool> =
        std::collections::BTreeMap::new();
    loop {
        let released_now =
            finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        if released_now || crate::process_control::signal().is_some() {
            let _ = finish_tx.send(true);
        }
        if let Some(signal) = crate::process_control::signal() {
            if observed_signal != Some(signal) {
                let signal_str = signal.to_owned();
                store
                    .retry_busy_tx(move |db| {
                        if !runtime_pause_blocked_by_existing_control(db, "global")? {
                            super::controls::change(
                                db,
                                "global",
                                "paused",
                                &signal_str,
                                super::controls::Origin::Runtime,
                                None,
                            )?;
                        }
                        Ok(())
                    })
                    .await?;
                invalidate_workspace_control_cache(&root);
                observed_signal = Some(signal);
                last_data_version = None;
            }
        }
        if !pending_leftover_cleanups.is_empty() {
            let ready_keys: Vec<((String, String), bool)> = pending_leftover_cleanups
                .iter()
                .filter(|((_, actor), _)| !busy.contains_key(actor))
                .map(|(k, &pause)| (k.clone(), pause))
                .collect();
            for ((cleanup_work, cleanup_actor), pause_on_uncertain) in ready_keys {
                match cleanup_worker_leftovers_async(
                    &mut store,
                    &root,
                    &cleanup_work,
                    &cleanup_actor,
                    pause_on_uncertain,
                )
                .await
                {
                    Ok(cleaned_calls) => {
                        pending_leftover_cleanups
                            .remove(&(cleanup_work.clone(), cleanup_actor.clone()));
                        last_data_version = None;
                        if !cleaned_calls.is_empty() {
                            emit_runner_jsonl(json!({
                                "event": "stale_invocation_cleaned",
                                "work": cleanup_work,
                                "actor": cleanup_actor,
                                "invocations": cleaned_calls,
                            }));
                        }
                    }
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        if !pending_child_recoveries.is_empty() {
            let mut busy_hit = false;
            while let Some(child) = pending_child_recoveries.first().cloned() {
                let child_owned = child.clone();
                match store
                    .retry_busy_write(move |s| recover(s, Some(&child_owned), None))
                    .await
                {
                    Ok(()) => {
                        pending_child_recoveries.remove(0);
                        last_data_version = None;
                    }
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        busy_hit = true;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            if busy_hit {
                continue;
            }
        }
        let scan_now = now();
        let clock_jumped_back = scan_now < last_scan_unix;
        let skip_scan = if !tasks.is_empty()
            && pending_leftover_cleanups.is_empty()
            && pending_child_recoveries.is_empty()
            && !released_now
            && !finish_requested
            && !clock_jumped_back
            && last_data_version.is_some()
            && next_wake.is_none_or(|t| scan_now < t)
        {
            match store.run(|s| data_version(&s.db)).await {
                Ok(cur_dv) if Some(cur_dv) == last_data_version => {
                    last_scan_unix = scan_now;
                    true
                }
                Ok(_) => false,
                Err(err) if is_transient_sqlite_busy(&err) => {
                    drop(err);
                    last_data_version = None;
                    tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                    continue;
                }
                Err(err) => return Err(err),
            }
        } else {
            false
        };
        let scan_data = if skip_scan {
            None
        } else {
            last_scan_unix = scan_now;
            let root_owned = root.clone();
            let session_owned = owner.as_ref().map(|o| o.id.clone());
            let work_filter = work.map(str::to_owned);
            let actor_filter = actor.map(str::to_owned);
            let busy_actors: std::collections::HashSet<String> = busy.keys().cloned().collect();
            let mut tree_in = tree.take();
            let (tree_back, scan_outcome) = store
                .run(move |s| -> Result<_> {
                    let outcome = s.snapshot(|db| -> Result<DriveScanOutcome> {
                        let controls = snapshot_workspace_controls(db)?;
                        update_workspace_control_cache(&root_owned, controls.clone());
                        let version = data_version(db)?;
                        if let Some(tree) = &mut tree_in {
                            let added = tree.refresh(db)?;
                            if !added.is_empty() {
                                return Ok(DriveScanOutcome::NewTreeChildren(added));
                            }
                        }
                        let next_finish_requested = finish_requested
                            || session_owned
                                .as_deref()
                                .is_some_and(|sid| controls.finish_sessions.contains(sid));
                        let shutting_down = released_now
                            || next_finish_requested
                            || crate::process_control::signal().is_some();
                        let draining = controls.admission_paused;
                        let retired_personas: std::collections::HashSet<String> = {
                            let mut stmt = db.prepare_cached(
                                "SELECT h.id FROM heads h
                                 JOIN objects o ON o.digest = h.digest
                                 WHERE h.kind = 'persona'
                                   AND json_valid(CAST(o.bytes AS TEXT))
                                   AND json_extract(CAST(o.bytes AS TEXT), '$.lifecycle') = 'retired'",
                            )?;
                            let mut set = std::collections::HashSet::new();
                            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                                set.insert(row?);
                            }
                            set
                        };
                        let pending_outbox: std::collections::HashMap<
                            String,
                            std::collections::HashMap<String, i64>,
                        > = {
                            let mut stmt = db.prepare_cached(
                                "SELECT actor, work, COUNT(*) FROM outbox WHERE state = 'pending' GROUP BY actor, work",
                            )?;
                            let mut map: std::collections::HashMap<
                                String,
                                std::collections::HashMap<String, i64>,
                            > = std::collections::HashMap::new();
                            for row in stmt.query_map([], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, i64>(2)?,
                                ))
                            })? {
                                let (a, w, cnt) = row?;
                                map.entry(w).or_default().insert(a, cnt);
                            }
                            map
                        };
                        let mut orphan_responded: Vec<(String, String, String, String, bool)> =
                            Vec::new();
                        if !shutting_down {
                            let mut q = db.prepare_cached(
                                "SELECT id, work, actor, snapshot FROM invocations
                                 WHERE state = 'responded'
                                 ORDER BY created, rowid",
                            )?;
                            let rows: Vec<(String, String, String, String)> = q
                                .query_map([], |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, String>(2)?,
                                        r.get::<_, String>(3)?,
                                    ))
                                })?
                                .collect::<std::result::Result<Vec<_>, _>>()?;
                            for (call_id, inv_work, inv_actor, snapshot_digest) in rows {
                                if work_filter.as_deref().is_some_and(|w| w != inv_work)
                                    || tree_in.as_ref().is_some_and(|t| !t.contains(&inv_work))
                                    || actor_filter.as_deref().is_some_and(|a| a != inv_actor)
                                    || retired_personas.contains(&inv_actor)
                                    || busy_actors.contains(&inv_actor)
                                    || controls.is_stopped(&inv_work, &inv_actor)
                                {
                                    continue;
                                }
                                let has_pending = pending_outbox
                                    .get(&inv_work)
                                    .and_then(|by_actor| by_actor.get(&inv_actor))
                                    .copied()
                                    .unwrap_or(0)
                                    > 0;
                                orphan_responded.push((
                                    call_id,
                                    inv_work,
                                    inv_actor,
                                    snapshot_digest,
                                    has_pending,
                                ));
                            }
                        }
                        // A narrow run leaves other activities' interrupted dispatches and
                        // retained responses intact. Those actors still have outstanding authority.
                        let occupied: std::collections::HashSet<String> = {
                            let mut q = db.prepare_cached(
                                "SELECT actor FROM invocations WHERE state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched') UNION SELECT actor FROM outbox WHERE state='dispatched'",
                            )?;
                            let mut actors = std::collections::HashSet::new();
                            for row in q.query_map([], |r| r.get::<_, String>(0))? {
                                actors.insert(row?);
                            }
                            actors
                        };
                        let actors_with_pending_assessment: std::collections::HashSet<String> = {
                            let mut q = db.prepare_cached(
                                "SELECT DISTINCT o.actor
                                 FROM outbox o
                                 JOIN objects obj ON obj.digest = o.operation
                                 WHERE o.state = 'pending'
                                   AND json_valid(CAST(obj.bytes AS TEXT))
                                   AND json_extract(CAST(obj.bytes AS TEXT), '$.tool') = 'persona.assess'",
                            )?;
                            let mut actors = std::collections::HashSet::new();
                            for row in q.query_map([], |r| r.get::<_, String>(0))? {
                                actors.insert(row?);
                            }
                            actors
                        };
                        let max_seq_by_work: std::collections::HashMap<String, i64> = {
                            let mut map = std::collections::HashMap::new();
                            if let Some(w) = work_filter.as_deref() {
                                let mut stmt = db.prepare_cached(
                                    "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work = ?1",
                                )?;
                                let max_seq: i64 = stmt.query_row([w], |r| r.get(0))?;
                                map.insert(w.to_owned(), max_seq);
                            } else {
                                let mut stmt = db.prepare_cached(
                                    "SELECT work, MAX(seq) FROM events GROUP BY work",
                                )?;
                                for row in stmt.query_map([], |r| {
                                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                                })? {
                                    let (w, seq) = row?;
                                    map.insert(w, seq);
                                }
                            }
                            map
                        };
                        let part_records =
                            match (work_filter.as_deref(), actor_filter.as_deref()) {
                                (Some(w), Some(a)) => {
                                    store::head(db, "participation", &format!("{w}/{a}"))?
                                        .into_iter()
                                        .collect::<Vec<_>>()
                                }
                                (Some(w), None) => store::in_work(db, "participation", w)?,
                                (None, _) => store::list(db, "participation")?,
                            };
                        let all_parts: Vec<Participation> = part_records
                            .into_iter()
                            .map(|record| -> Result<Participation> {
                                Ok(serde_json::from_value(record.body)?)
                            })
                            .collect::<Result<Vec<_>>>()?;
                        type RawEligibleEntry =
                            (String, String, bool, bool, i64, bool, u64, bool);
                        let mut raw_eligible: Vec<RawEligibleEntry> = Vec::new();
                        let mut busy_waiting_parts: Vec<(String, String, i64)> = Vec::new();
                        let mut min_cursor: Option<i64> = None;
                        let mut scan_next_wake = None::<i64>;
                        let mut scan_retry_wake = None::<i64>;
                        let mut scan_short_timer_wake = None::<i64>;
                        let mut scan_deferred_timer_wake = None::<i64>;
                        for part in all_parts {
                            if part.declined
                                || part.departure.is_some()
                                || part.closed_by_activity.is_some()
                                || retired_personas.contains(&part.persona)
                                || work_filter.as_deref().is_some_and(|w| w != part.work)
                                || tree_in.as_ref().is_some_and(|t| !t.contains(&part.work))
                                || actor_filter.as_deref().is_some_and(|a| a != part.persona)
                                || occupied.contains(&part.persona)
                                || controls.is_stopped(&part.work, &part.persona)
                            {
                                continue;
                            }
                            if busy_actors.contains(&part.persona) {
                                // Actor is spawned in Rust but not yet prepared/dispatched in SQLite:
                                // likely parked on a dispatch gate PrioritySemaphore. Track its cursor
                                // so any newly arrived operator event promotes its queued waiter immediately.
                                let max_work_seq =
                                    max_seq_by_work.get(&part.work).copied().unwrap_or(0);
                                if part.cursor < max_work_seq {
                                    min_cursor = Some(match min_cursor {
                                        Some(cur) => cur.min(part.cursor),
                                        None => part.cursor,
                                    });
                                    busy_waiting_parts.push((
                                        part.persona,
                                        part.work,
                                        part.cursor,
                                    ));
                                }
                                continue;
                            }
                            let pending: i64 = pending_outbox
                                .get(&part.work)
                                .and_then(|by_actor| by_actor.get(&part.persona))
                                .copied()
                                .unwrap_or(0);
                            let mut ready = !(draining
                                || (pending == 0
                                    && actors_with_pending_assessment.contains(&part.persona)))
                                && (part.pending_resume.is_some()
                                    || match &part.continuation {
                                        Continuation::Ready { .. } => true,
                                        Continuation::Stop { .. } => false,
                                        Continuation::Wait {
                                            wake_at_unix,
                                            on_peer_settled,
                                            on_peer_publication,
                                            ..
                                        } => {
                                            let wake_at_unix = *wake_at_unix;
                                            let now_ts = now();
                                            let timer_due =
                                                wake_at_unix.is_some_and(|t| t <= now_ts);
                                            let mut arrived = if timer_due {
                                                true
                                            } else {
                                                let max_work_seq = max_seq_by_work
                                                    .get(&part.work)
                                                    .copied()
                                                    .unwrap_or(0);
                                                let can_fast_skip = part.cursor >= max_work_seq
                                                    && on_peer_settled.is_empty()
                                                    && on_peer_publication.is_empty()
                                                    && part.peer_request_cursors.is_empty();
                                                if can_fast_skip {
                                                    false
                                                } else {
                                                    store::waiting_arrival(db, &part)?
                                                }
                                            };
                                            let mut next_wait_timer =
                                                wake_at_unix.filter(|t| *t > now_ts);
                                            if !arrived {
                                                let dev_wake =
                                                    development_due_wake(db, &part, now_ts)?;
                                                if dev_wake.due_now {
                                                    arrived = true;
                                                } else if let Some(dev_t) =
                                                    dev_wake.next_at_unix.filter(|t| *t > now_ts)
                                                {
                                                    next_wait_timer =
                                                        min_timestamp(next_wait_timer, Some(dev_t));
                                                }
                                            }
                                            if !arrived {
                                                if let Some(t) = next_wait_timer {
                                                    scan_next_wake =
                                                        min_timestamp(scan_next_wake, Some(t));
                                                    if t.saturating_sub(now_ts)
                                                        <= NON_WATCH_MAX_TIMER_WAIT_SECS
                                                    {
                                                        scan_short_timer_wake = min_timestamp(
                                                            scan_short_timer_wake,
                                                            Some(t),
                                                        );
                                                    } else {
                                                        scan_deferred_timer_wake = min_timestamp(
                                                            scan_deferred_timer_wake,
                                                            Some(t),
                                                        );
                                                    }
                                                }
                                            }
                                            arrived
                                        }
                                    });
                            if ready {
                                if let Some(recovery) = recovery::pending_for_work(
                                    db,
                                    Some(&part.work),
                                    &part.persona,
                                )? {
                                    let not_before = recovery["not_before_unix"]
                                        .as_i64()
                                        .ok_or_else(|| {
                                            failure("invalid retained inference recovery time")
                                        })?;
                                    if now() < not_before {
                                        ready = false;
                                        scan_next_wake =
                                            min_timestamp(scan_next_wake, Some(not_before));
                                        scan_retry_wake =
                                            min_timestamp(scan_retry_wake, Some(not_before));
                                    }
                                }
                            }
                            if ready {
                                if let Some(not_before) =
                                    recovery::pending_rejection(db, &part.work, &part.persona)?
                                {
                                    ready = false;
                                    scan_next_wake =
                                        min_timestamp(scan_next_wake, Some(not_before));
                                    scan_retry_wake =
                                        min_timestamp(scan_retry_wake, Some(not_before));
                                }
                            }
                            if !shutting_down && (pending > 0 || ready) {
                                // Earlier accepted effects can take time and deliver new events.
                                // Recheck continuation and admission after they settle.
                                // Only explicit pending_resume promotes to Tier 1; ordinary woken
                                // Continuation::Wait (peer messages/timers) competes fairly at Tier 2.
                                let has_pending_resume = ready && part.pending_resume.is_some();
                                let max_work_seq =
                                    max_seq_by_work.get(&part.work).copied().unwrap_or(0);
                                if part.cursor < max_work_seq {
                                    min_cursor = Some(match min_cursor {
                                        Some(cur) => cur.min(part.cursor),
                                        None => part.cursor,
                                    });
                                }
                                raw_eligible.push((
                                    part.persona,
                                    part.work,
                                    pending == 0 && ready,
                                    pending > 0,
                                    part.cursor,
                                    has_pending_resume,
                                    part.turn,
                                    part.accepted,
                                ));
                            }
                        }
                        let mut max_direct_op_seq: std::collections::HashMap<
                            (String, String),
                            i64,
                        > = std::collections::HashMap::new();
                        let mut max_broadcast_op_seq: std::collections::HashMap<String, i64> =
                            std::collections::HashMap::new();
                        let mut max_workcell_direct_seq: std::collections::HashMap<
                            (String, String),
                            i64,
                        > = std::collections::HashMap::new();
                        let mut max_workcell_broadcast_seq: std::collections::HashMap<String, i64> =
                            std::collections::HashMap::new();
                        if let Some(min_c) = min_cursor {
                            if let Some(w) = work_filter.as_deref() {
                                let mut stmt = db.prepare_cached(
                                    "SELECT kind, target, seq FROM events
                                     WHERE work = ?1
                                       AND kind IN ('user_message','explicit_resume','human_request_progress','requirements_amended','user_acceptance','activity_reopened','human_role_changed','delegated_consultation','delegated_task_completed')
                                       AND seq > ?2
                                       AND +invocation IS NULL",
                                )?;
                                let mut rows = stmt.query(params![w, min_c])?;
                                while let Some(row) = rows.next()? {
                                    let kind: String = row.get(0)?;
                                    let target: String = row.get(1)?;
                                    let seq: i64 = row.get(2)?;
                                    if matches!(
                                        kind.as_str(),
                                        "delegated_consultation" | "delegated_task_completed"
                                    ) {
                                        if target == "*" {
                                            let entry = max_workcell_broadcast_seq
                                                .entry(w.to_owned())
                                                .or_insert(seq);
                                            if seq > *entry {
                                                *entry = seq;
                                            }
                                        } else {
                                            let entry = max_workcell_direct_seq
                                                .entry((w.to_owned(), target))
                                                .or_insert(seq);
                                            if seq > *entry {
                                                *entry = seq;
                                            }
                                        }
                                    } else if target == "*" {
                                        let entry =
                                            max_broadcast_op_seq.entry(w.to_owned()).or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    } else {
                                        let entry = max_direct_op_seq
                                            .entry((w.to_owned(), target))
                                            .or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    }
                                }
                            } else {
                                let mut stmt = db.prepare_cached(
                                    "SELECT work, kind, target, seq FROM events
                                     WHERE invocation IS NULL
                                       AND kind IN ('user_message','explicit_resume','human_request_progress','requirements_amended','user_acceptance','activity_reopened','human_role_changed','delegated_consultation','delegated_task_completed')
                                       AND seq > ?1",
                                )?;
                                let mut rows = stmt.query([min_c])?;
                                while let Some(row) = rows.next()? {
                                    let ev_work: String = row.get(0)?;
                                    let kind: String = row.get(1)?;
                                    let target: String = row.get(2)?;
                                    let seq: i64 = row.get(3)?;
                                    if matches!(
                                        kind.as_str(),
                                        "delegated_consultation" | "delegated_task_completed"
                                    ) {
                                        if target == "*" {
                                            let entry = max_workcell_broadcast_seq
                                                .entry(ev_work)
                                                .or_insert(seq);
                                            if seq > *entry {
                                                *entry = seq;
                                            }
                                        } else {
                                            let entry = max_workcell_direct_seq
                                                .entry((ev_work, target))
                                                .or_insert(seq);
                                            if seq > *entry {
                                                *entry = seq;
                                            }
                                        }
                                    } else if target == "*" {
                                        let entry =
                                            max_broadcast_op_seq.entry(ev_work).or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    } else {
                                        let entry = max_direct_op_seq
                                            .entry((ev_work, target))
                                            .or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    }
                                }
                            }
                        }
                        let mut promotions: Vec<(String, u8)> = Vec::new();
                        for (actor, work, cursor) in busy_waiting_parts {
                            let has_direct_op = !max_direct_op_seq.is_empty()
                                && max_direct_op_seq
                                    .get(&(work.clone(), actor.clone()))
                                    .is_some_and(|&s| s > cursor);
                            if has_direct_op {
                                promotions.push((actor, DISPATCH_TIER_DIRECT_OPERATOR));
                            } else if max_broadcast_op_seq
                                .get(&work)
                                .is_some_and(|&s| s > cursor)
                            {
                                promotions.push((actor, DISPATCH_TIER_URGENT_OR_BROADCAST));
                            }
                        }
                        let eligible: Vec<EligibleWorkItem> = raw_eligible
                            .into_iter()
                            .map(
                                |(
                                    actor,
                                    work,
                                    ready_for_decision,
                                    has_pending_outbox,
                                    cursor,
                                    has_pending_resume,
                                    completed_turns,
                                    accepted,
                                )| {
                                    let has_direct_op = !max_direct_op_seq.is_empty()
                                        && max_direct_op_seq
                                            .get(&(work.clone(), actor.clone()))
                                            .is_some_and(|&s| s > cursor);
                                    let has_broadcast_op = max_broadcast_op_seq
                                        .get(&work)
                                        .is_some_and(|&s| s > cursor);
                                    let workcell_event = max_workcell_direct_seq
                                        .get(&(work.clone(), actor.clone()))
                                        .is_some_and(|&s| s > cursor)
                                        || max_workcell_broadcast_seq
                                            .get(&work)
                                            .is_some_and(|&s| s > cursor);
                                    let urgency_tier = if has_direct_op {
                                        DISPATCH_TIER_DIRECT_OPERATOR
                                    } else if has_pending_resume || has_broadcast_op {
                                        DISPATCH_TIER_URGENT_OR_BROADCAST
                                    } else {
                                        DISPATCH_TIER_READY
                                    };
                                    EligibleWorkItem {
                                        actor,
                                        work,
                                        ready_for_decision,
                                        has_pending_outbox,
                                        urgency_tier,
                                        completed_turns,
                                        accepted,
                                        workcell_event,
                                    }
                                },
                            )
                            .collect();
                        let (slot_constrained, desired_permits, free_slot_actors) = match store::head(
                            db,
                            "config",
                            "runtime",
                        )?
                        .and_then(|rec| serde_json::from_value::<Config>(rec.body).ok())
                        {
                            Some(cfg_scan) => compute_drive_admission_budget(db, &cfg_scan)?,
                            None => (false, usize::MAX, Vec::new()),
                        };
                        let mut work_closures = std::collections::HashMap::<String, Value>::new();
                        for (_, work_id, _, _, _) in &orphan_responded {
                            if !work_closures.contains_key(work_id) {
                                let closure = store::head(db, "work", work_id)?
                                    .map(|w| w.body["last_dissolution"].clone())
                                    .unwrap_or(Value::Null);
                                work_closures.insert(work_id.clone(), closure);
                            }
                        }
                        for item in &eligible {
                            if !work_closures.contains_key(&item.work) {
                                let closure = store::required(db, "work", &item.work)?.body
                                    ["last_dissolution"]
                                    .clone();
                                work_closures.insert(item.work.clone(), closure);
                            }
                        }
                        Ok(DriveScanOutcome::Ready(Box::new(DriveScanData {
                            version,
                            next_finish_requested,
                            shutting_down,
                            draining,
                            scan_next_wake,
                            scan_retry_wake,
                            scan_short_timer_wake,
                            scan_deferred_timer_wake,
                            orphan_responded,
                            eligible,
                            promotions,
                            work_closures,
                            slot_constrained,
                            desired_permits,
                            free_slot_actors,
                        })))
                    });
                    Ok((tree_in, outcome))
                })
                .await?;
            tree = tree_back;
            match scan_outcome {
                Ok(DriveScanOutcome::NewTreeChildren(added)) => {
                    pending_child_recoveries.extend(added);
                    last_data_version = None;
                    continue;
                }
                Ok(DriveScanOutcome::Ready(data)) => Some(*data),
                Err(err) if is_transient_sqlite_busy(&err) => {
                    drop(err);
                    last_data_version = None;
                    tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                    continue;
                }
                Err(err) => return Err(err),
            }
        };
        if let Some(scan) = scan_data {
            let version = scan.version;
            finish_requested = scan.next_finish_requested;
            let finish_now =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            let shutting_down =
                scan.shutting_down || finish_now || crate::process_control::signal().is_some();
            if shutting_down {
                let _ = finish_tx.send(true);
            }
            let draining = scan.draining;
            next_wake = scan.scan_next_wake;
            let scan_retry_wake = scan.scan_retry_wake;
            let scan_short_timer_wake = scan.scan_short_timer_wake;
            let scan_deferred_timer_wake = scan.scan_deferred_timer_wake;
            let work_closures = scan.work_closures;
            for (actor, tier) in scan.promotions {
                promote_dispatch_waiter(&actor, tier);
            }
            let mut eligible = scan.eligible;
            let active_decision_keys: std::collections::HashSet<(String, String)> = eligible
                .iter()
                .filter(|item| item.ready_for_decision)
                .map(|item| (item.work.clone(), item.actor.clone()))
                .collect();
            ready_since.retain(|k, _| active_decision_keys.contains(k));
            for item in &eligible {
                if item.ready_for_decision {
                    ready_since
                        .entry((item.work.clone(), item.actor.clone()))
                        .or_insert_with(|| {
                            ready_since_seq = ready_since_seq.saturating_add(1);
                            ready_since_seq
                        });
                }
            }
            let wave_size = sort_eligible_work_items(
                &mut eligible,
                &ready_since,
                &scan.free_slot_actors,
                scan.slot_constrained,
                scan.desired_permits,
            );
            let mut outbox_only_items: Vec<EligibleWorkItem> = Vec::new();
            let mut decision_items: Vec<EligibleWorkItem> = Vec::new();
            for item in eligible {
                if !item.ready_for_decision && item.has_pending_outbox {
                    outbox_only_items.push(item);
                } else if item.ready_for_decision {
                    decision_items.push(item);
                }
            }
            if !shutting_down {
                for (call_id, task_work, task_actor, snapshot_digest, has_pending) in
                    scan.orphan_responded
                {
                    if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                        let _ = finish_tx.send(true);
                        break;
                    }
                    if busy.contains_key(&task_actor) {
                        continue;
                    }
                    let prior_closure = work_closures
                        .get(&task_work)
                        .cloned()
                        .unwrap_or(Value::Null);
                    busy.insert(task_actor.clone(), task_work.clone());
                    let owner_entry = (
                        task_actor.clone(),
                        task_work.clone(),
                        prior_closure.clone(),
                    );
                    let root = root.clone();
                    let handle = tasks.spawn(async move {
                        let result = async {
                            let mut worker_store = AsyncStore::open(&root).await?;
                            let queued_external = adopt_orphaned_responded(
                                &mut worker_store,
                                &task_work,
                                &task_actor,
                                &call_id,
                                &snapshot_digest,
                            )
                            .await?;
                            if has_pending || queued_external {
                                effects_with_store(&mut worker_store, &task_actor, &task_work)
                                    .await?;
                            }
                            Ok::<(), super::Error>(())
                        }
                        .await;
                        (
                            task_actor,
                            task_work,
                            prior_closure,
                            result,
                            None::<InFlightDecisionGuard>,
                        )
                    });
                    task_owners.insert(handle.id(), owner_entry);
                }
                // Always spawn outbox-only items immediately without consuming an LLM decision slot.
                for EligibleWorkItem {
                    actor: task_actor,
                    work: task_work,
                    ..
                } in outbox_only_items
                {
                    if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                        let _ = finish_tx.send(true);
                        break;
                    }
                    if busy.contains_key(&task_actor) {
                        continue;
                    }
                    let prior_closure = work_closures
                        .get(&task_work)
                        .cloned()
                        .unwrap_or(Value::Null);
                    busy.insert(task_actor.clone(), task_work.clone());
                    let owner_entry = (
                        task_actor.clone(),
                        task_work.clone(),
                        prior_closure.clone(),
                    );
                    let root = root.clone();
                    let handle = tasks.spawn(async move {
                        let result = async {
                            let mut worker_store = AsyncStore::open(&root).await?;
                            effects_with_store(&mut worker_store, &task_actor, &task_work).await?;
                            Ok::<(), super::Error>(())
                        }
                        .await;
                        (
                            task_actor,
                            task_work,
                            prior_closure,
                            result,
                            None::<InFlightDecisionGuard>,
                        )
                    });
                    task_owners.insert(handle.id(), owner_entry);
                }
                let session = owner.as_ref().map(|o| o.id.as_str());
                for EligibleWorkItem {
                    actor: task_actor,
                    work: task_work,
                    has_pending_outbox: has_pending,
                    urgency_tier,
                    completed_turns,
                    ..
                } in decision_items
                {
                    if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                        let _ = finish_tx.send(true);
                        break;
                    }
                    if busy.contains_key(&task_actor) {
                        continue;
                    }
                    if scan.slot_constrained
                        && in_flight_decisions.load(std::sync::atomic::Ordering::Acquire)
                            >= scan.desired_permits
                    {
                        break;
                    }
                    ready_since.remove(&(task_work.clone(), task_actor.clone()));
                    let prior_closure = work_closures
                        .get(&task_work)
                        .cloned()
                        .unwrap_or(Value::Null);
                    busy.insert(task_actor.clone(), task_work.clone());
                    let owner_entry = (
                        task_actor.clone(),
                        task_work.clone(),
                        prior_closure.clone(),
                    );
                    let root = root.clone();
                    let session = session.map(str::to_owned);
                    let task_shutdown_rx = finish_rx.clone();
                    let item_wave = completed_turns / wave_size;
                    let mut decision_guard = Some(InFlightDecisionGuard::new(
                        Arc::clone(&in_flight_decisions),
                        root.clone(),
                    ));
                    let handle = tasks.spawn(async move {
                        let result = async {
                            let mut worker_store = AsyncStore::open(&root).await?;
                            let queued_external = decision(
                                &mut worker_store,
                                &task_work,
                                &task_actor,
                                session.as_deref(),
                                Some(task_shutdown_rx),
                                urgency_tier,
                                item_wave,
                                completed_turns,
                            )
                            .await?;
                            if has_pending || queued_external {
                                // Free LLM decision admission immediately before running external
                                // effects so drive() dispatches the next fairest/slot-affine actor.
                                if let Some(mut g) = decision_guard.take() {
                                    g.release();
                                }
                                effects_with_store(&mut worker_store, &task_actor, &task_work)
                                    .await?;
                            }
                            Ok::<(), super::Error>(())
                        }
                        .await;
                        (task_actor, task_work, prior_closure, result, decision_guard)
                    });
                    task_owners.insert(handle.id(), owner_entry);
                }
            }
            if let Some(owner) = &mut owner {
                owner.update_workers_async(&busy).await;
            }
            let finish_now =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            let shutting_down = shutting_down || finish_now;
            if finish_now {
                let _ = finish_tx.send(true);
            }
            last_data_version = Some(version);
            let active_workcells = super::workcell::has_active_in_process_workcells(&root);
            let non_watch_wait_wake = min_timestamp(scan_retry_wake, scan_short_timer_wake);
            if tasks.is_empty()
                && pending_leftover_cleanups.is_empty()
                && !draining
                && !shutting_down
                && !finish_now
                && !watch
                && !active_workcells
                && non_watch_wait_wake.is_none()
            {
                match store.run(|s| data_version(&s.db)).await {
                    Ok(current_version) if current_version != version => {
                        last_data_version = None;
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            if tasks.is_empty()
                && pending_leftover_cleanups.is_empty()
                && ((draining && !watch)
                    || (!watch && non_watch_wait_wake.is_none() && !active_workcells)
                    || shutting_down)
            {
                if !watch && !shutting_down && !draining {
                    if let Some(earliest) = scan_deferred_timer_wake {
                        let remaining_seconds = earliest.saturating_sub(now()).max(0);
                        emit_runner_jsonl(json!({
                            "event": "runner_deferred_timers",
                            "earliest_wake_at_unix": earliest,
                            "remaining_seconds": remaining_seconds,
                            "non_watch_max_timer_wait_seconds": NON_WATCH_MAX_TIMER_WAIT_SECS,
                        }));
                    }
                }
                break;
            }
            // In a quiet workspace, wait for a commit or the earliest actual timer
            // without repeatedly decoding every participation, outcome and request.
            if tasks.is_empty() {
                if !pending_leftover_cleanups.is_empty() {
                    last_data_version = None;
                    continue;
                }
                if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                    let _ = store
                        .run(|s| {
                            let _ = s.checkpoint_passive();
                            Ok(())
                        })
                        .await;
                    last_checkpoint = std::time::Instant::now();
                }
                let mut prev_poll_unix = now();
                loop {
                    match store.run(|s| data_version(&s.db)).await {
                        Ok(current_version) if current_version != version => break,
                        Ok(_) => {}
                        Err(err) if is_transient_sqlite_busy(&err) => {
                            drop(err);
                            tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                            break;
                        }
                        Err(err) => return Err(err),
                    }
                    let poll_now = now();
                    if poll_now < prev_poll_unix
                        || next_wake.is_some_and(|t| poll_now >= t)
                        || (active_workcells
                            && !super::workcell::has_active_in_process_workcells(&root))
                        || finish
                            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || crate::process_control::signal().is_some()
                    {
                        break;
                    }
                    prev_poll_unix = poll_now;
                    if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                        let _ = store
                            .run(|s| {
                                let _ = s.checkpoint_passive();
                                Ok(())
                            })
                            .await;
                        last_checkpoint = std::time::Instant::now();
                    }
                    tokio::select! {
                        _ = wakeup.notified() => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                    }
                }
                last_data_version = None;
                continue;
            }
        }
        tokio::select! {
            biased;
            Some(joined)=tasks.join_next_with_id(),if !tasks.is_empty()=>{
                last_data_version = None;
                let failed: Option<(String, String, Value, String, bool)> = match joined {
                    Ok((id, (actor, work, prior_closure, result, decision_guard))) => {
                        task_owners.remove(&id);
                        busy.remove(&actor);
                        if let Some(guard) = decision_guard {
                            guard.release_quiet();
                        }
                        match result {
                            Ok(()) => None,
                            Err(e) => {
                                let is_busy = is_transient_sqlite_busy(&e);
                                Some((actor, work, prior_closure, e.to_string(), is_busy))
                            }
                        }
                    }
                    Err(join_err) => {
                        let id = join_err.id();
                        task_owners.remove(&id).map(|(actor, work, prior_closure)| {
                            busy.remove(&actor);
                            (
                                actor,
                                work,
                                prior_closure,
                                format!("worker task panicked or aborted: {join_err}"),
                                false,
                            )
                        })
                    }
                };
                if let Some((actor, work, prior_closure, raw_error_msg, is_busy)) = failed {
                    if is_busy {
                        // Never auto-pause a persona on transient SQLite lock contention;
                        // clean non-responded leftovers without pausing and retry on the next scan.
                        match cleanup_worker_leftovers_async(&mut store, &root, &work, &actor, false).await {
                            Ok(cleaned_calls) => {
                                if !cleaned_calls.is_empty() {
                                    emit_runner_jsonl(json!({
                                        "event": "stale_invocation_cleaned",
                                        "work": work,
                                        "actor": actor,
                                        "invocations": cleaned_calls,
                                    }));
                                }
                            }
                            Err(err) if is_transient_sqlite_busy(&err) => {
                                drop(err);
                                pending_leftover_cleanups
                                    .entry((work.clone(), actor.clone()))
                                    .or_insert(false);
                            }
                            Err(err) => return Err(err),
                        }
                        emit_runner_jsonl(json!({
                            "event": "worker_transient_sqlite_busy",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error(&raw_error_msg),
                        }));
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        continue;
                    }
                    let error_msg = {
                        let raw = raw_error_msg.clone();
                        store
                            .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
                            .await?
                    };
                    let work_tx = work.clone();
                    let actor_tx = actor.clone();
                    let prior_closure_tx = prior_closure.clone();
                    let error_msg_tx = error_msg.clone();
                    let (event, cleaned_calls): (Option<&'static str>, Vec<String>) = store
                        .retry_busy_tx(move |db| {
                            let activity = store::required(db, "work", &work_tx)?;
                            let ended = activity.body["phase"] == "dissolved"
                                || activity.body["last_dissolution"] != prior_closure_tx;
                            let externally_stopped = crate::process_control::signal().is_some()
                                || store::stopped(db, &work_tx, &actor_tx)?.is_some();
                            let cleaned_calls = cleanup_worker_invocations_tx(
                                db,
                                &work_tx,
                                &actor_tx,
                                !ended && externally_stopped,
                            )?;
                            reconcile_dispatched_outbox(
                                db,
                                Some(&work_tx),
                                Some(&actor_tx),
                                !ended && externally_stopped,
                            )?;
                            if ended {
                                store::event(
                                    db,
                                    &work_tx,
                                    "runtime",
                                    &actor_tx,
                                    "activity_execution_ended",
                                    &json!({"error":error_msg_tx,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                                    None,
                                )?;
                                return Ok((Some("activity_execution_ended"), cleaned_calls));
                            }
                            if externally_stopped {
                                return Ok((None, cleaned_calls));
                            }
                            pause(db, &actor_tx, &error_msg_tx, None)?;
                            store::event(
                                db,
                                &work_tx,
                                "runtime",
                                &actor_tx,
                                "runner_failure",
                                &json!({"error":error_msg_tx,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                                None,
                            )?;
                            Ok((Some("runner_failure"), cleaned_calls))
                        })
                        .await?;
                    remove_live_progress_batch_async(&root, cleaned_calls).await;
                    if let Some(event) = event {
                        if event == "runner_failure" {
                            invalidate_workspace_control_cache(&root);
                        }
                        emit_runner_jsonl(json!({
                            "event": if event == "runner_failure" { "persona_paused" } else { event },
                            "work": work,
                            "actor": actor,
                            "reason": error_msg,
                        }));
                    }
                }
            },
            _ = wakeup.notified() => {
                last_data_version = None;
            },
            _=tokio::time::sleep(std::time::Duration::from_millis(200))=>{},
        }
    }
    workcell_shutdown_guard.disarm();
    let shutdown_reason = if let Some(sig) = observed_signal.or_else(crate::process_control::signal)
    {
        format!("signal:{sig}")
    } else if finish_requested
        || finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    {
        "finish_requested".to_owned()
    } else {
        "runner_exit".to_owned()
    };
    let root_for_shutdown = root.clone();
    let reason_for_shutdown = shutdown_reason.clone();
    let shutdown_count = store
        .retry_busy_write(move |s| {
            Ok(super::workcell::shutdown_active_workcells(
                Some(s),
                &root_for_shutdown,
                &reason_for_shutdown,
            ))
        })
        .await
        .unwrap_or_else(|_| {
            super::workcell::shutdown_active_workcells(None, &root, &shutdown_reason)
        });
    if shutdown_count > 0 {
        emit_runner_jsonl(json!({
            "event": "workcells_shutdown_on_exit",
            "count": shutdown_count,
            "reason": shutdown_reason,
        }));
    }
    store
        .run(|s| {
            let _ = s.checkpoint_truncate();
            s.status()
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diag_with_resets(
        resets_at_unix: Option<u64>,
        resets_in_seconds: Option<u64>,
    ) -> provider::HttpErrorDiagnostic {
        provider::HttpErrorDiagnostic {
            body_bytes_observed: 64,
            body_sha256: "0".repeat(64),
            body_complete: true,
            json_observed: true,
            error_type: Some("insufficient_quota"),
            error_code: Some("insufficient_quota"),
            unsupported_parameter: None,
            message: Some("The usage limit has been reached".to_owned()),
            message_redacted: false,
            resets_at_unix,
            resets_in_seconds,
            retry_after_ms: None,
            retry_delay_secs: None,
        }
    }

    #[test]
    fn clock_skewed_past_resets_at_falls_back_to_resets_in_seconds() {
        let now_u64 = 1_766_670_000u64;

        // Clock-skewed past resets_at_unix must NOT shadow a valid resets_in_seconds.
        let past_with_duration = diag_with_resets(Some(now_u64 - 300), Some(3_600));
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&past_with_duration), None, None, now_u64),
            Some(now_u64 + 3_600)
        );

        // Equal-to-now resets_at_unix also falls back to resets_in_seconds.
        let equal_with_duration = diag_with_resets(Some(now_u64), Some(900));
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&equal_with_duration), None, None, now_u64),
            Some(now_u64 + 900)
        );

        // Future resets_at_unix takes precedence over resets_in_seconds.
        let future_with_duration = diag_with_resets(Some(now_u64 + 7_200), Some(3_600));
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&future_with_duration), None, None, now_u64),
            Some(now_u64 + 7_200)
        );

        // Clock-skewed past resets_at_unix without resets_in_seconds falls back to rate_limit headers.
        let past_only = diag_with_resets(Some(now_u64 - 60), None);
        let rate_limit = provider::RateLimitDiagnostic {
            retry_after_seconds: Some(120),
            ..provider::RateLimitDiagnostic::default()
        };
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&past_only), None, Some(&rate_limit), now_u64),
            Some(now_u64 + 120)
        );

        // Clock-skewed past resets_at_unix with zero resets_in_seconds returns None.
        let past_zero = diag_with_resets(Some(now_u64 - 60), Some(0));
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&past_zero), None, None, now_u64),
            None
        );
    }

    #[test]
    fn wave_fairness_and_slot_affinity_10_personas_on_2_slots_across_44_turns() {
        const PERSONAS: usize = 10;
        const SLOTS: usize = 2;
        const TOTAL_TURNS: usize = 44;

        let work = "w1".to_owned();
        let mut turns = vec![0u64; PERSONAS];
        let mut ready_since: std::collections::HashMap<(String, String), u64> =
            std::collections::HashMap::new();
        let mut seq = 0u64;
        for i in 0..PERSONAS {
            seq += 1;
            ready_since.insert((work.clone(), format!("p{i}")), seq);
        }

        // Simulate 2 VRAM slots tracking last_actor and 1-turn-at-a-time completions.
        let mut slot_last_actor: [Option<String>; SLOTS] = [None, None];
        let mut slot_busy: [Option<usize>; SLOTS] = [None, None];
        let mut mid_wave_slot_hits = 0usize;
        let mut mid_wave_total = 0usize;
        let mut completed = 0usize;
        let mut next_finish_slot = 0usize;

        while completed < TOTAL_TURNS {
            // Fill any currently free slots using the production fair-wave comparator.
            while let Some(free_slot_idx) = slot_busy.iter().position(Option::is_none) {
                if completed + slot_busy.iter().filter(|s| s.is_some()).count() >= TOTAL_TURNS {
                    break;
                }
                let mut eligible: Vec<EligibleWorkItem> = (0..PERSONAS)
                    .filter(|i| !slot_busy.contains(&Some(*i)))
                    .map(|i| {
                        let actor = format!("p{i}");
                        // Inject realistic woken waits (Tier 2), workcell events on p0/p1,
                        // and even a broadcast Tier 1 event on p0 when it is ahead so the
                        // test proves Tier-1 clamping prevents starvation!
                        let urgency_tier = if i == 0 && turns[i] >= 2 {
                            DISPATCH_TIER_URGENT_OR_BROADCAST
                        } else {
                            DISPATCH_TIER_READY
                        };
                        EligibleWorkItem {
                            actor,
                            work: work.clone(),
                            ready_for_decision: true,
                            has_pending_outbox: false,
                            urgency_tier,
                            completed_turns: turns[i],
                            accepted: turns[i] >= 2,
                            workcell_event: i < 2,
                        }
                    })
                    .collect();

                let free_slot_actors: Vec<(i32, Option<String>)> = slot_busy
                    .iter()
                    .enumerate()
                    .filter(|&(_, occ)| occ.is_none())
                    .map(|(idx, _)| (idx as i32, slot_last_actor[idx].clone()))
                    .collect();

                let wave_size = sort_eligible_work_items(
                    &mut eligible,
                    &ready_since,
                    &free_slot_actors,
                    true,
                    SLOTS,
                );
                assert_eq!(wave_size, KV_COHORT_WAVE_TURNS);

                let chosen = &eligible[0];
                let idx: usize = chosen.actor[1..].parse().unwrap();
                ready_since.remove(&(work.clone(), chosen.actor.clone()));

                // Assign preferred matching free slot if available, else the first free slot.
                let assigned_slot = free_slot_actors
                    .iter()
                    .find(|(_, last)| last.as_deref() == Some(chosen.actor.as_str()))
                    .map(|(s, _)| *s as usize)
                    .unwrap_or(free_slot_idx);

                if !turns[idx].is_multiple_of(KV_COHORT_WAVE_TURNS) {
                    mid_wave_total += 1;
                    if slot_last_actor[assigned_slot].as_deref() == Some(chosen.actor.as_str()) {
                        mid_wave_slot_hits += 1;
                    }
                }
                slot_busy[assigned_slot] = Some(idx);
            }

            // Complete one in-flight slot (alternating slots to simulate 2 concurrent workers).
            let finish_slot = if slot_busy[next_finish_slot].is_some() {
                next_finish_slot
            } else {
                slot_busy.iter().position(Option::is_some).unwrap()
            };
            next_finish_slot = (finish_slot + 1) % SLOTS;

            let actor_idx = slot_busy[finish_slot].take().unwrap();
            turns[actor_idx] += 1;
            completed += 1;
            let actor_name = format!("p{actor_idx}");
            slot_last_actor[finish_slot] = Some(actor_name.clone());
            seq += 1;
            ready_since.insert((work.clone(), actor_name), seq);

            let min_t = *turns.iter().min().unwrap();
            let max_t = *turns.iter().max().unwrap();
            assert!(
                max_t - min_t <= 2,
                "turn skew exceeded 2 at turn {completed}: min={min_t}, max={max_t}, turns={turns:?}"
            );
            if completed == 20 {
                assert!(
                    turns.iter().all(|&t| t == 2),
                    "all 10 personas must finish Wave 0 (turn 2) by turn 20: {turns:?}"
                );
            }
            if completed == 40 {
                assert!(
                    turns.iter().all(|&t| t == 4),
                    "all 10 personas must finish Wave 1 (turn 4) by turn 40: {turns:?}"
                );
            }
        }

        assert_eq!(turns.iter().sum::<u64>(), TOTAL_TURNS as u64);
        assert_eq!(
            mid_wave_slot_hits, mid_wave_total,
            "every Turn 2 of a 2-turn KV wave must reuse its warm VRAM slot"
        );
        assert!(mid_wave_total >= 20);
    }

    #[tokio::test]
    async fn priority_semaphore_slot_affinity_and_resize() {
        let sem = Arc::new(PrioritySemaphore::new(2));

        let p0 = sem.acquire_fair(DISPATCH_TIER_READY, 0, 0, Some("p0")).await;
        let p1 = sem.acquire_fair(DISPATCH_TIER_READY, 0, 0, Some("p1")).await;
        assert_eq!(p0.slot_id(), 0);
        assert_eq!(p1.slot_id(), 1);
        assert!(sem.free_slot_actors().is_empty());

        // Dropping p0 returns slot 0 and records slot_last_actor[0] = Some("p0").
        drop(p0);
        assert_eq!(sem.free_slot_actors(), vec![(0, Some("p0".to_owned()))]);

        // Re-acquiring for p0 immediately reuses slot 0.
        let p0_turn2 = sem.acquire_fair(DISPATCH_TIER_READY, 0, 1, Some("p0")).await;
        assert_eq!(p0_turn2.slot_id(), 0);

        // Queue three waiters on saturated 2-slot semaphore:
        // - p2: wave 1, turn 2
        // - p3: wave 0, turn 0
        // - p0: wave 0, turn 1 (matches slot 0 when p0_turn2 drops!)
        let s_p2 = Arc::clone(&sem);
        let h_p2 = tokio::spawn(async move {
            let g = s_p2
                .acquire_fair(DISPATCH_TIER_READY, 1, 2, Some("p2"))
                .await;
            g.slot_id()
        });
        let s_p3 = Arc::clone(&sem);
        let h_p3 = tokio::spawn(async move {
            let g = s_p3
                .acquire_fair(DISPATCH_TIER_READY, 0, 0, Some("p3"))
                .await;
            g.slot_id()
        });
        let (p0_tx, p0_rx) = tokio::sync::oneshot::channel();
        let release_p0 = Arc::new(tokio::sync::Notify::new());
        let release_p0_task = Arc::clone(&release_p0);
        let s_p0 = Arc::clone(&sem);
        let h_p0 = tokio::spawn(async move {
            let g = s_p0
                .acquire_fair(DISPATCH_TIER_READY, 0, 1, Some("p0"))
                .await;
            let slot = g.slot_id();
            let _ = p0_tx.send(slot);
            release_p0_task.notified().await;
            slot
        });
        let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sem.waiter_count() < 3 {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "timed out waiting for 3 semaphore waiters to register (observed {})",
                sem.waiter_count()
            );
            tokio::task::yield_now().await;
        }

        // Release slot 0 (whose last_actor is p0): wave 0 + slot affinity selects p0 first!
        drop(p0_turn2);
        let got_p0 = p0_rx.await.unwrap();
        assert_eq!(got_p0, 0);

        // Dynamic resize up to 3 exposes slot 2 while slots 0 and 1 are held,
        // waking remaining wave 0 waiter (p3) into slot 2, then p2 after p3 finishes.
        sem.resize(3);
        let got_p3 = h_p3.await.unwrap();
        assert_eq!(got_p3, 2);
        let got_p2 = h_p2.await.unwrap();
        assert_eq!(got_p2, 2);
        release_p0.notify_one();
        let _ = h_p0.await.unwrap();
        drop(p1);

        // Dynamic resize down to 1 leaves only slot 0 free.
        sem.resize(1);
        let free_after_shrink = sem.free_slot_actors();
        assert_eq!(free_after_shrink.len(), 1);
        assert_eq!(free_after_shrink[0].0, 0);
    }

    #[test]
    fn reject_tx_emits_peer_paused_event_on_auto_pause() {
        let dir = std::env::temp_dir().join(format!(
            "ai-personas-peer-paused-test-{}-{}",
            std::process::id(),
            now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::create(&dir, |db| {
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "test need".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;
            let persona = Persona {
                id: "p1".into(),
                label: "P1".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "pending".into(),
                provider: provider::DirectSettings::acp("opencode", "default"),
            };
            store::write(db, "persona", "p1", 0, &persona, None)?;
            let part = Participation {
                persona: "p1".into(),
                work: "w1".into(),
                accepted: true,
                declined: false,
                departure: None,
                closed_by_activity: None,
                continuation: Continuation::Ready {
                    purpose: "test".into(),
                },
                peer_request_cursors: Default::default(),
                peer_publication_bases: Default::default(),
                pending_resume: None,
                cursor: 0,
                turn: 0,
                context: Vec::new(),
                tools: Vec::new(),
                last_judgment: None,
                last_evaluation: None,
                appraisal_use: None,
            };
            store::write(db, "participation", "w1/p1", 0, &part, None)?;
            Ok(())
        })
        .expect("create temp store");

        let mut last_outcome = None;
        for idx in 0..MAX_SAME_REASON_REJECTION_STREAK {
            let call_id = format!("call-rej-{idx}");
            let snap: Snapshot = serde_json::from_value(json!({
                "contract_object": "0".repeat(64),
                "invocation": call_id,
                "persona_revision": 1,
                "participation_revision": 1,
                "work": "w1",
                "actor": "p1",
                "epoch": 0,
                "model": null,
                "cursor": 0,
                "data": {},
                "supplied_references": [],
                "tool_names": [],
                "image_blobs": []
            }))
            .expect("valid snapshot");
            let outcome = store
                .transaction(|db| {
                    let snap_digest = store::put(db, &snap)?;
                    let resp_digest = store::put(db, &json!({"bad": true}))?;
                    db.execute(
                        "INSERT INTO invocations VALUES(?1,'w1','p1','responded',?2,?3,NULL,?4,?4)",
                        params![&snap.invocation, snap_digest, resp_digest, now()],
                    )?;
                    reject_tx(db, &snap, "schema validation failed on decision body")
                })
                .expect("reject_tx succeeds")
                .expect("outcome returned");
            last_outcome = Some(outcome);
        }

        let final_outcome = last_outcome.unwrap();
        assert!(final_outcome.auto_paused);
        assert!(final_outcome.pause_applied);

        let (target, invocation, body_bytes): (String, Option<String>, Vec<u8>) = store
            .db
            .query_row(
                "SELECT e.target, e.invocation, o.bytes
                 FROM events e JOIN objects o ON o.digest = e.digest
                 WHERE e.work = 'w1' AND e.actor = 'runtime' AND e.kind = 'peer_paused'
                 ORDER BY e.seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("peer_paused event must be emitted");
        assert_eq!(target, "*");
        assert!(invocation.is_none(), "peer_paused must have invocation = None");
        let body: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
        assert_eq!(body["persona"], "p1");
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|r| r.contains("Auto-paused")),
            "unexpected peer_paused reason: {body}"
        );
        assert!(store::is_room_coordination_kind("peer_paused"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_validate_route_exclusivity_and_route_acp_roundtrip() {
        let cfg = Config {
            working_directory: PathBuf::from("/tmp/workspace"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: Some(WorkspaceAcpConfig {
                agent: Some("opencode".to_owned()),
                model: Some("default".to_owned()),
            }),
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        assert!(cfg.validate_route_exclusivity().is_ok());

        let serialized = serde_json::to_value(&cfg).expect("serialize Config");
        let roundtripped: Config = serde_json::from_value(serialized).expect("deserialize Config");
        assert_eq!(roundtripped.acp_cli, cfg.acp_cli);
        assert!(roundtripped.validate_route_exclusivity().is_ok());

        match crate::neural::connection::route_from_config(&roundtripped) {
            Some(crate::neural::connection::Route::Acp { agent, model }) => {
                assert_eq!(agent.as_deref(), Some("opencode"));
                assert_eq!(model.as_deref(), Some("default"));
            }
            other => panic!("expected Route::Acp, got {other:?}"),
        }

        let mut conflicting = roundtripped;
        conflicting.platform_key_file = Some(PathBuf::from("/tmp/openai.key"));
        assert!(
            conflicting.validate_route_exclusivity().is_err(),
            "acp_cli + platform_key_file must violate route exclusivity"
        );
    }

    #[test]
    fn config_multi_surface_bindings_and_confidential_fence() {
        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "local".to_owned(),
            WorkspaceProviderBinding::LocalLlm(crate::local_llm::WorkspaceLocalLlmConfig {
                endpoint_base: "http://127.0.0.1:18080/v1".to_owned(),
                hf_repo: None,
                hf_file: None,
            }),
        );
        bindings.insert(
            "openai".to_owned(),
            WorkspaceProviderBinding::PlatformKeyFile {
                path: PathBuf::from("/tmp/openai.key"),
            },
        );
        bindings.insert(
            "acp_auto".to_owned(),
            WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
                agent: Some("auto".to_owned()),
                model: Some("default".to_owned()),
            }),
        );

        let mut cfg = Config {
            working_directory: PathBuf::from("/tmp/workspace"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };
        assert!(cfg.validate_route_exclusivity().is_ok());

        let serialized = serde_json::to_value(&cfg).expect("serialize multi-surface Config");
        let roundtripped: Config =
            serde_json::from_value(serialized).expect("deserialize multi-surface Config");
        assert!(roundtripped.elastic_pool_routing);
        assert_eq!(roundtripped.provider_bindings, cfg.provider_bindings);

        // Confidential workspace MUST forbid ConsumerPlan (AcpCli / Codex) bindings.
        cfg.confidential_workspace = true;
        assert!(cfg.validate_route_exclusivity().is_err());

        // Removing AcpCli leaves SelfHostedPrivate + PaidApiZeroRetention -> valid!
        cfg.provider_bindings.remove("acp_auto");
        assert!(cfg.validate_route_exclusivity().is_ok());

        // Adding Codex under confidential_workspace MUST also be rejected.
        cfg.provider_bindings.insert(
            "codex".to_owned(),
            WorkspaceProviderBinding::Codex(AuthRoute {
                codex_executable: PathBuf::from("/usr/bin/codex"),
                host_home: PathBuf::from("/tmp/home"),
                codex_home: PathBuf::from("/tmp/home/.codex"),
            }),
        );
        assert!(cfg.validate_route_exclusivity().is_err());
    }

    #[test]
    fn quota_reset_honors_retry_after_ms_and_retry_delay_secs_and_live_obs() {
        let now_u64 = 1_766_670_000u64;

        let mut d_delay = diag_with_resets(None, None);
        d_delay.retry_delay_secs = Some(45);
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&d_delay), None, None, now_u64),
            Some(now_u64 + 45)
        );

        let mut d_ms = diag_with_resets(None, None);
        d_ms.retry_after_ms = Some(2_500);
        assert_eq!(
            extract_quota_reset_unix_from_parts(Some(&d_ms), None, None, now_u64),
            Some(now_u64 + 3)
        );

        let rl_ms = provider::RateLimitDiagnostic {
            retry_after_ms: Some("1201".to_owned()),
            ..provider::RateLimitDiagnostic::default()
        };
        assert_eq!(
            extract_quota_reset_unix_from_parts(None, None, Some(&rl_ms), now_u64),
            Some(now_u64 + 2)
        );

        let rl_rich = provider::RateLimitDiagnostic {
            limit_input_tokens: Some("100000".to_owned()),
            remaining_input_tokens: Some("25000".to_owned()),
            limit_output_tokens: Some("20000".to_owned()),
            remaining_output_tokens: Some("10000".to_owned()),
            used_percent_primary: Some(85.0),
            reset_primary_secs: Some(300),
            server_clock_skew_secs: Some(-4),
            ..provider::RateLimitDiagnostic::default()
        };
        let obs = build_live_quota_observation(
            Some(200),
            Some(&rl_rich),
            None,
            None,
            420,
            false,
            None,
            now_u64,
        );
        // Primary used 85% => 0.15 headroom (smaller than 0.25 input & 0.50 output).
        assert!((obs.headroom.unwrap() - 0.15).abs() < 1e-6);
        assert_eq!(obs.reset_at_unix, Some(now_u64 + 300));
        assert_eq!(obs.server_clock_skew_secs, Some(-4));
        assert_eq!(obs.latency_ms, Some(420.0));
    }

    fn test_acp_provider_attempt_error(
        http_status: Option<u16>,
        progress: Value,
    ) -> provider::ProviderError {
        let audit = provider::RequestAudit {
            invocation_id: "inv-acp-test".to_owned(),
            prompt_sha256: "0".repeat(64),
            prompt_bytes: 128,
            reusable_prefix_bytes: None,
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            prompt_cache_key: None,
            preferred_slot_id: None,
            input_history: None,
            schema_sha256: "1".repeat(64),
            schema_bytes: 64,
            instructions_sha256: "2".repeat(64),
            request_sha256: "3".repeat(64),
            request_bytes: 256,
            configuration_sha256: "4".repeat(64),
            transport_profile: provider::AccessMode::Acp.profile().to_owned(),
            max_output_tokens: None,
            temperature: None,
            presence_penalty: None,
            wire_reasoning_effort: None,
            enable_thinking: None,
            server_reasoning_budget: None,
            account_sha256: None,
            image_inputs: Vec::new(),
        };
        let receipt = provider::AttemptReceipt {
            audit,
            intake_expires_at_unix: None,
            intake_prelaunch_checked_at_unix: None,
            dispatch_may_have_begun: false,
            http_status,
            http_diagnostic: None,
            rate_limit: None,
            network_diagnostic: None,
            stream_bytes_observed: 0,
            stream_eof: false,
            event_count: 0,
            response_completed: false,
            reported_terminal_status: None,
            stream_diagnostic: None,
            stream_error_diagnostic: None,
            stream_progress: Some(progress),
            response_id: None,
            response_id_sha256: None,
            private_output_items: None,
            web_search: None,
            reported_effort: None,
            previous_reported_effort: None,
            requested_model: Some("default".to_owned()),
            reported_model: None,
            usage: provider::Usage::default(),
            elapsed_ms: 50,
            remote_stop_confirmed: false,
            remote_effects_and_charges_may_remain: false,
            colab_runtime: None,
            observed_id_slot: None,
        };
        provider::ProviderError::Attempt {
            failure: provider::Failure::HttpStatus,
            receipt: Box::new(receipt),
        }
    }

    #[test]
    fn local_acp_concurrency_pacing_429_does_not_emit_quota_exhausted_friction() {
        use super::super::homeostasis::FrictionKind;

        let pacing_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
                    { "agent": "opencode", "status": "launch_spacing_wait", "wait_ms": 1500 }
                ]
            }),
        );
        assert_eq!(provider_failure_friction_kind(&pacing_err), None);

        let degraded_overflow_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
                    { "agent": "opencode", "status": "skipped_degraded_overflow" }
                ]
            }),
        );
        assert_eq!(provider_failure_friction_kind(&degraded_overflow_err), None);

        let timeout_busy_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
                    { "agent": "opencode", "status": "timeout", "detail": "ACP prompt timed out" }
                ]
            }),
        );
        assert_eq!(
            provider_failure_friction_kind(&timeout_busy_err),
            Some(FrictionKind::TransportError)
        );

        let cooldown_denied_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "attempts": [
                    {
                        "agent": "gemini_cli",
                        "status": "lease_denied",
                        "detail": "surface 'gemini_cli' in cooldown until 1766700600: rate_limited"
                    }
                ]
            }),
        );
        assert_eq!(
            provider_failure_friction_kind(&cooldown_denied_err),
            Some(FrictionKind::QuotaExhausted)
        );

        let real_429_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }
                ]
            }),
        );
        assert_eq!(
            provider_failure_friction_kind(&real_429_err),
            Some(FrictionKind::QuotaExhausted)
        );
    }

    fn test_api_key_direct_settings(
        mode: provider::AccessMode,
        model: &str,
        key_env: &str,
        account_env: &str,
    ) -> provider::DirectSettings {
        provider::DirectSettings {
            mode,
            model: model.to_owned(),
            effort: "default".to_owned(),
            max_output_tokens: (mode == provider::AccessMode::AnthropicApiKey).then_some(8192),
            endpoint_url: None,
            custom_headers: Default::default(),
            acp_agent: None,
            credentials: provider::CredentialReference::ApiKey {
                key_env: provider::SecretReference {
                    env: key_env.to_owned(),
                },
                account_env: provider::SecretReference {
                    env: account_env.to_owned(),
                },
            },
            evidence: provider::CapabilityEvidence {
                mode,
                model: model.to_owned(),
                efforts: Default::default(),
                account_env: provider::AccountBindingReference::Environment(
                    provider::SecretReference {
                        env: account_env.to_owned(),
                    },
                ),
                account_sha256: "a".repeat(64),
                transport_profile: mode.profile().to_owned(),
                catalog_evidence_sha256: None,
                structured_output_evidence_sha256: None,
            },
        }
    }

    fn test_codex_direct_settings() -> provider::DirectSettings {
        provider::DirectSettings {
            mode: provider::AccessMode::ChatgptOAuth,
            model: "gpt-5.4".to_owned(),
            effort: "medium".to_owned(),
            max_output_tokens: None,
            endpoint_url: None,
            custom_headers: Default::default(),
            acp_agent: None,
            credentials: provider::CredentialReference::EphemeralAuthOnly {
                grant: provider::OAuthGrant::TraditionalChatgpt,
                expires_at_unix: 1_900_000_000,
            },
            evidence: provider::CapabilityEvidence {
                mode: provider::AccessMode::ChatgptOAuth,
                model: "gpt-5.4".to_owned(),
                efforts: Default::default(),
                account_env: provider::AccountBindingReference::EphemeralAuthOnly {
                    ephemeral_auth_only: true,
                },
                account_sha256: "b".repeat(64),
                transport_profile: provider::AccessMode::ChatgptOAuth.profile().to_owned(),
                catalog_evidence_sha256: None,
                structured_output_evidence_sha256: None,
            },
        }
    }

    fn disable_acp_surfaces_in_registry(registry: &crate::fabric::FabricRegistry) {
        for slug in [
            "opencode",
            "antigravity",
            "gemini_cli",
            "claude_subscription",
            "codex_acp",
        ] {
            let _ = registry.set_surface_enabled(slug, false);
        }
    }

    fn seed_test_pool_with_headroom(
        registry: &crate::fabric::FabricRegistry,
        kind: crate::fabric::PoolSurfaceKind,
        account_key: &str,
        endpoint: Option<&str>,
        headroom: f64,
        now_unix: u64,
    ) -> crate::fabric::QuotaPoolId {
        let pool_id =
            crate::fabric::QuotaPoolId::new(kind.vendor_slug(), kind.surface_slug(), account_key);
        let pool = crate::fabric::EnrolledPool {
            pool_id: pool_id.clone(),
            vendor: kind.vendor_slug().to_owned(),
            surface: kind.surface_slug().to_owned(),
            role: crate::fabric::ConstitutionalRole::DirectWire,
            label: format!("Test {}", kind.surface_slug()),
            account_hint: account_key.to_owned(),
            endpoint: endpoint.map(ToOwned::to_owned),
            default_model: None,
            plan_slug: Some(kind.privacy_tier().as_str().to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        registry.upsert_pool(&pool).expect("upsert test pool");
        let win = crate::fabric::QuotaWindow {
            pool_id: pool_id.clone(),
            window_name: kind.surface_slug().to_owned(),
            headroom,
            remaining_units: None,
            total_units: None,
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: crate::fabric::PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: 500.0,
            marginal_usd: 0.0,
            updated_unix: now_unix,
        };
        registry
            .upsert_quota_window(&win)
            .expect("upsert test quota window");
        pool_id
    }

    #[test]
    fn elastic_routing_max_subscription_value_order_and_proactive_reclaim() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        disable_acp_surfaces_in_registry(&registry);
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");

        let now_ms = 1_766_700_000_000u64;
        let now_unix = now_ms / 1000;

        let local_ep = "http://127.0.0.1:18080/v1";
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            "local1",
            Some(local_ep),
            0.0,
            now_unix,
        );
        let codex_pool = seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            "codex1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            1.0,
            now_unix,
        );

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "codex".to_owned(),
            WorkspaceProviderBinding::Codex(AuthRoute {
                codex_executable: PathBuf::from("/usr/bin/codex"),
                host_home: PathBuf::from("/tmp/home"),
                codex_home: PathBuf::from("/tmp/home/.codex"),
            }),
        );
        bindings.insert(
            "openai_env".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::PlatformApiKey,
                env: "AI_PERSONAS_TEST_OPENAI_KEY".to_owned(),
                model: None,
            },
        );

        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: Some(crate::local_llm::WorkspaceLocalLlmConfig {
                endpoint_base: local_ep.to_owned(),
                hf_repo: None,
                hf_file: None,
            }),
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };

        // 1. Stressed LocalLlm spills to ConsumerPlan (Codex) BEFORE PaidAPI (openai_env).
        let current_local =
            provider::DirectSettings::local_llm(local_ep, "qwen2.5:7b", "default")
                .expect("local settings");
        let spill =
            select_elastic_rebind_candidates_with_registry(&registry, &cfg, &current_local, now_ms);
        let spill_keys: Vec<&str> = spill.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(spill_keys, vec!["codex", "openai_env"]);

        // 2. Persona on PaidAPI proactively reclaims back to ConsumerPlan when spacing_wait_ms == 0.
        let current_paid = test_api_key_direct_settings(
            provider::AccessMode::PlatformApiKey,
            "gpt-5.4",
            "AI_PERSONAS_TEST_OPENAI_KEY",
            "AI_PERSONAS_TEST_OPENAI_KEY",
        );
        let reclaim_sub =
            select_elastic_rebind_candidates_with_registry(&registry, &cfg, &current_paid, now_ms);
        let reclaim_sub_keys: Vec<&str> = reclaim_sub.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(reclaim_sub_keys, vec!["codex"]);

        // 3. When LocalLlm recovers, PaidAPI reclaims to primary LocalLlm FIRST, then Codex;
        //    Codex reclaims strictly to primary LocalLlm (never PaidAPI).
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            "local1",
            Some(local_ep),
            1.0,
            now_unix,
        );
        let reclaim_all =
            select_elastic_rebind_candidates_with_registry(&registry, &cfg, &current_paid, now_ms);
        let reclaim_all_keys: Vec<&str> = reclaim_all.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(reclaim_all_keys, vec!["primary:local_llm", "codex"]);

        let current_codex = test_codex_direct_settings();
        let reclaim_from_codex =
            select_elastic_rebind_candidates_with_registry(&registry, &cfg, &current_codex, now_ms);
        let reclaim_from_codex_keys: Vec<&str> =
            reclaim_from_codex.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(reclaim_from_codex_keys, vec!["primary:local_llm"]);

        // 4. Recent Codex launch (spacing_wait_ms > 0) suppresses proactive reclaim from PaidAPI.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            "local1",
            Some(local_ep),
            0.0,
            now_unix,
        );
        registry
            .db
            .execute(
                "INSERT INTO surface_usage_events(surface, pool_id, lane_kind, outcome, launched_unix_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    crate::fabric::PoolSurfaceKind::ChatgptCodexResponses.surface_slug(),
                    codex_pool.as_str(),
                    crate::fabric::SurfaceLaneKind::BrainDirectWire.as_str(),
                    "launched",
                    i64::try_from(now_ms - 200).unwrap(),
                ],
            )
            .expect("insert recent launch");
        let blocked_reclaim =
            select_elastic_rebind_candidates_with_registry(&registry, &cfg, &current_paid, now_ms);
        assert!(
            blocked_reclaim.is_empty(),
            "spacing_wait_ms > 0 must block proactive reclaim: {blocked_reclaim:?}"
        );
    }

    #[test]
    fn elastic_routing_balanced_elastic_spread_and_hysteresis() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        disable_acp_surfaces_in_registry(&registry);
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::BalancedElastic)
            .expect("set BalancedElastic");

        let now_ms = 1_766_700_100_000u64;
        let now_unix = now_ms / 1000;

        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            0.20,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::AnthropicApiKey,
            "anth1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::GeminiApiCredits,
            "gem1",
            None,
            0.80,
            now_unix,
        );

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "openai".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::PlatformApiKey,
                env: "AI_PERSONAS_TEST_OPENAI_KEY".to_owned(),
                model: None,
            },
        );
        bindings.insert(
            "anthropic".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::AnthropicApiKey,
                env: "AI_PERSONAS_TEST_ANTHROPIC_KEY".to_owned(),
                model: None,
            },
        );
        bindings.insert(
            "gemini".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::GeminiApiKey,
                env: "AI_PERSONAS_TEST_GEMINI_KEY".to_owned(),
                model: None,
            },
        );

        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };

        let current_openai = test_api_key_direct_settings(
            provider::AccessMode::PlatformApiKey,
            "gpt-5.4",
            "AI_PERSONAS_TEST_OPENAI_KEY",
            "AI_PERSONAS_TEST_OPENAI_KEY",
        );

        // Low headroom (0.20 -> pressure 0.40) spreads to lowest-pressure surfaces first.
        let spread = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_openai,
            now_ms,
        );
        let spread_keys: Vec<&str> = spread.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(spread_keys, vec!["anthropic", "gemini"]);

        // Hysteresis (+0.15) suppresses churn when pressure delta is small:
        // current hr=0.45 -> pressure=0.275; candidates hr=0.70 -> pressure=0.15; 0.15 + 0.15 >= 0.275.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            0.45,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::AnthropicApiKey,
            "anth1",
            None,
            0.70,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::GeminiApiCredits,
            "gem1",
            None,
            0.70,
            now_unix,
        );
        let no_churn = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_openai,
            now_ms,
        );
        assert!(
            no_churn.is_empty(),
            "BalancedElastic hysteresis must prevent churn: {no_churn:?}"
        );

        // Idle high-headroom current surface (>= 0.50, sat == 0.0) stays put even vs 1.0 candidate.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            0.80,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::AnthropicApiKey,
            "anth1",
            None,
            1.0,
            now_unix,
        );
        let idle_stay = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_openai,
            now_ms,
        );
        assert!(idle_stay.is_empty());
    }

    #[test]
    fn elastic_routing_strict_zero_retention_excludes_consumer_plan_and_evicts() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        disable_acp_surfaces_in_registry(&registry);
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::StrictZeroRetention)
            .expect("set StrictZeroRetention");

        let now_ms = 1_766_700_200_000u64;
        let now_unix = now_ms / 1000;
        let remote_ep = "https://192.0.2.20:8443/v1";

        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::RemoteEndpoint,
            "remote1",
            Some(remote_ep),
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            "codex1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            1.0,
            now_unix,
        );

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "codex".to_owned(),
            WorkspaceProviderBinding::Codex(AuthRoute {
                codex_executable: PathBuf::from("/usr/bin/codex"),
                host_home: PathBuf::from("/tmp/home"),
                codex_home: PathBuf::from("/tmp/home/.codex"),
            }),
        );
        bindings.insert(
            "acp_opencode".to_owned(),
            WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
                agent: Some("opencode".to_owned()),
                model: Some("default".to_owned()),
            }),
        );
        bindings.insert(
            "openai".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::PlatformApiKey,
                env: "AI_PERSONAS_TEST_OPENAI_KEY".to_owned(),
                model: None,
            },
        );
        bindings.insert(
            "remote".to_owned(),
            WorkspaceProviderBinding::RemoteEndpoint(WorkspaceRemoteEndpointConfig {
                endpoint_base: remote_ep.to_owned(),
                key_file: None,
                api_key_env: None,
                custom_headers: Default::default(),
            }),
        );

        // confidential_workspace is FALSE, yet StrictZeroRetention MUST enforce strict exclusion!
        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };

        // Priority 1: unstressed ConsumerPlan (Codex) is immediately evicted to SelfHosted -> PaidAPI.
        let current_codex = test_codex_direct_settings();
        let evicted = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_codex,
            now_ms,
        );
        let evicted_keys: Vec<&str> = evicted.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(evicted_keys, vec!["remote", "openai"]);

        // Priority 2: stressed RemoteEndpoint spills ONLY to PaidAPI (never ConsumerPlan).
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::RemoteEndpoint,
            "remote1",
            Some(remote_ep),
            0.0,
            now_unix,
        );
        let current_remote = provider::DirectSettings::remote_endpoint(
            remote_ep,
            "llama-3",
            "default",
            None,
            None,
            Default::default(),
        )
        .expect("remote settings");
        let spill = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_remote,
            now_ms,
        );
        let spill_keys: Vec<&str> = spill.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(spill_keys, vec!["openai"]);

        // Admission budget under StrictZeroRetention excludes ConsumerPlan even when confidential_workspace == false.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::RemoteEndpoint,
            "remote1",
            Some(remote_ep),
            1.0,
            now_unix,
        );
        let ws_dir = tmp.path().join("ws");
        let store = Store::create(&ws_dir, |db| {
            store::write(db, "config", "runtime", 0, &cfg, None)?;
            Ok(())
        })
        .expect("create test store");
        let remote_p = direct_wire_admission_permits(provider::AccessMode::RemoteEndpoint).unwrap();
        let codex_p = direct_wire_admission_permits(provider::AccessMode::ChatgptOAuth).unwrap();
        let openai_p = direct_wire_admission_permits(provider::AccessMode::PlatformApiKey).unwrap();
        let (strict_constrained, strict_permits, _) =
            compute_drive_admission_budget_with_registry(&store.db, &cfg, Some(&registry), now_ms)
                .expect("strict admission budget");
        assert!(strict_constrained);
        assert_eq!(strict_permits, remote_p + openai_p);

        // Under MaxSubscriptionValue, subscription permits (codex) are included.
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("switch to MaxSubscriptionValue");
        let (_, msv_permits, _) =
            compute_drive_admission_budget_with_registry(&store.db, &cfg, Some(&registry), now_ms)
                .expect("msv admission budget");
        assert_eq!(msv_permits, remote_p + codex_p + openai_p);

        // Headroom <= 0.01 rejects PlatformApi from admission budget.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai1",
            None,
            0.01,
            now_unix,
        );
        let (_, degraded_permits, _) =
            compute_drive_admission_budget_with_registry(&store.db, &cfg, Some(&registry), now_ms)
                .expect("degraded admission budget");
        assert_eq!(degraded_permits, remote_p + codex_p);
    }

    #[tokio::test]
    async fn api_key_env_binding_validation_matching_resolve_and_semaphore_utilization() {
        let valid_binding = WorkspaceProviderBinding::ApiKeyEnv {
            mode: provider::AccessMode::PlatformApiKey,
            env: "OPENAI_API_KEY".to_owned(),
            model: Some("gpt-5.4".to_owned()),
        };
        assert_eq!(
            valid_binding.access_mode(),
            provider::AccessMode::PlatformApiKey
        );
        assert_eq!(
            valid_binding.privacy_tier(),
            crate::fabric::PrivacyTier::PaidApiZeroRetention
        );
        assert!(valid_binding.is_confidential_safe());
        assert!(valid_binding.validate().is_ok());
        assert_eq!(
            binding_surface_kind(&valid_binding),
            Some(crate::fabric::PoolSurfaceKind::PlatformApi)
        );
        let roundtrip: WorkspaceProviderBinding =
            serde_json::from_value(serde_json::to_value(&valid_binding).unwrap()).unwrap();
        assert_eq!(roundtrip, valid_binding);

        let invalid_empty = WorkspaceProviderBinding::ApiKeyEnv {
            mode: provider::AccessMode::PlatformApiKey,
            env: "   ".to_owned(),
            model: None,
        };
        assert!(invalid_empty.validate().is_err());

        let invalid_mode = WorkspaceProviderBinding::ApiKeyEnv {
            mode: provider::AccessMode::ChatgptOAuth,
            env: "OPENAI_API_KEY".to_owned(),
            model: None,
        };
        assert!(invalid_mode.validate().is_err());

        // platform_key::uses_key_file_binding + binding_matches_current_settings separation.
        let env_settings = test_api_key_direct_settings(
            provider::AccessMode::PlatformApiKey,
            "gpt-5.4",
            "OPENAI_API_KEY",
            "OPENAI_API_KEY",
        );
        let file_settings = test_api_key_direct_settings(
            provider::AccessMode::PlatformApiKey,
            "gpt-5.4",
            "PERSONAS_OPENAI_API_KEY",
            "PERSONAS_OPENAI_BINDING",
        );
        assert!(!crate::neural::platform_key::uses_key_file_binding(
            &env_settings
        ));
        assert!(crate::neural::platform_key::uses_key_file_binding(
            &file_settings
        ));
        assert!(binding_matches_current_settings(
            &valid_binding,
            &env_settings
        ));
        assert!(!binding_matches_current_settings(
            &valid_binding,
            &file_settings
        ));
        let file_binding = WorkspaceProviderBinding::PlatformKeyFile {
            path: PathBuf::from("/tmp/openai.key"),
        };
        assert!(binding_matches_current_settings(
            &file_binding,
            &file_settings
        ));
        assert!(!binding_matches_current_settings(
            &file_binding,
            &env_settings
        ));

        // AcpCli normalized agent slug matching.
        let acp_gemini_hyphen = WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
            agent: Some("gemini-cli".to_owned()),
            model: None,
        });
        let acp_opencode = WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
            agent: Some("opencode".to_owned()),
            model: None,
        });
        let acp_auto = WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
            agent: None,
            model: None,
        });
        let cur_gemini = provider::DirectSettings::acp("gemini_cli", "default");
        let cur_auto = provider::DirectSettings::acp("auto", "default");
        assert!(binding_matches_current_settings(
            &acp_gemini_hyphen,
            &cur_gemini
        ));
        assert!(!binding_matches_current_settings(
            &acp_opencode,
            &cur_gemini
        ));
        assert!(!binding_matches_current_settings(&acp_auto, &cur_gemini));
        assert!(binding_matches_current_settings(&acp_auto, &cur_auto));

        // Multi-surface resolve_* must return None on explicit endpoint/agent mismatch.
        let mut cfg = Config {
            working_directory: PathBuf::from("/tmp/ws"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: Some(crate::local_llm::WorkspaceLocalLlmConfig {
                endpoint_base: "http://127.0.0.1:18080/v1".to_owned(),
                hf_repo: None,
                hf_file: None,
            }),
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        let matched_local =
            provider::DirectSettings::local_llm("http://127.0.0.1:18080/v1", "m", "default")
                .unwrap();
        let mismatched_local =
            provider::DirectSettings::local_llm("http://127.0.0.1:18099/v1", "m", "default")
                .unwrap();
        assert!(cfg.resolve_local_llm(&matched_local).is_some());
        assert!(cfg.resolve_local_llm(&mismatched_local).is_none());

        cfg.local_llm = None;
        cfg.acp_cli = Some(WorkspaceAcpConfig {
            agent: Some("opencode".to_owned()),
            model: None,
        });
        let matched_acp = provider::DirectSettings::acp("opencode", "default");
        let mismatched_acp = provider::DirectSettings::acp("claude", "default");
        assert!(cfg.resolve_acp_cli(&matched_acp).is_some());
        assert!(cfg.resolve_acp_cli(&mismatched_acp).is_none());

        // PrioritySemaphore::utilization tracking.
        let sem = PrioritySemaphore::new(2);
        assert_eq!(sem.utilization(), (0, 2));
        let p1 = sem.acquire_fair(0, 0, 0, Some("a")).await;
        assert_eq!(sem.utilization(), (1, 2));
        let p2 = sem.acquire_fair(0, 0, 0, Some("b")).await;
        assert_eq!(sem.utilization(), (2, 2));
        drop(p1);
        assert_eq!(sem.utilization(), (1, 2));
        drop(p2);
        assert_eq!(sem.utilization(), (0, 2));
    }

    fn seed_active_surface_leases(
        registry: &crate::fabric::FabricRegistry,
        kind: crate::fabric::PoolSurfaceKind,
        count: usize,
        now_ms: u64,
    ) {
        let pid = i64::from(std::process::id());
        let acquired = i64::try_from(now_ms.saturating_sub(1_000)).unwrap();
        let expires = i64::try_from(now_ms.saturating_add(60_000)).unwrap();
        for idx in 0..count {
            registry
                .db
                .execute(
                    "INSERT INTO surface_leases(
                        lease_id, surface, pool_id, lane_kind, owner_pid, owner_label,
                        acquired_unix_ms, heartbeat_unix_ms, expires_unix_ms
                     ) VALUES(?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        format!("test-lease-{}-{idx}", kind.surface_slug()),
                        kind.surface_slug(),
                        crate::fabric::SurfaceLaneKind::BrainAcp.as_str(),
                        pid,
                        format!("test-persona-{idx}"),
                        acquired,
                        acquired,
                        expires,
                    ],
                )
                .expect("insert active test surface lease");
        }
    }

    #[test]
    fn elastic_routing_acp_busy_vs_exhausted_across_strategies() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        let now_ms = 1_766_700_500_000u64;
        let now_unix = now_ms / 1000;

        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenCode,
            "oc1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::Antigravity,
            "agy1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenRouterApi,
            "or1",
            None,
            1.0,
            now_unix,
        );

        // Fill all CLI ACP surfaces to 2/2 active inflight (healthy, momentarily busy).
        seed_active_surface_leases(&registry, crate::fabric::PoolSurfaceKind::OpenCode, 2, now_ms);
        seed_active_surface_leases(
            &registry,
            crate::fabric::PoolSurfaceKind::Antigravity,
            2,
            now_ms,
        );

        let oc_snap = registry
            .surface_safety_snapshot(crate::fabric::PoolSurfaceKind::OpenCode, None, now_ms)
            .expect("opencode snapshot");
        assert!(!is_surface_snapshot_unavailable(&oc_snap, now_unix));
        assert!(is_surface_snapshot_momentarily_busy(&oc_snap, now_unix));

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "openrouter".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::OpenRouterApiKey,
                env: "AI_PERSONAS_TEST_OPENROUTER_KEY".to_owned(),
                model: None,
            },
        );
        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: Some(WorkspaceAcpConfig {
                agent: Some("auto".to_owned()),
                model: Some("default".to_owned()),
            }),
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };
        let current_acp = provider::DirectSettings::acp("auto", "default");
        let installed = ["opencode", "antigravity"];

        // 1. MaxSubscriptionValue with all CLI ACPs 2/2 busy (SpilloverBusy) MUST NOT spill to PaidApiZeroRetention.
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");
        let busy_msv = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed,
        );
        assert!(
            busy_msv.is_empty(),
            "MaxSubscriptionValue must not spill from 2/2 busy ACP to PaidApiZeroRetention: {busy_msv:?}"
        );

        // 2. BalancedElastic with all CLI ACPs 2/2 busy STILL spills to healthy PaidApiZeroRetention.
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::BalancedElastic)
            .expect("set BalancedElastic");
        let busy_balanced = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed,
        );
        let busy_balanced_keys: Vec<&str> =
            busy_balanced.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(busy_balanced_keys, vec!["openrouter"]);

        // 3. MaxSubscriptionValue with all CLI ACPs genuinely exhausted (SpilloverUnavailable)
        //    DOES allow fallback to healthy PaidApiZeroRetention.
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenCode,
            "oc1",
            None,
            0.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::Antigravity,
            "agy1",
            None,
            0.0,
            now_unix,
        );
        let exhausted_oc = registry
            .surface_safety_snapshot(crate::fabric::PoolSurfaceKind::OpenCode, None, now_ms)
            .expect("exhausted opencode snapshot");
        assert!(is_surface_snapshot_unavailable(&exhausted_oc, now_unix));
        assert!(!is_surface_snapshot_momentarily_busy(&exhausted_oc, now_unix));

        let unavail_msv = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed,
        );
        let unavail_msv_keys: Vec<&str> =
            unavail_msv.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(unavail_msv_keys, vec!["openrouter"]);

        // 4. When a healthy-but-busy ConsumerPlan (Codex 2/2) exists alongside PaidApiZeroRetention,
        //    MaxSubscriptionValue + SpilloverUnavailable ranks ConsumerPlan AHEAD of PaidApiZeroRetention.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            "codex1",
            None,
            1.0,
            now_unix,
        );
        seed_active_surface_leases(
            &registry,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            2,
            now_ms,
        );
        let mut cfg_with_codex = cfg.clone();
        cfg_with_codex.provider_bindings.insert(
            "codex".to_owned(),
            WorkspaceProviderBinding::Codex(AuthRoute {
                codex_executable: PathBuf::from("/usr/bin/codex"),
                host_home: PathBuf::from("/tmp/home"),
                codex_home: PathBuf::from("/tmp/home/.codex"),
            }),
        );
        let unavail_ranked = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg_with_codex,
            &current_acp,
            now_ms,
            &installed,
        );
        let unavail_ranked_keys: Vec<&str> =
            unavail_ranked.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(unavail_ranked_keys, vec!["codex", "openrouter"]);
    }

    fn seed_surface_launches(
        registry: &crate::fabric::FabricRegistry,
        kind: crate::fabric::PoolSurfaceKind,
        timestamps_ms: &[u64],
    ) {
        for &ts_ms in timestamps_ms {
            registry
                .db
                .execute(
                    "INSERT INTO surface_usage_events(surface, pool_id, lane_kind, outcome, launched_unix_ms)
                     VALUES(?1, NULL, ?2, ?3, ?4)",
                    params![
                        kind.surface_slug(),
                        crate::fabric::SurfaceLaneKind::BrainAcp.as_str(),
                        "launched",
                        i64::try_from(ts_ms).unwrap(),
                    ],
                )
                .expect("insert test surface launch");
        }
    }

    #[test]
    fn elastic_routing_acp_local_velocity_cap_is_busy_not_unavailable() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        let now_ms = 1_766_700_600_000u64;
        let now_unix = now_ms / 1000;

        for (kind, key) in [
            (crate::fabric::PoolSurfaceKind::OpenCode, "oc1"),
            (crate::fabric::PoolSurfaceKind::Antigravity, "agy1"),
            (crate::fabric::PoolSurfaceKind::GeminiCli, "gem1"),
            (crate::fabric::PoolSurfaceKind::ClaudeSubscription, "claude1"),
            (crate::fabric::PoolSurfaceKind::OpenRouterApi, "or1"),
        ] {
            seed_test_pool_with_headroom(&registry, kind, key, None, 1.0, now_unix);
        }

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "openrouter".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::OpenRouterApiKey,
                env: "AI_PERSONAS_TEST_OPENROUTER_KEY".to_owned(),
                model: None,
            },
        );
        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: Some(WorkspaceAcpConfig {
                agent: Some("auto".to_owned()),
                model: Some("default".to_owned()),
            }),
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };
        let current_acp = provider::DirectSettings::acp("auto", "default");
        let current_openrouter = test_api_key_direct_settings(
            provider::AccessMode::OpenRouterApiKey,
            "openrouter/auto",
            "AI_PERSONAS_TEST_OPENROUTER_KEY",
            "AI_PERSONAS_TEST_OPENROUTER_KEY",
        );

        // 1. 6/min local velocity cap on opencode + antigravity (spacing_wait_ms == 0, inflight == 0).
        let minute_launches: Vec<u64> = (0..6).map(|i| now_ms - 5_000 - i * 5_000).collect();
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenCode,
            &minute_launches,
        );
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::Antigravity,
            &minute_launches,
        );
        let oc_min_snap = registry
            .surface_safety_snapshot(crate::fabric::PoolSurfaceKind::OpenCode, None, now_ms)
            .expect("opencode 6/min snapshot");
        assert_eq!(oc_min_snap.used_last_minute, 6);
        assert_eq!(oc_min_snap.spacing_wait_ms, 0);
        assert_eq!(oc_min_snap.active_inflight, 0);
        assert!(is_surface_snapshot_locally_velocity_paced(&oc_min_snap));
        assert!(!is_surface_snapshot_unavailable(&oc_min_snap, now_unix));
        assert!(is_surface_snapshot_momentarily_busy(
            &oc_min_snap,
            now_unix
        ));

        let installed_min = ["opencode", "antigravity"];
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");
        let min_msv = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed_min,
        );
        assert!(
            min_msv.is_empty(),
            "MaxSubscriptionValue must not spill from 6/min locally paced ACP to openrouter: {min_msv:?}"
        );

        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::BalancedElastic)
            .expect("set BalancedElastic");
        let min_balanced = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed_min,
        );
        let min_balanced_keys: Vec<&str> =
            min_balanced.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(min_balanced_keys, vec!["openrouter"]);

        let safety_map_min: std::collections::BTreeMap<_, _> = registry
            .list_surface_safety(now_ms)
            .expect("list safety map")
            .into_iter()
            .map(|s| (s.surface, s))
            .collect();
        assert_eq!(
            healthy_acp_cli_permits_raw_for_installed(
                Some(&registry),
                &safety_map_min,
                now_ms,
                &installed_min,
            ),
            0,
            "6/min velocity-capped ACP harnesses must stay blocked from inflating concurrency permits"
        );

        // 2. 60/hr local velocity cap on gemini_cli + claude_subscription using CLI aliases
        //    ("gemini", "claude-code") so parse_installed_cli_acp_surface mapping is also verified.
        let hour_launches: Vec<u64> = (0..60).map(|i| now_ms - 120_000 - i * 30_000).collect();
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::GeminiCli,
            &hour_launches,
        );
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::ClaudeSubscription,
            &hour_launches,
        );
        let gem_hr_snap = registry
            .surface_safety_snapshot(crate::fabric::PoolSurfaceKind::GeminiCli, None, now_ms)
            .expect("gemini_cli 60/hr snapshot");
        assert_eq!(gem_hr_snap.used_last_minute, 0);
        assert_eq!(gem_hr_snap.used_last_hour, 60);
        assert!(is_surface_snapshot_locally_velocity_paced(&gem_hr_snap));
        assert!(!is_surface_snapshot_unavailable(&gem_hr_snap, now_unix));
        assert!(is_surface_snapshot_momentarily_busy(
            &gem_hr_snap,
            now_unix
        ));

        let installed_hr = ["gemini", "claude-code"];
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");
        let hr_msv = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed_hr,
        );
        assert!(
            hr_msv.is_empty(),
            "MaxSubscriptionValue must not spill from 60/hr locally paced ACP to openrouter: {hr_msv:?}"
        );

        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::BalancedElastic)
            .expect("set BalancedElastic");
        let hr_balanced = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed_hr,
        );
        let hr_balanced_keys: Vec<&str> = hr_balanced.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(hr_balanced_keys, vec!["openrouter"]);

        let safety_map_hr: std::collections::BTreeMap<_, _> = registry
            .list_surface_safety(now_ms)
            .expect("list safety map")
            .into_iter()
            .map(|s| (s.surface, s))
            .collect();
        assert_eq!(
            healthy_acp_cli_permits_raw_for_installed(
                Some(&registry),
                &safety_map_hr,
                now_ms,
                &installed_hr,
            ),
            0,
            "60/hr velocity-capped ACP harnesses must stay blocked from inflating concurrency permits"
        );

        // 3. When openrouter becomes unavailable (e.g. billing/headroom 0), locally paced acp(auto)
        //    remains eligible as a fallback target instead of forcing a workspace pause.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenRouterApi,
            "or1",
            None,
            0.0,
            now_unix,
        );
        let pools = registry.list_pools().expect("list pools");
        let snapshot_for = |kind: crate::fabric::PoolSurfaceKind| {
            safety_map_hr
                .get(&kind)
                .cloned()
                .or_else(|| registry.surface_safety_snapshot(kind, None, now_ms).ok())
        };
        let auto_metrics = acp_auto_surface_metrics(&installed_hr, &pools, &snapshot_for, now_unix);
        assert!(!auto_metrics.unavailable);
        assert!(auto_metrics.momentarily_busy);

        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");
        let return_to_acp = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_openrouter,
            now_ms,
            &installed_hr,
        );
        let return_keys: Vec<&str> = return_to_acp.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(return_keys, vec!["primary:acp_cli"]);

        // 4. 300/day daily cap IS unavailable (NOT momentarily_busy), permits stay 0, and
        //    MaxSubscriptionValue DOES spill to healthy openrouter.
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenRouterApi,
            "or1",
            None,
            1.0,
            now_unix,
        );
        registry
            .db
            .execute(
                "DELETE FROM surface_usage_events WHERE surface IN ('opencode', 'antigravity')",
                [],
            )
            .expect("clear opencode/antigravity usage events");
        let day_launches: Vec<u64> = (0..300)
            .map(|i| now_ms - 7_200_000 - i * 60_000)
            .collect();
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenCode,
            &day_launches,
        );
        seed_surface_launches(
            &registry,
            crate::fabric::PoolSurfaceKind::Antigravity,
            &day_launches,
        );
        let oc_day_snap = registry
            .surface_safety_snapshot(crate::fabric::PoolSurfaceKind::OpenCode, None, now_ms)
            .expect("opencode 300/day snapshot");
        assert_eq!(oc_day_snap.used_last_minute, 0);
        assert_eq!(oc_day_snap.used_last_hour, 0);
        assert_eq!(oc_day_snap.used_last_day, 300);
        assert!(!is_surface_snapshot_locally_velocity_paced(&oc_day_snap));
        assert!(is_surface_snapshot_unavailable(&oc_day_snap, now_unix));
        assert!(!is_surface_snapshot_momentarily_busy(
            &oc_day_snap,
            now_unix
        ));

        let day_msv = select_elastic_rebind_candidates_with_registry_and_installed_acp(
            &registry,
            &cfg,
            &current_acp,
            now_ms,
            &installed_min,
        );
        let day_msv_keys: Vec<&str> = day_msv.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(day_msv_keys, vec!["openrouter"]);

        let safety_map_day: std::collections::BTreeMap<_, _> = registry
            .list_surface_safety(now_ms)
            .expect("list safety map")
            .into_iter()
            .map(|s| (s.surface, s))
            .collect();
        assert_eq!(
            healthy_acp_cli_permits_raw_for_installed(
                Some(&registry),
                &safety_map_day,
                now_ms,
                &installed_min,
            ),
            0
        );
    }

    #[test]
    fn local_acp_velocity_cap_excluded_suppresses_friction_while_all_upstream_exhausted_emits_quota_exhausted()
    {
        use super::super::homeostasis::FrictionKind;

        let excluded_velocity_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "earliest_retry_unix": 1_766_701_800u64,
                "excluded": [
                    { "agent": "opencode", "reason": "velocity_capped", "window": "hour", "retry_after_unix": 1_766_701_800u64 },
                    { "agent": "antigravity", "reason": "velocity_capped", "window": "minute", "retry_after_unix": 1_766_702_400u64 }
                ]
            }),
        );
        assert_eq!(provider_failure_friction_kind(&excluded_velocity_err), None);

        let runtime_velocity_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "earliest_retry_unix": 1_766_701_800u64,
                "attempts": [
                    {
                        "agent": "opencode",
                        "status": "velocity_budget_exhausted",
                        "window": "hour",
                        "used": 60,
                        "limit": 60,
                        "retry_after_ms": 1_800_000u64
                    }
                ]
            }),
        );
        assert_eq!(provider_failure_friction_kind(&runtime_velocity_err), None);

        let all_upstream_exhausted_err = test_acp_provider_attempt_error(
            Some(429),
            json!({
                "wire": "acp_stdio",
                "earliest_retry_unix": 1_766_701_800u64,
                "excluded": [
                    { "agent": "opencode", "reason": "cooling_or_unroutable", "retry_after_unix": 1_766_701_800u64 },
                    {
                        "agent": "antigravity",
                        "reason": "circuit_open",
                        "requires_manual_reset": false,
                        "detail": "upstream 429 rate limited",
                        "retry_after_unix": 1_766_702_400u64
                    }
                ]
            }),
        );
        assert_eq!(
            provider_failure_friction_kind(&all_upstream_exhausted_err),
            Some(FrictionKind::QuotaExhausted)
        );
    }

    #[test]
    fn expired_exhausted_zero_headroom_is_available_and_allows_proactive_reclaim() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        disable_acp_surfaces_in_registry(&registry);
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::MaxSubscriptionValue)
            .expect("set MaxSubscriptionValue");

        let now_ms = 1_766_700_800_000u64;
        let now_unix = now_ms / 1000;
        let past_reset = now_unix - 120;

        let codex_pool = seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            "codex_expired",
            None,
            0.0,
            past_reset - 60,
        );
        registry
            .upsert_quota_window(&crate::fabric::QuotaWindow {
                pool_id: codex_pool,
                window_name: crate::fabric::PoolSurfaceKind::ChatgptCodexResponses
                    .surface_slug()
                    .to_owned(),
                headroom: 0.0,
                remaining_units: Some(0.0),
                total_units: Some(100.0),
                reset_at_unix: Some(past_reset),
                server_clock_skew_secs: 0,
                health: crate::fabric::PoolHealthState::Exhausted {
                    reset_at_unix: past_reset,
                },
                queue_depth: 0,
                ewma_latency_ms: 500.0,
                marginal_usd: 0.0,
                updated_unix: past_reset - 60,
            })
            .expect("upsert expired exhausted codex window");

        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai_paid",
            None,
            1.0,
            now_unix,
        );

        let codex_snap = registry
            .surface_safety_snapshot(
                crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
                None,
                now_ms,
            )
            .expect("codex snapshot");
        let mut stale_snap = codex_snap.clone();
        stale_snap.health = crate::fabric::PoolHealthState::Exhausted {
            reset_at_unix: past_reset,
        };
        stale_snap.headroom = Some(0.0);
        stale_snap.reset_at_unix = Some(past_reset);
        assert!(
            !is_surface_snapshot_unavailable(&stale_snap, now_unix),
            "expired Exhausted window with headroom=0.0 must NOT be unavailable: {stale_snap:?}"
        );
        let stale_metrics = surface_metrics_from_snapshot(
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            Some(&stale_snap),
            now_unix,
        );
        assert!(!stale_metrics.unavailable);
        assert!(
            (stale_metrics.headroom - 0.25).abs() < 1e-6,
            "expired Exhausted window lifts 0.0 headroom to 0.25, got {}",
            stale_metrics.headroom
        );

        let mut safety_map = std::collections::BTreeMap::new();
        safety_map.insert(
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            stale_snap,
        );
        assert!(surface_healthy_for_admission(
            &safety_map,
            crate::fabric::PoolSurfaceKind::ChatgptCodexResponses,
            now_unix,
        ));

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "codex".to_owned(),
            WorkspaceProviderBinding::Codex(AuthRoute {
                codex_executable: PathBuf::from("/usr/bin/codex"),
                host_home: PathBuf::from("/tmp/home"),
                codex_home: PathBuf::from("/tmp/home/.codex"),
            }),
        );
        bindings.insert(
            "openai_env".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::PlatformApiKey,
                env: "AI_PERSONAS_TEST_OPENAI_KEY".to_owned(),
                model: None,
            },
        );
        let cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };
        let current_paid = test_api_key_direct_settings(
            provider::AccessMode::PlatformApiKey,
            "gpt-5.4",
            "AI_PERSONAS_TEST_OPENAI_KEY",
            "AI_PERSONAS_TEST_OPENAI_KEY",
        );
        let reclaimed = select_elastic_rebind_candidates_with_registry(
            &registry,
            &cfg,
            &current_paid,
            now_ms,
        );
        let reclaimed_keys: Vec<&str> = reclaimed.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(reclaimed_keys, vec!["codex"]);
        assert!(
            reclaimed[0].2.contains("max_subscription_value_reclaim"),
            "expected ProactiveReclaim reason, got {:?}",
            reclaimed[0].2
        );
    }

    #[test]
    fn build_live_quota_observation_extracts_reset_headers_and_clamps_subms_latency() {
        let now_u64 = 1_766_670_000u64;

        // 1. OpenAI `reset_requests = "1m2.5s"` with 0 remaining and `elapsed_ms == 0`
        //    must populate `reset_at_unix = now + 63` and `latency_ms >= 1.0`.
        let rl_openai = provider::RateLimitDiagnostic {
            limit_requests: Some("60".to_owned()),
            remaining_requests: Some("0".to_owned()),
            reset_requests: Some("1m2.5s".to_owned()),
            limit_tokens: Some("100000".to_owned()),
            remaining_tokens: Some("80000".to_owned()),
            reset_tokens: Some("4s".to_owned()),
            ..provider::RateLimitDiagnostic::default()
        };
        let obs_openai = build_live_quota_observation(
            Some(200),
            Some(&rl_openai),
            None,
            None,
            0,
            false,
            None,
            now_u64,
        );
        assert_eq!(obs_openai.headroom, Some(0.0));
        assert_eq!(obs_openai.reset_at_unix, Some(now_u64 + 63));
        assert!(
            obs_openai.latency_ms.is_some_and(|ms| ms >= 1.0),
            "expected latency_ms >= 1.0 on elapsed_ms == 0, got {:?}",
            obs_openai.latency_ms
        );

        // 2. Codex tie-break: equal primary & secondary utilization picks the longer reset.
        let rl_codex_tie = provider::RateLimitDiagnostic {
            used_percent_primary: Some(100.0),
            reset_primary_secs: Some(300),
            used_percent_secondary: Some(100.0),
            reset_secondary_secs: Some(86_400),
            ..provider::RateLimitDiagnostic::default()
        };
        let obs_codex = build_live_quota_observation(
            Some(200),
            Some(&rl_codex_tie),
            None,
            None,
            0,
            false,
            None,
            now_u64,
        );
        assert_eq!(obs_codex.reset_at_unix, Some(now_u64 + 86_400));
        assert_eq!(obs_codex.latency_ms, Some(1.0));

        // 3. `retry_after_ms` with "ms" suffix and fractional `retry_after` with "s" suffix.
        let rl_ms_suffix = provider::RateLimitDiagnostic {
            retry_after_ms: Some("1500ms".to_owned()),
            ..provider::RateLimitDiagnostic::default()
        };
        assert_eq!(
            extract_quota_reset_unix_from_parts(None, None, Some(&rl_ms_suffix), now_u64),
            Some(now_u64 + 2)
        );
        let obs_ms = build_live_quota_observation(
            Some(429),
            Some(&rl_ms_suffix),
            None,
            None,
            10,
            false,
            None,
            now_u64,
        );
        assert_eq!(obs_ms.retry_after_secs, Some(2));

        let rl_float_s = provider::RateLimitDiagnostic {
            retry_after: Some("2.5s".to_owned()),
            ..provider::RateLimitDiagnostic::default()
        };
        assert_eq!(
            extract_quota_reset_unix_from_parts(None, None, Some(&rl_float_s), now_u64),
            Some(now_u64 + 3)
        );
        let obs_float_s = build_live_quota_observation(
            Some(429),
            Some(&rl_float_s),
            None,
            None,
            10,
            false,
            None,
            now_u64,
        );
        assert_eq!(obs_float_s.retry_after_secs, Some(3));
    }

    #[test]
    fn connect_enforces_confidential_workspace_guard_single_and_multi_surface() {
        let cfg_single = Config {
            working_directory: PathBuf::from("/tmp/ws"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: true,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        assert!(!cfg_single.is_multi_surface());

        for settings in [
            test_codex_direct_settings(),
            provider::DirectSettings::acp("opencode", "default"),
            test_api_key_direct_settings(
                provider::AccessMode::OpenCodeApiKey,
                "gpt-5.4",
                "OPENCODE_API_KEY",
                "OPENCODE_API_KEY",
            ),
            provider::DirectSettings {
                mode: provider::AccessMode::SiwcOAuth,
                ..test_codex_direct_settings()
            },
        ] {
            let err = connect(settings, &cfg_single)
                .err()
                .expect("confidential single-surface workspace must reject consumer-plan mode");
            assert!(
                err.to_string()
                    .contains("Confidential workspace forbids consumer-plan provider dispatch"),
                "unexpected error: {err}"
            );
        }
    }

    struct ScopedTestEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedTestEnvVar {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for ScopedTestEnvVar {
        fn drop(&mut self) {
            match &self.previous {
                Some(prev) => std::env::set_var(self.key, prev),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn test_quota_402_error(invocation_id: &str) -> provider::ProviderError {
        let audit = provider::RequestAudit {
            invocation_id: invocation_id.to_owned(),
            prompt_sha256: "0".repeat(64),
            prompt_bytes: 128,
            reusable_prefix_bytes: None,
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            prompt_cache_key: None,
            preferred_slot_id: None,
            input_history: None,
            schema_sha256: "1".repeat(64),
            schema_bytes: 64,
            instructions_sha256: "2".repeat(64),
            request_sha256: "3".repeat(64),
            request_bytes: 256,
            configuration_sha256: "4".repeat(64),
            transport_profile: provider::AccessMode::PlatformApiKey.profile().to_owned(),
            max_output_tokens: None,
            temperature: None,
            presence_penalty: None,
            wire_reasoning_effort: None,
            enable_thinking: None,
            server_reasoning_budget: None,
            account_sha256: None,
            image_inputs: Vec::new(),
        };
        let receipt = provider::AttemptReceipt {
            audit,
            intake_expires_at_unix: None,
            intake_prelaunch_checked_at_unix: None,
            dispatch_may_have_begun: false,
            http_status: Some(402),
            http_diagnostic: Some(provider::HttpErrorDiagnostic {
                body_bytes_observed: 64,
                body_sha256: "0".repeat(64),
                body_complete: true,
                json_observed: true,
                error_type: Some("billing_error"),
                error_code: Some("insufficient_quota"),
                unsupported_parameter: None,
                message: Some("Insufficient credits / billing hard limit reached.".to_owned()),
                message_redacted: false,
                resets_at_unix: None,
                resets_in_seconds: None,
                retry_after_ms: None,
                retry_delay_secs: None,
            }),
            rate_limit: None,
            network_diagnostic: None,
            stream_bytes_observed: 0,
            stream_eof: false,
            event_count: 0,
            response_completed: false,
            reported_terminal_status: None,
            stream_diagnostic: None,
            stream_error_diagnostic: None,
            stream_progress: None,
            response_id: None,
            response_id_sha256: None,
            private_output_items: None,
            web_search: None,
            reported_effort: None,
            previous_reported_effort: None,
            requested_model: Some("gpt-5.4".to_owned()),
            reported_model: None,
            usage: provider::Usage::default(),
            elapsed_ms: 50,
            remote_stop_confirmed: false,
            remote_effects_and_charges_may_remain: false,
            colab_runtime: None,
            observed_id_slot: None,
        };
        provider::ProviderError::Attempt {
            failure: provider::Failure::HttpStatus,
            receipt: Box::new(receipt),
        }
    }

    #[test]
    fn strict_zero_retention_fails_closed_when_fabric_registry_unreadable() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        // Point AI_PERSONAS_FABRIC_DB at a directory so FabricRegistry::open_default() fails.
        let corrupt_fabric_dir = tmp.path().join("unreadable_fabric_dir");
        std::fs::create_dir_all(&corrupt_fabric_dir).expect("create bad db dir");
        let _fabric_env = ScopedTestEnvVar::set("AI_PERSONAS_FABRIC_DB", &corrupt_fabric_dir);
        let _strategy_env =
            ScopedTestEnvVar::set("AI_PERSONAS_ROUTING_STRATEGY", "strict_zero_retention");

        let ws_dir = tmp.path().join("ws");
        let keys_dir = tmp.path().join("keys");
        let openai_key = crate::neural::platform_key::save_private_key(
            &keys_dir.join("openai.key"),
            "sk-test-strict-failclosed-key",
        )
        .expect("save openai key");
        let openai_settings =
            crate::neural::platform_key::settings(&openai_key, "gpt-5.4", "default")
                .expect("settings");
        let openai_cfg_sha = openai_settings.configuration_sha256().ok();

        let cfg = Config {
            working_directory: ws_dir.clone(),
            auth_route: None,
            platform_key_file: Some(openai_key),
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: std::collections::BTreeMap::new(),
        };

        // Helper fails closed when registry is None (both with strict env and with no env override).
        assert!(effective_strict_zero_retention(&cfg, None));
        let cfg_acp = Config {
            platform_key_file: None,
            acp_cli: Some(WorkspaceAcpConfig {
                agent: Some("opencode".to_owned()),
                model: Some("default".to_owned()),
            }),
            ..cfg.clone()
        };
        let strict_connect_err = connect(
            provider::DirectSettings::acp("opencode", "default"),
            &cfg_acp,
        )
        .err()
        .expect("connect() must fail closed under StrictZeroRetention env with unreadable fabric DB");
        assert!(
            strict_connect_err
                .to_string()
                .contains("Strict Zero-Retention routing strategy forbids consumer-plan provider dispatch"),
            "unexpected error: {strict_connect_err}"
        );
        {
            let _unset_strategy = ScopedTestEnvVar::unset("AI_PERSONAS_ROUTING_STRATEGY");
            assert!(
                effective_strict_zero_retention(&cfg, None),
                "effective_strict_zero_retention must fail closed when fabric DB is unreadable even without env override"
            );
            let fail_closed_err = connect(
                provider::DirectSettings::acp("opencode", "default"),
                &cfg_acp,
            )
            .err()
            .expect("connect() must fail closed when fabric registry cannot be opened");
            assert!(
                fail_closed_err
                    .to_string()
                    .contains("Strict Zero-Retention routing strategy forbids consumer-plan provider dispatch"),
                "unexpected fail-closed error: {fail_closed_err}"
            );
        }

        let initial_store = Store::create(&ws_dir, |db| {
            store::write(db, "config", "runtime", 0, &cfg, None)?;
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "strict test".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;
            let persona = Persona {
                id: "p1".into(),
                label: "P1".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "active".into(),
                provider: openai_settings.clone(),
            };
            store::write(db, "persona", "p1", 0, &persona, None)?;
            Ok(())
        })
        .expect("create store");
        drop(initial_store);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let err_402 = test_quota_402_error("inv-strict-402");
        let action = rt
            .block_on(async {
                let mut async_store = AsyncStore::open(&ws_dir).await?;
                attempt_direct_wire_quota_failover(
                    &mut async_store,
                    &ws_dir,
                    "w1",
                    "p1",
                    "inv-strict-402",
                    "object:0000",
                    openai_cfg_sha.as_deref(),
                    provider::AccessMode::PlatformApiKey,
                    None,
                    &openai_settings.evidence.account_sha256,
                    &err_402,
                    "billing exhausted",
                )
                .await
            })
            .expect("failover call succeeds");
        assert!(
            matches!(action, DirectWireFailoverAction::Pause(_)),
            "StrictZeroRetention with unreadable fabric DB must pause cleanly and NEVER failover to ACP"
        );

        // Confirm persona was NOT rebound to ACP.
        let verify_store = Store::open(&ws_dir).expect("reopen store");
        let p_after: Persona = serde_json::from_value(
            store::head(&verify_store.db, "persona", "p1")
                .expect("head")
                .expect("persona")
                .body,
        )
        .expect("decode persona");
        assert_eq!(p_after.provider.mode, provider::AccessMode::PlatformApiKey);
    }

    #[test]
    fn opencode_api_key_binding_classifies_as_consumer_plan_and_respects_confidential_fence() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let opencode_binding = WorkspaceProviderBinding::ApiKeyEnv {
            mode: provider::AccessMode::OpenCodeApiKey,
            env: "OPENCODE_API_KEY".to_owned(),
            model: Some("default".to_owned()),
        };
        assert_eq!(
            opencode_binding.privacy_tier(),
            crate::fabric::PrivacyTier::ConsumerPlan
        );
        assert!(
            !opencode_binding.is_confidential_safe(),
            "OpenCodeApiKey must NOT be classified as confidential-safe PaidApiZeroRetention"
        );
        assert!(opencode_binding.validate().is_ok());

        // Self-hosted modes must not be smuggled through ApiKeyEnv.
        let bad_local_env = WorkspaceProviderBinding::ApiKeyEnv {
            mode: provider::AccessMode::LocalLlm,
            env: "LOCAL_KEY".to_owned(),
            model: None,
        };
        assert!(bad_local_env.validate().is_err());

        // Confidential workspace rejects OpenCodeApiKey in multi-surface provider_bindings.
        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert("opencode_zen".to_owned(), opencode_binding.clone());
        let cfg_multi = Config {
            working_directory: PathBuf::from("/tmp/ws"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: true,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };
        assert!(cfg_multi.validate_route_exclusivity().is_err());

        // Single-surface confidential_workspace also rejects consumer-plan acp_cli immediately.
        let cfg_single_acp = Config {
            working_directory: PathBuf::from("/tmp/ws"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: Some(WorkspaceAcpConfig {
                agent: Some("opencode".to_owned()),
                model: Some("default".to_owned()),
            }),
            allow_local_proxy_env: false,
            confidential_workspace: true,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        assert!(cfg_single_acp.validate_route_exclusivity().is_err());

        // StrictZeroRetention excludes OpenCodeApiKey from elastic rebind candidates.
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric");
        disable_acp_surfaces_in_registry(&registry);
        registry
            .set_routing_strategy(crate::fabric::RoutingStrategy::StrictZeroRetention)
            .expect("set StrictZeroRetention");
        let _strategy_unset = ScopedTestEnvVar::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let now_ms = 1_766_700_900_000u64;
        let now_unix = now_ms / 1000;
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::OpenCode,
            "oc_key_1",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai_1",
            None,
            1.0,
            now_unix,
        );
        let mut strict_bindings = std::collections::BTreeMap::new();
        strict_bindings.insert("opencode_zen".to_owned(), opencode_binding);
        strict_bindings.insert(
            "openai".to_owned(),
            WorkspaceProviderBinding::ApiKeyEnv {
                mode: provider::AccessMode::PlatformApiKey,
                env: "AI_PERSONAS_TEST_OPENAI_KEY".to_owned(),
                model: None,
            },
        );
        let strict_cfg = Config {
            working_directory: tmp.path().to_path_buf(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: strict_bindings,
        };
        let evicted = select_elastic_rebind_candidates_with_registry(
            &registry,
            &strict_cfg,
            &test_codex_direct_settings(),
            now_ms,
        );
        let keys: Vec<&str> = evicted.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["openai"]);
    }

    #[test]
    fn stale_control_cache_uses_strict_greater_than_comparison() {
        let mut work_revs = std::collections::HashMap::new();
        work_revs.insert("w1".to_owned(), 1);
        let mut persona_revs = std::collections::HashMap::new();
        persona_revs.insert("p1".to_owned(), 0);
        let cached_behind = CachedWorkspaceStopState {
            refreshed_at: std::time::Instant::now(),
            global_stopped: false,
            admission_paused: false,
            dissolved_works: std::collections::HashSet::new(),
            stopped_works: std::collections::HashSet::new(),
            stopped_personas: std::collections::HashSet::new(),
            finish_sessions: std::collections::HashSet::new(),
            global_control_rev: 0,
            work_control_revs: work_revs,
            persona_control_revs: persona_revs,
        };

        let anchor = DecisionFreshnessAnchor {
            work_revision: Some(1),
            work_reference: Some("work:w1@1".to_owned()),
            persona_revision: 1,
            participation_revision: 1,
            control_versions: json!({"global": 0, "work:w1": 1, "persona:p1": 2}),
            expected_control_revs: Some(ExpectedControlRevs {
                global: 0,
                work: 1,
                persona: 2,
            }),
        };

        // Stale cache (persona rev 0 < snapshot rev 2) must NOT falsely cancel fresh stream.
        assert!(
            !cached_behind.control_versions_changed("w1", "p1", &anchor),
            "lagging control cache (0 < 2) must not mark fresh snapshot stale"
        );

        // Equal revisions also stay fresh.
        let mut cached_equal = cached_behind.clone();
        cached_equal.persona_control_revs.insert("p1".to_owned(), 2);
        assert!(!cached_equal.control_versions_changed("w1", "p1", &anchor));

        // Strictly newer cached revision (3 > 2) DOES mark stream stale.
        let mut cached_newer = cached_equal.clone();
        cached_newer.persona_control_revs.insert("p1".to_owned(), 3);
        assert!(cached_newer.control_versions_changed("w1", "p1", &anchor));

        // Missing expected_control_revs falls back to DB check (returns false from cache).
        let anchor_no_expected = DecisionFreshnessAnchor {
            expected_control_revs: None,
            ..anchor
        };
        assert!(!cached_newer.control_versions_changed("w1", "p1", &anchor_no_expected));
    }

    #[test]
    fn cancel_bridge_guard_sets_cancel_on_unexpected_drop_and_not_when_disarmed() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Unexpected drop (e.g. cancelled/aborted future) sets BOTH cancel and done.
        let done_abort = Arc::new(AtomicBool::new(false));
        let cancel_abort = Arc::new(AtomicBool::new(false));
        {
            let _guard = CancelBridgeGuard::new(done_abort.clone(), cancel_abort.clone());
        }
        assert!(done_abort.load(Ordering::Acquire));
        assert!(
            cancel_abort.load(Ordering::Acquire),
            "unexpected drop of CancelBridgeGuard must set cancel = true"
        );

        // Normal completion calls disarm() -> sets done = true and leaves cancel = false.
        let done_ok = Arc::new(AtomicBool::new(false));
        let cancel_ok = Arc::new(AtomicBool::new(false));
        {
            let mut guard = CancelBridgeGuard::new(done_ok.clone(), cancel_ok.clone());
            guard.disarm();
        }
        assert!(done_ok.load(Ordering::Acquire));
        assert!(
            !cancel_ok.load(Ordering::Acquire),
            "disarmed CancelBridgeGuard must not set cancel = true"
        );
    }

    #[test]
    fn multi_surface_failover_rebinds_only_affected_personas_preserving_healthy_siblings() {
        let _env_guard = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws_dir = tmp.path().join("ws");
        let keys_dir = tmp.path().join("keys");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_env = ScopedTestEnvVar::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let _strategy_unset = ScopedTestEnvVar::unset("AI_PERSONAS_ROUTING_STRATEGY");

        let registry =
            crate::fabric::FabricRegistry::open(&fabric_db).expect("open temp fabric db");
        disable_acp_surfaces_in_registry(&registry);
        let now_unix = u64::try_from(now()).unwrap_or(1_766_700_000);
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::PlatformApi,
            "openai_pool",
            None,
            1.0,
            now_unix,
        );
        seed_test_pool_with_headroom(
            &registry,
            crate::fabric::PoolSurfaceKind::AnthropicApiKey,
            "anthropic_pool",
            None,
            1.0,
            now_unix,
        );
        drop(registry);

        let openai_key = crate::neural::platform_key::save_private_key(
            &keys_dir.join("openai.key"),
            "sk-test-openai-multi-surface",
        )
        .expect("save openai key");
        let anthropic_key = crate::neural::platform_key::save_private_key(
            &keys_dir.join("anthropic.key"),
            "sk-ant-test-multi-surface",
        )
        .expect("save anthropic key");
        let openai_settings =
            crate::neural::platform_key::settings(&openai_key, "gpt-5.4", "default")
                .expect("openai");
        let anthropic_settings = crate::neural::platform_key::settings_for_mode(
            provider::AccessMode::AnthropicApiKey,
            &anthropic_key,
            "claude-sonnet-4-5",
            "default",
        )
        .expect("anthropic");
        let openai_cfg_sha = openai_settings.configuration_sha256().ok();

        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert(
            "openai".to_owned(),
            WorkspaceProviderBinding::PlatformKeyFile { path: openai_key },
        );
        bindings.insert(
            "anthropic".to_owned(),
            WorkspaceProviderBinding::AnthropicKeyFile {
                path: anthropic_key,
            },
        );
        let cfg = Config {
            working_directory: ws_dir.clone(),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: bindings,
        };

        let initial_store = Store::create(&ws_dir, |db| {
            store::write(db, "config", "runtime", 0, &cfg, None)?;
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "multi-surface failover".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;
            let p_openai = Persona {
                id: "p_openai".into(),
                label: "OpenAI Persona".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "active".into(),
                provider: openai_settings.clone(),
            };
            let p_anthropic = Persona {
                id: "p_anthropic".into(),
                label: "Anthropic Sibling".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "active".into(),
                provider: anthropic_settings.clone(),
            };
            store::write(db, "persona", "p_openai", 0, &p_openai, None)?;
            store::write(db, "persona", "p_anthropic", 0, &p_anthropic, None)?;
            Ok(())
        })
        .expect("create store");
        drop(initial_store);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let err_402 = test_quota_402_error("inv-ms-402");
        let action = rt
            .block_on(async {
                let mut async_store = AsyncStore::open(&ws_dir).await?;
                attempt_direct_wire_quota_failover(
                    &mut async_store,
                    &ws_dir,
                    "w1",
                    "p_openai",
                    "inv-ms-402",
                    "object:0000",
                    openai_cfg_sha.as_deref(),
                    provider::AccessMode::PlatformApiKey,
                    None,
                    &openai_settings.evidence.account_sha256,
                    &err_402,
                    "billing exhausted",
                )
                .await
            })
            .expect("multi-surface failover succeeds");
        assert!(matches!(action, DirectWireFailoverAction::RetryOnNewProvider));

        let verify_store = Store::open(&ws_dir).expect("reopen store");
        let openai_head = store::head(&verify_store.db, "persona", "p_openai")
            .expect("head openai")
            .expect("p_openai exists");
        let anthropic_head = store::head(&verify_store.db, "persona", "p_anthropic")
            .expect("head anthropic")
            .expect("p_anthropic exists");
        let p_openai_after: Persona =
            serde_json::from_value(openai_head.body).expect("decode p_openai");
        assert_eq!(
            p_openai_after.provider.mode,
            provider::AccessMode::AnthropicApiKey
        );
        assert_eq!(openai_head.reference.revision, 2);
        assert_eq!(
            anthropic_head.reference.revision, 1,
            "healthy sibling persona on Anthropic must NOT have its revision bumped/stream cancelled"
        );
    }

    #[test]
    fn elastic_router_configuration_changed_does_not_reset_rejection_auto_pause() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut store = Store::create(tmp.path(), |db| {
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "rejection streak test".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;
            let persona = Persona {
                id: "p1".into(),
                label: "P1".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "active".into(),
                provider: provider::DirectSettings::acp("opencode", "default"),
            };
            store::write(db, "persona", "p1", 0, &persona, None)?;
            let part = Participation {
                persona: "p1".into(),
                work: "w1".into(),
                accepted: true,
                declined: false,
                departure: None,
                closed_by_activity: None,
                continuation: Continuation::Ready {
                    purpose: "test".into(),
                },
                peer_request_cursors: Default::default(),
                peer_publication_bases: Default::default(),
                pending_resume: None,
                cursor: 0,
                turn: 0,
                context: Vec::new(),
                tools: Vec::new(),
                last_judgment: None,
                last_evaluation: None,
                appraisal_use: None,
            };
            store::write(db, "participation", "w1/p1", 0, &part, None)?;
            Ok(())
        })
        .expect("create store");

        let mut last_outcome = None;
        for idx in 0..MAX_SAME_REASON_REJECTION_STREAK {
            if idx == 2 {
                store
                    .transaction(|db| {
                        store::event(
                            db,
                            "w1",
                            "runtime_elastic_router",
                            "p1",
                            "configuration_changed",
                            &json!({"operator": "runtime_elastic_router", "reason": "elastic_rebind:balanced_elastic_spread"}),
                            None,
                        )?;
                        Ok(())
                    })
                    .expect("emit elastic rebind");
            }
            let call_id = format!("call-elastic-rej-{idx}");
            let snap: Snapshot = serde_json::from_value(json!({
                "contract_object": "0".repeat(64),
                "invocation": call_id,
                "persona_revision": 1,
                "participation_revision": 1,
                "work": "w1",
                "actor": "p1",
                "epoch": 0,
                "model": null,
                "cursor": 0,
                "data": {},
                "supplied_references": [],
                "tool_names": [],
                "image_blobs": []
            }))
            .expect("valid snapshot");
            let outcome = store
                .transaction(|db| {
                    let snap_digest = store::put(db, &snap)?;
                    let resp_digest = store::put(db, &json!({"bad": true}))?;
                    db.execute(
                        "INSERT INTO invocations VALUES(?1,'w1','p1','responded',?2,?3,NULL,?4,?4)",
                        params![&snap.invocation, snap_digest, resp_digest, now()],
                    )?;
                    reject_tx(db, &snap, "schema validation failed on decision body")
                })
                .expect("reject_tx succeeds")
                .expect("outcome returned");
            last_outcome = Some(outcome);
        }

        let final_outcome = last_outcome.expect("final outcome");
        assert_eq!(
            final_outcome.same_reason_streak,
            MAX_SAME_REASON_REJECTION_STREAK
        );
        assert!(
            final_outcome.auto_paused,
            "runtime_elastic_router configuration_changed must not reset rejection auto-pause"
        );
    }

    #[tokio::test]
    async fn priority_sem_tier3_fairness_aging_prevents_starvation() {
        let sem = Arc::new(PrioritySemaphore::new(1));
        let initial = sem.acquire_fair(DISPATCH_TIER_READY, 0, 0, Some("holder")).await;
        let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

        let spawn_waiter = |label: &'static str, tier: u8, wave: u64| {
            let sem_c = Arc::clone(&sem);
            let order_c = Arc::clone(&order);
            tokio::spawn(async move {
                let guard = sem_c.acquire_fair(tier, wave, 0, Some(label)).await;
                order_c
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(label);
                drop(guard);
            })
        };

        let h1 = spawn_waiter("tier2-a", DISPATCH_TIER_READY, 0);
        let h2 = spawn_waiter("tier2-b", DISPATCH_TIER_READY, 1);
        let h3 = spawn_waiter("tier2-c", DISPATCH_TIER_READY, 2);
        let h_bg = spawn_waiter("tier3-assess", DISPATCH_TIER_BACKGROUND, 0);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sem.waiter_count() < 4 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for 4 semaphore waiters"
            );
            tokio::task::yield_now().await;
        }

        drop(initial);
        let _ = tokio::join!(h1, h2, h3, h_bg);

        let recorded = order.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(recorded.len(), 4);
        assert_eq!(
            recorded[2], "tier3-assess",
            "Tier-3 background probe must be admitted after tier2_streak >= 2 before starving behind 3rd Tier-2 waiter; order={recorded:?}"
        );
    }

    #[test]
    fn blinded_assessment_preview_strips_unblinding_while_preserving_db_record() {
        let full_body = json!({
            "owner": "alice",
            "candidate": "candidate:cand-1@1",
            "completed": true,
            "format": "matched-behavior-v3",
            "observations": [{
                "probe": {"situation": "test"},
                "unblinding": {
                    "scheme": "blind-twin-shuffle-v1",
                    "arms": {"Arm A": "candidate", "Arm B": "active"}
                },
                "arms": [
                    {
                        "blind_label": "Arm A",
                        "arm": "candidate",
                        "model": "digest-cand",
                        "evaluation": {"outputs": {}},
                        "invocation": "probe-1",
                        "receipt": "object:rcpt-1",
                        "response": {"choice": "A"},
                        "state": "probe_complete"
                    },
                    {
                        "blind_label": "Arm B",
                        "arm": "active",
                        "model": "digest-active",
                        "evaluation": {"outputs": {}},
                        "invocation": "probe-2",
                        "receipt": "object:rcpt-2",
                        "response": {"choice": "B"},
                        "state": "probe_complete"
                    }
                ]
            }]
        });

        let preview = blinded_assessment_preview(&full_body);
        assert_eq!(preview["blind_review_view"], json!(true));
        assert_eq!(preview["completed"], json!(true));
        let case = &preview["observations"][0];
        assert!(case.get("unblinding").is_none(), "inline preview must strip unblinding");
        for arm in case["arms"].as_array().expect("arms array") {
            assert!(arm.get("blind_label").is_some());
            assert!(arm.get("response").is_some());
            for stripped in ["arm", "model", "evaluation", "invocation", "receipt"] {
                assert!(
                    arm.get(stripped).is_none(),
                    "inline preview arm must strip {stripped}: {arm}"
                );
            }
        }
        // Full record remains untouched for DB storage / assessment::verify().
        assert!(full_body["observations"][0].get("unblinding").is_some());
        assert_eq!(full_body["observations"][0]["arms"][0]["arm"], json!("candidate"));
    }

    #[test]
    fn development_due_wake_wakes_once_and_respects_per_epoch_cooldown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now_ts = now();
        let due_at = now_ts - 30;
        let mut store = Store::create(dir.path(), |db| {
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "test need".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;
            let persona = Persona {
                id: "alice".into(),
                label: "Alice".into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: Some("model-e1".into()),
                epoch: 1,
                lifecycle: "active".into(),
                provider: provider::DirectSettings::acp("opencode", "default"),
            };
            store::write(db, "persona", "alice", 0, &persona, None)?;
            let part = Participation {
                persona: "alice".into(),
                work: "w1".into(),
                accepted: true,
                declined: false,
                departure: None,
                closed_by_activity: None,
                continuation: Continuation::Wait {
                    reason: "idle".into(),
                    wake_at_unix: None,
                    on_events: vec!["user_message".into()],
                    on_peer_settled: Vec::new(),
                    on_peer_publication: Vec::new(),
                },
                peer_request_cursors: Default::default(),
                peer_publication_bases: Default::default(),
                pending_resume: None,
                cursor: 0,
                turn: 1,
                context: Vec::new(),
                tools: Vec::new(),
                last_judgment: None,
                last_evaluation: None,
                appraisal_use: None,
            };
            store::write(db, "participation", "w1/alice", 0, &part, None)?;
            store::write(
                db,
                "development",
                "q-due-1",
                0,
                &json!({
                    "owner": "alice",
                    "origin_work": "w1",
                    "adoptions": [],
                    "revisit_after_event": 0,
                    "interpretation": {
                        "question": "Revisit time-due question",
                        "disposition": "awaiting_evidence",
                        "revisit": {
                            "condition": "Check after deadline",
                            "at_unix": due_at,
                            "work": "w1"
                        }
                    }
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");

        let part: Participation =
            serde_json::from_value(store::required(&store.db, "participation", "w1/alice").expect("part").body)
                .expect("decode part");
        let wake_before = development_due_wake(&store.db, &part, now_ts).expect("dev wake");
        assert!(wake_before.due_now, "due_by_time development item must wake waiting participation");
        assert!(
            continuation_admissible(&store.db, "w1", "alice").expect("admissible"),
            "continuation_admissible must allow due development wake"
        );

        // Simulate an accepted decision at `now_ts` in the same epoch without clearing the item:
        // per-epoch cooldown must prevent immediate re-waking (no spin loop).
        store
            .transaction(|db| {
                let snap: Snapshot = serde_json::from_value(json!({
                    "contract_object": "0".repeat(64),
                    "invocation": "call-ignored-dev",
                    "persona_revision": 1,
                    "participation_revision": 1,
                    "work": "w1",
                    "actor": "alice",
                    "epoch": 1,
                    "model": "model-e1",
                    "cursor": 0,
                    "observation_through": 0,
                    "data": {},
                    "supplied_references": [],
                    "tool_names": [],
                    "image_blobs": []
                }))?;
                let snap_digest = store::put(db, &snap)?;
                let resp_digest = store::put(db, &json!({}))?;
                db.execute(
                    "INSERT INTO invocations VALUES('call-ignored-dev','w1','alice','accepted',?1,?2,NULL,?3,?3)",
                    params![snap_digest, resp_digest, now_ts],
                )?;
                Ok(())
            })
            .expect("record accepted decision");

        let wake_cooldown = development_due_wake(&store.db, &part, now_ts + 5).expect("cooldown");
        assert!(
            !wake_cooldown.due_now,
            "per-epoch cooldown must prevent spinning right after a turn"
        );
        let wake_after_cooldown = development_due_wake(
            &store.db,
            &part,
            now_ts + DEVELOPMENT_DUE_WAKE_COOLDOWN_SECS,
        )
        .expect("after cooldown");
        assert!(
            wake_after_cooldown.due_now,
            "waiting participation should wake again after cooldown elapses"
        );
    }

    #[test]
    fn provider_failure_friction_kind_restricts_transient_429_and_blanket_400() {
        use super::super::homeostasis::FrictionKind;

        let make_direct_err = |status: u16, diag: Option<provider::HttpErrorDiagnostic>| {
            let mut err = test_acp_provider_attempt_error(Some(status), json!({}));
            if let provider::ProviderError::Attempt { receipt, .. } = &mut err {
                receipt.audit.transport_profile =
                    provider::AccessMode::PlatformApiKey.profile().to_owned();
                receipt.stream_progress = None;
                receipt.http_diagnostic = diag;
            }
            err
        };

        // Transient DirectWire 429 (non-hard-quota, non-ACP) must NOT emit QuotaExhausted.
        let mut transient_diag = diag_with_resets(None, None);
        transient_diag.error_type = Some("rate_limit_error");
        transient_diag.error_code = Some("rate_limit_exceeded");
        transient_diag.message = Some("Rate limit exceeded; please retry shortly".to_owned());
        transient_diag.retry_delay_secs = Some(3);
        assert_eq!(
            provider_failure_friction_kind(&make_direct_err(429, Some(transient_diag))),
            None
        );

        // Blanket HTTP 400 without explicit capability diagnostic must NOT emit UnsupportedCapability.
        assert_eq!(
            provider_failure_friction_kind(&make_direct_err(400, None)),
            None
        );

        // Explicit unsupported_parameter capability error MUST emit UnsupportedCapability.
        let mut cap_diag = diag_with_resets(None, None);
        cap_diag.error_type = Some("invalid_request_error");
        cap_diag.error_code = Some("unsupported_parameter");
        cap_diag.message = Some("Unsupported parameter: reasoning_effort".to_owned());
        cap_diag.unsupported_parameter = Some("reasoning_effort");
        assert_eq!(
            provider_failure_friction_kind(&make_direct_err(400, Some(cap_diag))),
            Some(FrictionKind::UnsupportedCapability)
        );
    }
}
