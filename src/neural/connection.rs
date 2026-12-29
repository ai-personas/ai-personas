//! Change the credential source of a saved workspace without changing its work.
use super::{
    failure, platform_key, protocol::Persona, runner::{AuthRoute, Config, RunnerLock},
    store::{self, Store}, Result,
};
use crate::provider::{AccessMode, CredentialReference};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const DEFAULT_OPENAI_MODEL: &str = "gpt-5.4";
const DEFAULT_OPENROUTER_MODEL: &str = "openai/gpt-5.4";
const DEFAULT_CODEX_EFFORT: &str = "medium";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";
const DEFAULT_LOCAL_LLM_ENDPOINT: &str = "http://127.0.0.1:18080/v1";
const DEFAULT_COLAB_ENDPOINT: &str = "http://127.0.0.1:18081/v1";
const DEFAULT_COLAB_FALLBACK_MODEL: &str =
    crate::colab_cli::accelerators::DEFAULT_T4_AUTO_GGUF_MODEL_ID;
const DEFAULT_ACP_MODEL: &str = "default";

#[derive(Clone, Debug)]
pub(super) enum Route {
    Codex(AuthRoute),
    PlatformKeyFile(PathBuf),
    OpenRouterKeyFile(PathBuf),
    AnthropicKeyFile(PathBuf),
    GeminiKeyFile(PathBuf),
    RemoteEndpoint {
        config: crate::neural::runner::WorkspaceRemoteEndpointConfig,
        model: Option<String>,
    },
    ProviderConfig(Box<crate::provider::DirectSettings>),
    LocalLlm {
        config: crate::local_llm::WorkspaceLocalLlmConfig,
        model: Option<String>,
    },
    ColabCli {
        endpoint_base: String,
        accelerator: crate::colab_cli::accelerators::ColabAccelerator,
        high_mem: bool,
        engine: crate::colab_cli::accelerators::ColabServingEngine,
        auth_mode: crate::colab_cli::accelerators::ColabAuthMode,
        session_name: Option<String>,
        colab_binary: Option<String>,
        hf_repo: Option<String>,
        hf_file: Option<String>,
        auto_stop_on_exit: bool,
        allow_low_tier_fallback: bool,
        model: Option<String>,
    },
    Acp {
        agent: Option<String>,
        model: Option<String>,
    },
}

#[cfg(test)]
pub(super) fn route_from_config(cfg: &Config) -> Option<Route> {
    if let Some(acp) = &cfg.acp_cli {
        return Some(Route::Acp {
            agent: acp.agent.clone(),
            model: acp.model.clone(),
        });
    }
    if let Some(colab) = &cfg.colab_cli {
        return Some(Route::ColabCli {
            endpoint_base: colab.endpoint_base.clone(),
            accelerator: colab.accelerator,
            high_mem: colab.high_mem,
            engine: colab.engine,
            auth_mode: colab.auth_mode,
            session_name: colab.session_name.clone(),
            colab_binary: colab.colab_binary.clone(),
            hf_repo: colab.hf_repo.clone(),
            hf_file: colab.hf_file.clone(),
            auto_stop_on_exit: colab.auto_stop_on_exit,
            allow_low_tier_fallback: colab.allow_low_tier_fallback,
            model: None,
        });
    }
    if let Some(local) = &cfg.local_llm {
        return Some(Route::LocalLlm {
            config: local.clone(),
            model: None,
        });
    }
    if let Some(remote) = &cfg.remote_endpoint {
        return Some(Route::RemoteEndpoint {
            config: remote.clone(),
            model: None,
        });
    }
    if let Some(path) = &cfg.gemini_key_file {
        return Some(Route::GeminiKeyFile(path.clone()));
    }
    if let Some(path) = &cfg.anthropic_key_file {
        return Some(Route::AnthropicKeyFile(path.clone()));
    }
    if let Some(path) = &cfg.openrouter_key_file {
        return Some(Route::OpenRouterKeyFile(path.clone()));
    }
    if let Some(path) = &cfg.platform_key_file {
        return Some(Route::PlatformKeyFile(path.clone()));
    }
    cfg.auth_route.clone().map(Route::Codex)
}

pub(super) fn validate_ollama_model_tag(tag: &str) -> std::result::Result<(), String> {
    let trimmed = tag.trim();
    if tag.is_empty()
        || tag != trimmed
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || trimmed.starts_with('.')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.starts_with(':')
        || trimmed.ends_with(':')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("::")
        || trimmed.split('/').any(|s| s.is_empty() || s == "." || s == "..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
    {
        return Err(format!(
            "Invalid Ollama model tag '{tag}'. Expected an Ollama tag (e.g. qwen2.5:7b) or Hugging Face owner/repo."
        ));
    }
    Ok(())
}

fn is_hf_model_slug(model: &str) -> bool {
    let trimmed = model.trim();
    trimmed.len() >= 3 && trimmed.as_bytes()[..3].eq_ignore_ascii_case(b"hf/")
}

fn looks_like_cloud_model_slug(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return true;
    }
    if is_hf_model_slug(trimmed) {
        return false;
    }
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        return false;
    }
    let base = trimmed.split(':').next().unwrap_or(trimmed);
    if base.ends_with(".gguf")
        || base.ends_with("-gguf")
        || base.ends_with("_gguf")
        || base.ends_with("-awq")
        || base.ends_with("_awq")
        || base.ends_with("-gptq")
        || base.ends_with("_gptq")
        || base.ends_with("-fp8")
        || base.ends_with("_fp8")
        || base.ends_with("-bnb")
        || base.ends_with("_bnb")
        || base.contains("-bnb-")
    {
        return false;
    }
    trimmed.starts_with("gpt-")
        || trimmed.starts_with("chatgpt-")
        || trimmed.starts_with("codex-")
        || trimmed == "o1"
        || trimmed.starts_with("o1-")
        || trimmed == "o3"
        || trimmed.starts_with("o3-")
        || trimmed == "o4"
        || trimmed.starts_with("o4-")
        || trimmed.starts_with("claude-")
        || trimmed.starts_with("gemini-")
        || trimmed.starts_with("openai/")
        || trimmed.starts_with("anthropic/")
        || trimmed.starts_with("google/")
        || trimmed.starts_with("deepseek/")
        || trimmed.starts_with("x-ai/")
        || trimmed.starts_with("mistralai/")
        || trimmed.starts_with("meta-llama/")
        || trimmed.starts_with("qwen/")
        || trimmed.starts_with("cohere/")
        || trimmed.starts_with("openrouter/")
}

fn default_cloud_model(mode: AccessMode) -> Option<&'static str> {
    match mode {
        AccessMode::ChatgptOAuth | AccessMode::PlatformApiKey => Some(DEFAULT_OPENAI_MODEL),
        AccessMode::OpenRouterApiKey => Some(DEFAULT_OPENROUTER_MODEL),
        AccessMode::GeminiApiKey => Some(DEFAULT_GEMINI_MODEL),
        AccessMode::AnthropicApiKey => Some(DEFAULT_ANTHROPIC_MODEL),
        _ => None,
    }
}

fn resolve_target_model<'a>(
    target_mode: AccessMode,
    previous_mode: AccessMode,
    current_model: &'a str,
    override_model: Option<&'a str>,
    live_local_model: Option<&'a str>,
) -> &'a str {
    if let Some(explicit) = override_model {
        return explicit;
    }
    let trimmed = current_model.trim();
    if target_mode == AccessMode::Acp {
        if previous_mode == AccessMode::Acp && !trimmed.is_empty() {
            return trimmed;
        }
        return DEFAULT_ACP_MODEL;
    }
    if matches!(target_mode, AccessMode::LocalLlm | AccessMode::ColabCli) {
        if let Some(live) = live_local_model {
            if previous_mode != target_mode || looks_like_cloud_model_slug(trimmed) {
                return live;
            }
        }
        return trimmed;
    }
    if matches!(
        previous_mode,
        AccessMode::LocalLlm
            | AccessMode::ColabCli
            | AccessMode::RemoteEndpoint
            | AccessMode::Acp
    ) {
        if let Some(default_model) = default_cloud_model(target_mode) {
            return default_model;
        }
    }
    trimmed
}

fn resolve_target_effort<'a>(
    target_mode: AccessMode,
    current_effort: &'a str,
    override_effort: Option<&'a str>,
) -> &'a str {
    if let Some(explicit) = override_effort {
        return explicit;
    }
    match target_mode {
        AccessMode::LocalLlm | AccessMode::ColabCli | AccessMode::Acp => "default",
        AccessMode::ChatgptOAuth => {
            let trimmed = current_effort.trim();
            if trimmed.is_empty() || trimmed == "default" {
                DEFAULT_CODEX_EFFORT
            } else {
                trimmed
            }
        }
        AccessMode::OpenRouterApiKey => {
            let trimmed = current_effort.trim();
            if matches!(trimmed, "default" | "low" | "medium" | "high") {
                trimmed
            } else {
                "default"
            }
        }
        _ => {
            let trimmed = current_effort.trim();
            if trimmed.is_empty() {
                "default"
            } else {
                trimmed
            }
        }
    }
}

fn trimmed_nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn override_applies(
    overrides: &super::cli::ConnectionModelOverride,
    persona_id: &str,
) -> bool {
    overrides.personas.is_empty() || overrides.personas.iter().any(|id| id == persona_id)
}

pub(super) async fn change(root: &Path, operator: &str, route: Route) -> Result<Value> {
    change_with_overrides(root, operator, route, None).await
}

pub(super) async fn change_with_overrides(
    root: &Path,
    operator: &str,
    route: Route,
    overrides: Option<&super::cli::ConnectionModelOverride>,
) -> Result<Value> {
    let (root, operator) = (root.to_owned(), operator.to_owned());
    let overrides = overrides.cloned();
    tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&root)?;
        let lock = RunnerLock::acquire(&store.root)?;
        bind_locked(&mut store, &lock, &operator, route, overrides.as_ref())
    })
    .await?
}

pub(super) async fn change_with_lock(
    _root: &Path,
    store: &mut Store,
    lock: &RunnerLock,
    operator: &str,
    route: Route,
    overrides: Option<&super::cli::ConnectionModelOverride>,
) -> Result<Value> {
    bind_locked(store, lock, operator, route, overrides)
}

pub(super) async fn connect_acp(
    root: &Path,
    operator: &str,
    agent: Option<String>,
    model: Option<String>,
    overrides: Option<&super::cli::ConnectionModelOverride>,
) -> Result<Value> {
    let clean_agent = agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let clean_model = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    change_with_overrides(
        root,
        operator,
        Route::Acp {
            agent: clean_agent,
            model: clean_model,
        },
        overrides,
    )
    .await
}

struct FailoverAuditContext<'a> {
    failed_invocation: &'a str,
    failed_receipt: &'a str,
    resets_at_unix: Option<u64>,
    target_pool_id: &'a str,
    target_surface: &'a str,
    failover_event_work: Option<&'a str>,
}

struct RebindAuditMeta<'a> {
    operator: &'a str,
    default_reason: &'a str,
    failover_context: Option<FailoverAuditContext<'a>>,
}

#[derive(Clone, Debug)]
pub(crate) struct DirectWireFailoverOutcome {
    pub(crate) pool_id: String,
    pub(crate) surface: String,
    pub(crate) workspace_connection: &'static str,
    pub(crate) mode: AccessMode,
    pub(crate) transport_profile: String,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) account_sha256: String,
    pub(crate) configuration_sha256: String,
    pub(crate) personas_changed: usize,
    pub(crate) detail: Value,
}

fn bind_locked(
    store: &mut Store,
    lock: &RunnerLock,
    operator: &str,
    route: Route,
    overrides: Option<&super::cli::ConnectionModelOverride>,
) -> Result<Value> {
    // Switching provider connections/instances/models is an infrastructure action
    // decoupled from persona runs. Since `RunnerLock` is held, no runner is active;
    // transparently reconcile any interrupted orphan invocations from a prior crashed
    // or stopped run (Lane C recovery) without blocking on pending local effects.
    super::runner::recover_orphans(store, lock)?;
    let (result, _, _, _) = bind_route_inner(
        store,
        route,
        overrides,
        RebindAuditMeta {
            operator,
            default_reason: "Workspace provider/connection change",
            failover_context: None,
        },
    )?;
    Ok(result)
}

fn persona_matches_bound_route(
    persona: &Persona,
    bound: &crate::provider::DirectSettings,
) -> bool {
    persona.provider.mode == bound.mode
        && persona.provider.model == bound.model
        && persona.provider.effort == bound.effort
        && persona.provider.custom_headers == bound.custom_headers
        && persona.provider.evidence.account_sha256 == bound.evidence.account_sha256
        && persona.provider.acp_agent == bound.acp_agent
        && persona.provider.endpoint_url == bound.endpoint_url
}

fn config_routes_equal_exact(a: &Config, b: &Config) -> bool {
    a.auth_route == b.auth_route
        && a.platform_key_file == b.platform_key_file
        && a.openrouter_key_file == b.openrouter_key_file
        && a.anthropic_key_file == b.anthropic_key_file
        && a.gemini_key_file == b.gemini_key_file
        && a.remote_endpoint == b.remote_endpoint
        && a.local_llm == b.local_llm
        && a.colab_cli == b.colab_cli
        && a.acp_cli == b.acp_cli
}

fn config_provider_routes_equivalent(a: &Config, b: &Config) -> bool {
    let same_remote_endpoint = match (&a.remote_endpoint, &b.remote_endpoint) {
        (Some(prev), Some(next)) => {
            let same_base = crate::provider::capability_probe::normalize_remote_endpoint_base(
                &prev.endpoint_base,
            )
            .ok()
            .as_deref()
                == Some(next.endpoint_base.as_str())
                || prev.endpoint_base == next.endpoint_base;
            same_base
                && prev.key_file == next.key_file
                && prev.api_key_env == next.api_key_env
                && prev.custom_headers == next.custom_headers
        }
        (None, None) => true,
        _ => false,
    };
    let same_local_endpoint = match (&a.local_llm, &b.local_llm) {
        (Some(prev), Some(next)) => {
            crate::local_llm::normalize_loopback_endpoint_base(&prev.endpoint_base)
                .ok()
                .as_deref()
                == Some(next.endpoint_base.as_str())
                || prev.endpoint_base == next.endpoint_base
        }
        (None, None) => true,
        _ => false,
    };
    let same_colab_endpoint = match (&a.colab_cli, &b.colab_cli) {
        (Some(prev), Some(next)) => {
            crate::colab_cli::normalize_colab_endpoint_base(&prev.endpoint_base)
                .ok()
                .as_deref()
                == Some(next.endpoint_base.as_str())
                || prev.endpoint_base == next.endpoint_base
        }
        (None, None) => true,
        _ => false,
    };
    a.auth_route == b.auth_route
        && a.platform_key_file == b.platform_key_file
        && a.openrouter_key_file == b.openrouter_key_file
        && a.anthropic_key_file == b.anthropic_key_file
        && a.gemini_key_file == b.gemini_key_file
        && same_remote_endpoint
        && same_local_endpoint
        && same_colab_endpoint
        && a.acp_cli == b.acp_cli
}

fn apply_config_route(target: &mut Config, source: &Config) {
    target.auth_route = source.auth_route.clone();
    target.platform_key_file = source.platform_key_file.clone();
    target.openrouter_key_file = source.openrouter_key_file.clone();
    target.anthropic_key_file = source.anthropic_key_file.clone();
    target.gemini_key_file = source.gemini_key_file.clone();
    target.remote_endpoint = source.remote_endpoint.clone();
    target.local_llm = source.local_llm.clone();
    target.colab_cli = source.colab_cli.clone();
    target.acp_cli = source.acp_cli.clone();
}

fn resolve_enabled_acp_brain_agent_with_registry(
    registry: Option<&crate::fabric::FabricRegistry>,
    preferred: Option<&str>,
) -> Option<crate::protocol::acp::AcpAgentDescriptor> {
    let installed = crate::provider::acp::list_installed_acp_brain_agents();
    let enabled: Vec<_> = installed
        .into_iter()
        .filter(|desc| {
            !registry.is_some_and(|reg| reg.is_surface_explicitly_disabled(&desc.id))
        })
        .collect();
    crate::provider::acp::resolve_acp_brain_agent_from(&enabled, preferred)
}

fn resolve_enabled_acp_brain_agent(
    preferred: Option<&str>,
) -> Option<crate::protocol::acp::AcpAgentDescriptor> {
    let registry = crate::fabric::FabricRegistry::open_default().ok();
    resolve_enabled_acp_brain_agent_with_registry(registry.as_ref(), preferred)
}

fn bind_route_inner(
    store: &mut Store,
    route: Route,
    overrides: Option<&super::cli::ConnectionModelOverride>,
    meta: RebindAuditMeta<'_>,
) -> Result<(Value, crate::provider::DirectSettings, &'static str, usize)> {
    let operator = meta.operator;
    let prior = store::required(&store.db, "config", "runtime")?;
    let cfg: Config = serde_json::from_value(prior.body)?;
    let mut active_personas: Vec<Persona> = Vec::new();
    for rec in store::list(&store.db, "persona")? {
        let p: Persona = serde_json::from_value(rec.body)?;
        if p.lifecycle != "retired" {
            active_personas.push(p);
        }
    }
    let first = active_personas
        .first()
        .cloned()
        .ok_or_else(|| failure("This workspace has no non-retired personas"))?;
    let (first_mode, model, effort) = (
        first.provider.mode,
        &first.provider.model,
        &first.provider.effort,
    );
    let (first_ov_model, first_ov_effort) = overrides
        .filter(|ov| override_applies(ov, &first.id))
        .map(|ov| {
            (
                trimmed_nonempty(ov.model.as_deref()),
                trimmed_nonempty(ov.effort.as_deref()),
            )
        })
        .unwrap_or((None, None));
    // Resolve and bind the chosen credential once. The database only receives
    // its route and account-bound settings, never key bytes or an OAuth bearer.
    let mut route_override_model: Option<String> = None;
    let mut route_override_effort: Option<String> = None;
    let mut live_local_model: Option<String> = None;
    struct SelectedConfigRoute {
        name: &'static str,
        auth_route: Option<AuthRoute>,
        platform_key_file: Option<PathBuf>,
        openrouter_key_file: Option<PathBuf>,
        anthropic_key_file: Option<PathBuf>,
        gemini_key_file: Option<PathBuf>,
        remote_endpoint: Option<crate::neural::runner::WorkspaceRemoteEndpointConfig>,
        local_llm: Option<crate::local_llm::WorkspaceLocalLlmConfig>,
        colab_cli: Option<crate::colab_cli::WorkspaceColabConfig>,
        acp_cli: Option<crate::neural::runner::WorkspaceAcpConfig>,
        bound: crate::provider::DirectSettings,
    }
    let selected = match route {
        Route::Codex(route) => {
            let route = route.canonical()?;
            let selected_model = resolve_target_model(
                AccessMode::ChatgptOAuth,
                first_mode,
                model,
                first_ov_model,
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::ChatgptOAuth, effort, first_ov_effort);
            let bound = route.settings(selected_model, selected_effort)?;
            SelectedConfigRoute {
                name: "codex_oauth",
                auth_route: Some(route),
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::PlatformKeyFile(path) => {
            let path = platform_key::canonical(&path, &cfg.working_directory)?;
            let selected_model = resolve_target_model(
                AccessMode::PlatformApiKey,
                first_mode,
                model,
                first_ov_model,
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::PlatformApiKey, effort, first_ov_effort);
            let bound = platform_key::settings(&path, selected_model, selected_effort)?;
            SelectedConfigRoute {
                name: "platform_key_file",
                auth_route: None,
                platform_key_file: Some(path),
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::OpenRouterKeyFile(path) => {
            let path = platform_key::canonical(&path, &cfg.working_directory)?;
            let selected_model = resolve_target_model(
                AccessMode::OpenRouterApiKey,
                first_mode,
                model,
                first_ov_model,
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::OpenRouterApiKey, effort, first_ov_effort);
            let bound = platform_key::settings_for_mode(
                AccessMode::OpenRouterApiKey,
                &path,
                selected_model,
                selected_effort,
            )?;
            SelectedConfigRoute {
                name: "openrouter_key_file",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: Some(path),
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::AnthropicKeyFile(path) => {
            let path = platform_key::canonical(&path, &cfg.working_directory)?;
            let selected_model = resolve_target_model(
                AccessMode::AnthropicApiKey,
                first_mode,
                model,
                first_ov_model,
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::AnthropicApiKey, effort, first_ov_effort);
            let bound = platform_key::settings_for_mode(
                AccessMode::AnthropicApiKey,
                &path,
                selected_model,
                selected_effort,
            )?;
            SelectedConfigRoute {
                name: "anthropic_key_file",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: Some(path),
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::GeminiKeyFile(path) => {
            let path = platform_key::canonical(&path, &cfg.working_directory)?;
            let selected_model = resolve_target_model(
                AccessMode::GeminiApiKey,
                first_mode,
                model,
                first_ov_model,
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::GeminiApiKey, effort, first_ov_effort);
            let bound = platform_key::settings_for_mode(
                AccessMode::GeminiApiKey,
                &path,
                selected_model,
                selected_effort,
            )?;
            SelectedConfigRoute {
                name: "gemini_key_file",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: Some(path),
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::RemoteEndpoint {
            mut config,
            model: chosen_model,
        } => {
            config.endpoint_base =
                crate::provider::capability_probe::normalize_remote_endpoint_base(
                    &config.endpoint_base,
                )
                .map_err(failure)?;
            config.api_key_env = config
                .api_key_env
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            if config.key_file.is_some() && config.api_key_env.is_some() {
                return Err(failure(
                    "Remote endpoint configuration cannot specify both key_file and api_key_env",
                ));
            }
            if let Some(path) = config.key_file {
                config.key_file = Some(platform_key::canonical(&path, &cfg.working_directory)?);
            }
            route_override_model = chosen_model
                .map(|m| m.trim().to_owned())
                .filter(|s| !s.is_empty());
            let selected_model = resolve_target_model(
                AccessMode::RemoteEndpoint,
                first_mode,
                model,
                first_ov_model.or(route_override_model.as_deref()),
                None,
            );
            let selected_effort =
                resolve_target_effort(AccessMode::RemoteEndpoint, effort, first_ov_effort);
            let bound = if let Some(path) = config.key_file.as_deref() {
                platform_key::settings_for_remote_endpoint(
                    &config.endpoint_base,
                    path,
                    selected_model,
                    selected_effort,
                    config.custom_headers.clone(),
                )?
            } else if let Some(env_name) = config.api_key_env.as_deref() {
                let value = env_var_nonempty(env_name)
                    .ok_or_else(|| failure(format!("Environment variable {env_name} is not set")))?;
                let account_sha256 = crate::store::sha256_bytes(value.as_bytes());
                crate::provider::DirectSettings::remote_endpoint(
                    &config.endpoint_base,
                    selected_model,
                    selected_effort,
                    Some(env_name),
                    Some(&account_sha256),
                    config.custom_headers.clone(),
                )?
            } else {
                crate::provider::DirectSettings::remote_endpoint(
                    &config.endpoint_base,
                    selected_model,
                    selected_effort,
                    None,
                    None,
                    config.custom_headers.clone(),
                )?
            };
            SelectedConfigRoute {
                name: "remote_endpoint",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: Some(config),
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::ProviderConfig(settings) => {
            settings.validate()?;
            route_override_model = Some(settings.model.clone());
            route_override_effort = Some(settings.effort.clone());
            SelectedConfigRoute {
                name: "provider_config",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: None,
                bound: *settings,
            }
        }
        Route::LocalLlm { mut config, model: chosen_model } => {
            config.normalize();
            config.endpoint_base =
                crate::local_llm::normalize_loopback_endpoint_base(&config.endpoint_base)
                    .map_err(failure)?;
            route_override_model = chosen_model
                .map(|m| m.trim().to_owned())
                .filter(|s| !s.is_empty());
            if route_override_model.is_none() {
                live_local_model = crate::local_llm::load_live_server_state()
                    .filter(|s| {
                        crate::local_llm::endpoint_matches_managed(s, &config.endpoint_base)
                    })
                    .map(|s| s.model_id)
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty());
            }
            let selected_model = resolve_target_model(
                AccessMode::LocalLlm,
                first_mode,
                model,
                first_ov_model.or(route_override_model.as_deref()),
                live_local_model.as_deref(),
            );
            let selected_effort =
                resolve_target_effort(AccessMode::LocalLlm, effort, first_ov_effort);
            let bound = crate::provider::DirectSettings::local_llm(
                &config.endpoint_base,
                selected_model,
                selected_effort,
            )?;
            SelectedConfigRoute {
                name: "local_llm",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: Some(config),
                colab_cli: None,
                acp_cli: None,
                bound,
            }
        }
        Route::ColabCli {
            endpoint_base,
            accelerator,
            high_mem,
            engine,
            auth_mode,
            session_name,
            colab_binary,
            hf_repo,
            hf_file,
            auto_stop_on_exit,
            allow_low_tier_fallback,
            model: chosen_model,
        } => {
            let mut config = crate::colab_cli::WorkspaceColabConfig {
                endpoint_base,
                accelerator,
                high_mem: high_mem && accelerator.supports_high_mem(),
                engine,
                auth_mode,
                session_name,
                colab_binary,
                hf_repo,
                hf_file,
                auto_stop_on_exit,
                allow_low_tier_fallback,
            };
            config.normalize();
            config.endpoint_base =
                crate::colab_cli::normalize_colab_endpoint_base(&config.endpoint_base)
                    .map_err(failure)?;
            if !config.engine.supports_accelerator(config.accelerator) {
                return Err(failure(format!(
                    "Serving engine '{}' does not support Google Colab {}.",
                    config.engine.label(),
                    config.accelerator.display_label(config.high_mem)
                )));
            }
            if let Some(session) = config.session_name.as_deref() {
                crate::colab_cli::cli_bridge::validate_session_name(session).map_err(failure)?;
            }
            if config.hf_file.is_some() && config.hf_repo.is_none() {
                return Err(failure(
                    "Supply the Hugging Face repository together with the `.gguf` file.",
                ));
            }
            if let Some(repo) = config.hf_repo.as_deref() {
                if config.engine == crate::colab_cli::accelerators::ColabServingEngine::Ollama
                    || (config.engine == crate::colab_cli::accelerators::ColabServingEngine::Auto
                        && config.hf_file.is_none()
                        && crate::colab_cli::looks_like_ollama_tag(repo))
                {
                    validate_ollama_model_tag(repo).map_err(failure)?;
                } else {
                    crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
                }
            }
            if let Some(file) = config.hf_file.as_deref() {
                crate::local_llm::catalog::validate_hf_file(file).map_err(failure)?;
            }
            route_override_model = chosen_model
                .map(|m| m.trim().to_owned())
                .filter(|s| !s.is_empty());
            if route_override_model.is_none() {
                live_local_model = crate::colab_cli::runtime::load_live_colab_state()
                    .filter(|s| {
                        crate::colab_cli::runtime::endpoint_matches_managed(
                            s,
                            &config.endpoint_base,
                        )
                    })
                    .map(|s| s.model_id)
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty())
                    .or_else(|| {
                        config
                            .hf_repo
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    });
            }
            let selected_model = resolve_target_model(
                AccessMode::ColabCli,
                first_mode,
                model,
                first_ov_model.or(route_override_model.as_deref()),
                live_local_model.as_deref(),
            );
            let selected_effort =
                resolve_target_effort(AccessMode::ColabCli, effort, first_ov_effort);
            let bound = crate::provider::DirectSettings::colab_cli(
                &config.endpoint_base,
                selected_model,
                selected_effort,
            )?;
            SelectedConfigRoute {
                name: "colab_cli",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: Some(config),
                acp_cli: None,
                bound,
            }
        }
        Route::Acp {
            agent,
            model: chosen_model,
        } => {
            let requested_agent = agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
            let resolved_desc = resolve_enabled_acp_brain_agent(requested_agent).ok_or_else(|| {
                if let Some(req) = requested_agent {
                    failure(format!(
                        "ACP CLI agent '{req}' is disabled, not installed, or does not support stdio ACP"
                    ))
                } else {
                    failure(
                        "No enabled installed stdio ACP CLI agent found in PATH (supported: opencode, antigravity, gemini_cli, claude-agent-acp, codex-acp)",
                    )
                }
            })?;
            let bound_agent_id = if requested_agent.is_some() {
                resolved_desc.id
            } else {
                "auto".to_owned()
            };
            route_override_model = chosen_model
                .map(|m| m.trim().to_owned())
                .filter(|s| !s.is_empty());
            let selected_model = resolve_target_model(
                AccessMode::Acp,
                first_mode,
                model,
                first_ov_model.or(route_override_model.as_deref()),
                None,
            );
            let bound = crate::provider::DirectSettings::acp(&bound_agent_id, selected_model);
            bound.validate()?;
            let acp_cfg = crate::neural::runner::WorkspaceAcpConfig {
                agent: Some(bound_agent_id),
                model: route_override_model.clone(),
            };
            SelectedConfigRoute {
                name: "acp_cli",
                auth_route: None,
                platform_key_file: None,
                openrouter_key_file: None,
                anthropic_key_file: None,
                gemini_key_file: None,
                remote_endpoint: None,
                local_llm: None,
                colab_cli: None,
                acp_cli: Some(acp_cfg),
                bound,
            }
        }
    };
    let SelectedConfigRoute {
        name,
        auth_route,
        platform_key_file: key_file,
        openrouter_key_file: openrouter_file,
        anthropic_key_file: anthropic_file,
        gemini_key_file: gemini_file,
        remote_endpoint,
        local_llm,
        colab_cli,
        acp_cli,
        bound,
    } = selected;
    let mut target_cfg = cfg.clone();
    target_cfg.auth_route = auth_route;
    target_cfg.platform_key_file = key_file;
    target_cfg.openrouter_key_file = openrouter_file;
    target_cfg.anthropic_key_file = anthropic_file;
    target_cfg.gemini_key_file = gemini_file;
    target_cfg.remote_endpoint = remote_endpoint;
    target_cfg.local_llm = local_llm;
    target_cfg.colab_cli = colab_cli;
    target_cfg.acp_cli = acp_cli;
    target_cfg.validate_route_exclusivity()?;
    let same_config = config_routes_equal_exact(&cfg, &target_cfg);
    let same_provider_route = config_provider_routes_equivalent(&cfg, &target_cfg);
    let all_non_retired_match_bound = active_personas
        .iter()
        .all(|p| persona_matches_bound_route(p, &bound));
    if meta.failover_context.is_some() && all_non_retired_match_bound {
        return Ok((json!({ "changed": false }), bound, name, 0));
    }
    let (result, personas_changed) = store.transaction(|db| {
        let (tx_prior_ref, tx_cfg, tx_same_config, tx_same_provider_route) =
            if meta.failover_context.is_some() {
                let live_prior = store::required(db, "config", "runtime")?;
                let mut live_cfg: Config = serde_json::from_value(live_prior.body)?;
                if live_cfg.auto_direct_wire_failover_disabled
                    || live_cfg.confidential_workspace != cfg.confidential_workspace
                {
                    return Ok((json!({ "changed": false }), 0));
                }
                let live_same_config = config_routes_equal_exact(&live_cfg, &target_cfg);
                let live_same_provider_route =
                    config_provider_routes_equivalent(&live_cfg, &target_cfg);
                apply_config_route(&mut live_cfg, &target_cfg);
                live_cfg.validate_route_exclusivity()?;
                (
                    live_prior.reference,
                    live_cfg,
                    live_same_config,
                    live_same_provider_route,
                )
            } else {
                (
                    prior.reference.clone(),
                    target_cfg.clone(),
                    same_config,
                    same_provider_route,
                )
            };
        let personas = store::list(db, "persona")?;
        let participations = store::list(db, "participation")?;
        if let Some(ov) = overrides {
            for target_id in &ov.personas {
                let Some(found) = personas.iter().find(|r| r.reference.id == *target_id) else {
                    return Err(failure(format!("missing persona:{target_id}")));
                };
                if found.body["lifecycle"].as_str() == Some("retired") {
                    return Err(failure(format!(
                        "Cannot reconfigure retired persona:{target_id}; historical records stay frozen."
                    )));
                }
            }
        }
        if meta.failover_context.is_some() {
            let mut any_non_retired_needs_rebind = false;
            for record in &personas {
                let p: Persona = serde_json::from_value(record.body.clone())?;
                if p.lifecycle != "retired" && !persona_matches_bound_route(&p, &bound) {
                    any_non_retired_needs_rebind = true;
                    break;
                }
            }
            if !any_non_retired_needs_rebind {
                return Ok((json!({ "changed": false }), 0));
            }
        }
        let config = if tx_same_config {
            tx_prior_ref.clone()
        } else {
            store::write(db, "config", "runtime", tx_prior_ref.revision, &tx_cfg, None)?
        };
        let mut changes = Vec::new();
        let mut retired_skipped = Vec::new();
        let mut first_changed_previous: Option<Value> = None;
        for record in personas {
            let mut p: Persona = serde_json::from_value(record.body)?;
            if p.lifecycle == "retired" {
                retired_skipped.push(p.id);
                continue;
            }
            let previous_mode = p.provider.mode;
            let previous_model = p.provider.model.clone();
            let previous_effort = p.provider.effort.clone();
            let previous_transport_profile = p.provider.evidence.transport_profile.clone();
            let previous_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
                crate::secret_hygiene::strip_url_userinfo(raw).unwrap_or_else(|| raw.to_owned())
            });
            let previous_acp_agent = p.provider.acp_agent.clone();
            let previous_account_sha256 = p.provider.evidence.account_sha256.clone();
            let (ov_model, ov_effort) = overrides
                .filter(|ov| override_applies(ov, &p.id))
                .map(|ov| {
                    (
                        trimmed_nonempty(ov.model.as_deref()),
                        trimmed_nonempty(ov.effort.as_deref()),
                    )
                })
                .unwrap_or((None, None));
            let target_model = resolve_target_model(
                bound.mode,
                previous_mode,
                &p.provider.model,
                ov_model.or(route_override_model.as_deref()),
                live_local_model.as_deref(),
            );
            let target_effort = resolve_target_effort(
                bound.mode,
                &p.provider.effort,
                ov_effort.or(route_override_effort.as_deref()),
            );
            let next = bound.selection(target_model, target_effort)?;
            // An ephemeral OAuth expiry refresh alone is not a new connection.
            // A different API key or saved OAuth expiry/binding, however, updates
            // the persona's bound configuration.
            let same_source = if previous_mode == AccessMode::Acp && next.mode == AccessMode::Acp {
                p.provider.acp_agent == next.acp_agent
            } else {
                match (&p.provider.credentials, &next.credentials) {
                    (CredentialReference::EphemeralAuthOnly { grant: a, .. },
                     CredentialReference::EphemeralAuthOnly { grant: b, .. }) => a == b,
                    (CredentialReference::OAuth { grant: g1, token_env: t1, account_env: a1, expires_at_unix: e1 },
                     CredentialReference::OAuth { grant: g2, token_env: t2, account_env: a2, expires_at_unix: e2 }) => {
                        g1 == g2 && t1 == t2 && a1 == a2 && e1 == e2
                    }
                    (CredentialReference::ApiKey { key_env: a, account_env: b },
                     CredentialReference::ApiKey { key_env: c, account_env: d }) => a == c && b == d,
                    _ => false,
                }
            };
            let already_matches_next = previous_mode == next.mode
                && p.provider.model == next.model
                && p.provider.effort == next.effort
                && p.provider.max_output_tokens == next.max_output_tokens
                && p.provider.endpoint_url == next.endpoint_url
                && p.provider.acp_agent == next.acp_agent
                && p.provider.custom_headers == next.custom_headers
                && same_source
                && p.provider.evidence.account_env == next.evidence.account_env
                && p.provider.evidence.account_sha256 == next.evidence.account_sha256;
            if (tx_same_provider_route && already_matches_next)
                || (meta.failover_context.is_some() && persona_matches_bound_route(&p, &bound))
            {
                continue;
            }
            if first_changed_previous.is_none() {
                first_changed_previous = Some(json!({
                    "mode": previous_mode,
                    "transport_profile": previous_transport_profile,
                    "model": previous_model,
                    "effort": previous_effort,
                    "acp_agent": previous_acp_agent,
                    "account_sha256": previous_account_sha256,
                }));
            }
            p.provider = next;
            let source = record.reference;
            let new = store::write(db, "persona", &source.id, source.revision, &p, None)?;
            let selected_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
                crate::secret_hygiene::strip_url_userinfo(raw).unwrap_or_else(|| raw.to_owned())
            });
            let reason = overrides
                .filter(|ov| override_applies(ov, &p.id))
                .map(|ov| ov.reason.trim())
                .filter(|r| !r.is_empty())
                .unwrap_or(meta.default_reason);
            let mut config_record = json!({
                "operator": operator,
                "persona": p.id,
                "reason": reason,
                "workspace_connection": name,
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
                "configuration": new.handle(),
                "character_epoch": p.epoch,
                "character_package": p.model,
                "inference_started": false,
                "stopped_participations_resumed": false,
                "character_weights_unchanged": true,
                "fresh_live_proof_required": true,
            });
            if let Some(fc) = meta.failover_context.as_ref() {
                config_record["failed_invocation"] = json!(fc.failed_invocation);
                config_record["failed_receipt"] = json!(fc.failed_receipt);
                config_record["resets_at_unix"] = json!(fc.resets_at_unix);
                config_record["target_pool_id"] = json!(fc.target_pool_id);
                config_record["target_surface"] = json!(fc.target_surface);
            }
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
                // Append an honest audit event without modifying any participation's
                // continuation or pending_resume (sleeping Stopped participations stay asleep).
                store::event(
                    db,
                    part.body["work"]
                        .as_str()
                        .ok_or_else(|| failure("Missing activity"))?,
                    operator,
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
                    operator,
                    &p.id,
                    "configuration_changed",
                    &config_record,
                    None,
                )?;
            }
            changes.push(json!({
                "persona": p.id,
                "from": source.handle(),
                "to": new.handle(),
                "previous_mode": previous_mode,
                "mode": p.provider.mode,
                "model": p.provider.model,
                "effort": p.provider.effort,
                "stopped_participations_resumed": false,
                "character_weights_unchanged": true,
                "fresh_live_proof_required": true,
            }));
        }
        let personas_changed = changes.len();
        let changed = if meta.failover_context.is_some() {
            personas_changed > 0
        } else {
            !tx_same_config || personas_changed > 0
        };
        let mut result = json!({
            "workspace_connection": name,
            "mode": bound.mode,
            "transport_profile": bound.evidence.transport_profile,
            "prior_config": tx_prior_ref.handle(),
            "config": config.handle(),
            "operator": operator,
            "personas_changed": changes,
            "retired_personas_skipped": retired_skipped,
            "changed": changed,
            "inference_started": false,
            "stopped_participations_resumed": false,
            "character_weights_unchanged": true,
            "fresh_live_proof_required": true,
        });
        if let Some(fc) = meta.failover_context.as_ref() {
            result["reason"] = json!(meta.default_reason);
            result["failed_invocation"] = json!(fc.failed_invocation);
            result["failed_receipt"] = json!(fc.failed_receipt);
            result["resets_at_unix"] = json!(fc.resets_at_unix);
            result["target_pool_id"] = json!(fc.target_pool_id);
            result["target_surface"] = json!(fc.target_surface);
            result["previous"] = first_changed_previous.unwrap_or_else(|| {
                json!({
                    "mode": first_mode,
                    "transport_profile": first.provider.evidence.transport_profile,
                    "model": first.provider.model,
                    "effort": first.provider.effort,
                    "acp_agent": first.provider.acp_agent,
                    "account_sha256": first.provider.evidence.account_sha256,
                })
            });
            result["selected"] = json!({
                "mode": bound.mode,
                "transport_profile": bound.evidence.transport_profile,
                "model": bound.model,
                "effort": bound.effort,
                "acp_agent": bound.acp_agent,
                "account_sha256": bound.evidence.account_sha256,
            });
        }
        if let Some(ov) = overrides {
            result["models_updated"] = json!({
                "model": trimmed_nonempty(ov.model.as_deref()),
                "effort": trimmed_nonempty(ov.effort.as_deref()),
            });
        }
        if result["changed"] == true {
            store::event(db, "", operator, operator, "workspace_connection_changed", &result, None)?;
            if let Some(fc) = meta.failover_context.as_ref() {
                if personas_changed > 0 {
                    if let Some(work_id) = fc.failover_event_work {
                        store::event(db, work_id, operator, "*", "provider_failover", &result, None)?;
                    }
                }
            }
        }
        Ok((result, personas_changed))
    })?;
    Ok((result, bound, name, personas_changed))
}

fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if crate::platform::is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary}.exe"));
            if crate::platform::is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn discover_codex_route() -> Option<AuthRoute> {
    let host_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| host_home.join(".codex"));
    if !codex_home.join("auth.json").is_file() {
        return None;
    }
    let codex_executable = find_executable_on_path("codex").or_else(|| {
        let candidates = [
            host_home.join(".local/bin/codex"),
            host_home.join(".npm-global/bin/codex"),
            PathBuf::from("/usr/local/bin/codex"),
            PathBuf::from("/opt/homebrew/bin/codex"),
        ];
        candidates
            .into_iter()
            .find(|p| crate::platform::is_executable_file(p))
    })?;
    Some(AuthRoute {
        codex_executable,
        host_home,
        codex_home,
    })
}

fn candidate_key_files(filename: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        paths.push(config_home.join("ai-personas/keys").join(filename));
    }
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        paths.push(state_home.join("ai-personas/keys").join(filename));
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        paths.push(home.join(".config/ai-personas/keys").join(filename));
        paths.push(home.join(".local/state/ai-personas/keys").join(filename));
    }
    paths
}

fn find_valid_key_file(mode: AccessMode, filename: &str) -> Option<PathBuf> {
    candidate_key_files(filename)
        .into_iter()
        .find(|path| path.is_file() && platform_key::read_key_for_mode(mode, path).is_ok())
}

fn env_var_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn build_env_direct_settings(
    mode: AccessMode,
    env_name: &str,
    model: &str,
    effort: &str,
) -> Result<crate::provider::DirectSettings> {
    let value = env_var_nonempty(env_name)
        .ok_or_else(|| failure(format!("Environment variable {env_name} is not set")))?;
    let account_sha256 = crate::store::sha256_bytes(value.as_bytes());
    match mode {
        AccessMode::AnthropicApiKey => {
            return Ok(crate::provider::DirectSettings::anthropic_api_key(
                model,
                effort,
                env_name,
                &account_sha256,
            )?);
        }
        AccessMode::GeminiApiKey => {
            return Ok(crate::provider::DirectSettings::gemini_api_key(
                model,
                effort,
                env_name,
                &account_sha256,
            )?);
        }
        _ => {}
    }
    let key_ref = crate::provider::SecretReference {
        env: env_name.to_owned(),
    };
    let settings = crate::provider::DirectSettings {
        mode,
        model: model.to_owned(),
        effort: effort.to_owned(),
        max_output_tokens: None,
        endpoint_url: None,
        acp_agent: None,
        custom_headers: Default::default(),
        credentials: CredentialReference::ApiKey {
            key_env: key_ref.clone(),
            account_env: key_ref.clone(),
        },
        evidence: crate::provider::CapabilityEvidence {
            mode,
            model: model.to_owned(),
            efforts: Default::default(),
            account_env: crate::provider::AccountBindingReference::Environment(key_ref),
            account_sha256,
            transport_profile: mode.profile().to_owned(),
            catalog_evidence_sha256: None,
            structured_output_evidence_sha256: None,
        },
    };
    settings.validate()?;
    Ok(settings)
}

pub(super) struct DiscoveredSubscription {
    pub(super) source: &'static str,
    pub(super) route: Route,
    pub(super) model_override: Option<String>,
}

pub(super) fn discover_logged_in_subscription(
    confidential_workspace: bool,
) -> Option<DiscoveredSubscription> {
    let fabric_reg = crate::fabric::FabricRegistry::open_default().ok();
    let effective_strict = confidential_workspace
        || fabric_reg
            .as_ref()
            .and_then(|reg| reg.get_routing_strategy().ok())
            .unwrap_or_default()
            == crate::fabric::RoutingStrategy::StrictZeroRetention;
    let surface_disabled = |surface: &str| -> bool {
        fabric_reg
            .as_ref()
            .is_some_and(|reg| reg.is_surface_explicitly_disabled(surface))
    };

    if !surface_disabled("colab_cu") {
        let colab_status =
            crate::colab_cli::runtime::probe_colab_server_blocking(DEFAULT_COLAB_ENDPOINT);
        if colab_status.healthy || colab_status.busy_but_alive {
            let live_model = colab_status
                .active_model
                .or_else(|| colab_status.served_models.into_iter().next())
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty());
            let st = colab_status.managed_state;
            return Some(DiscoveredSubscription {
                source: "colab_live_bridge",
                model_override: live_model.clone(),
                route: Route::ColabCli {
                    endpoint_base: DEFAULT_COLAB_ENDPOINT.to_owned(),
                    accelerator: st.as_ref().map(|s| s.accelerator).unwrap_or_default(),
                    high_mem: st.as_ref().is_some_and(|s| s.high_mem),
                    engine: st.as_ref().map(|s| s.engine).unwrap_or_default(),
                    auth_mode: crate::colab_cli::accelerators::ColabAuthMode::OAuth2,
                    session_name: st.as_ref().map(|s| s.colab_session_name.clone()),
                    colab_binary: None,
                    hf_repo: st
                        .as_ref()
                        .map(|s| s.hf_repo.clone())
                        .filter(|r| !r.is_empty()),
                    hf_file: st.and_then(|s| s.hf_file),
                    auto_stop_on_exit: false,
                    allow_low_tier_fallback: false,
                    model: live_model,
                },
            });
        }

        let colab_auth_mode = {
            let oauth_status = crate::colab_cli::cli_bridge::probe_auth(
                None,
                crate::colab_cli::accelerators::ColabAuthMode::OAuth2,
            );
            if oauth_status.is_signed_in() {
                Some(crate::colab_cli::accelerators::ColabAuthMode::OAuth2)
            } else if !matches!(
                oauth_status,
                crate::colab_cli::cli_bridge::ColabAuthStatus::CliMissing { .. }
            ) && crate::colab_cli::cli_bridge::probe_auth(
                None,
                crate::colab_cli::accelerators::ColabAuthMode::Adc,
            )
            .is_signed_in()
            {
                Some(crate::colab_cli::accelerators::ColabAuthMode::Adc)
            } else {
                None
            }
        };
        if let Some(auth_mode) = colab_auth_mode {
            let t4_spec = crate::colab_cli::accelerators::default_t4_gguf_spec();
            let default_model = t4_spec
                .as_ref()
                .map(|s| s.model_id.clone())
                .unwrap_or_else(|| DEFAULT_COLAB_FALLBACK_MODEL.to_owned());
            let (hf_repo, hf_file) = match t4_spec {
                Some(spec) => (Some(spec.hf_repo), Some(spec.hf_file)),
                None => (None, None),
            };
            let source = match auth_mode {
                crate::colab_cli::accelerators::ColabAuthMode::OAuth2 => "colab_oauth2",
                crate::colab_cli::accelerators::ColabAuthMode::Adc => "colab_adc",
            };
            return Some(DiscoveredSubscription {
                source,
                model_override: Some(default_model.clone()),
                route: Route::ColabCli {
                    endpoint_base: DEFAULT_COLAB_ENDPOINT.to_owned(),
                    accelerator: Default::default(),
                    high_mem: false,
                    engine: Default::default(),
                    auth_mode,
                    session_name: Some(crate::colab_cli::DEFAULT_COLAB_SESSION_NAME.to_owned()),
                    colab_binary: None,
                    hf_repo,
                    hf_file,
                    auto_stop_on_exit: false,
                    allow_low_tier_fallback: false,
                    model: Some(default_model),
                },
            });
        }
    }

    if !surface_disabled("local") {
        let local_status =
            crate::local_llm::runtime::probe_server_blocking(DEFAULT_LOCAL_LLM_ENDPOINT);
        if local_status.healthy {
            let live_model = local_status
                .active_model
                .or_else(|| local_status.served_models.into_iter().next())
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty());
            let st = local_status.state;
            return Some(DiscoveredSubscription {
                source: "local_llm_live",
                model_override: live_model.clone(),
                route: Route::LocalLlm {
                    config: crate::local_llm::WorkspaceLocalLlmConfig {
                        endpoint_base: DEFAULT_LOCAL_LLM_ENDPOINT.to_owned(),
                        hf_repo: st
                            .as_ref()
                            .map(|s| s.hf_repo.clone())
                            .filter(|r| !r.is_empty()),
                        hf_file: st.map(|s| s.hf_file).filter(|f| !f.is_empty()),
                    },
                    model: live_model,
                },
            });
        }
    }

    if !effective_strict && !surface_disabled("chatgpt_codex_responses") {
        if let Some(auth_route) = discover_codex_route() {
            return Some(DiscoveredSubscription {
                source: "codex_oauth",
                model_override: Some(DEFAULT_OPENAI_MODEL.to_owned()),
                route: Route::Codex(auth_route),
            });
        }
    }

    if !surface_disabled("platform_api") {
        for fname in ["openai.key", "platform.key"] {
            if let Some(path) = find_valid_key_file(AccessMode::PlatformApiKey, fname) {
                return Some(DiscoveredSubscription {
                    source: "openai_key_file",
                    model_override: Some(DEFAULT_OPENAI_MODEL.to_owned()),
                    route: Route::PlatformKeyFile(path),
                });
            }
        }
        if env_var_nonempty("OPENAI_API_KEY").is_some() {
            if let Ok(settings) = build_env_direct_settings(
                AccessMode::PlatformApiKey,
                "OPENAI_API_KEY",
                DEFAULT_OPENAI_MODEL,
                "default",
            ) {
                return Some(DiscoveredSubscription {
                    source: "openai_api_key_env",
                    model_override: Some(settings.model.clone()),
                    route: Route::ProviderConfig(Box::new(settings)),
                });
            }
        }
    }

    if !surface_disabled("openrouter_api") {
        if let Some(path) = find_valid_key_file(AccessMode::OpenRouterApiKey, "openrouter.key") {
            return Some(DiscoveredSubscription {
                source: "openrouter_key_file",
                model_override: Some(DEFAULT_OPENROUTER_MODEL.to_owned()),
                route: Route::OpenRouterKeyFile(path),
            });
        }
        if env_var_nonempty("OPENROUTER_API_KEY").is_some() {
            if let Ok(settings) = build_env_direct_settings(
                AccessMode::OpenRouterApiKey,
                "OPENROUTER_API_KEY",
                DEFAULT_OPENROUTER_MODEL,
                "default",
            ) {
                return Some(DiscoveredSubscription {
                    source: "openrouter_api_key_env",
                    model_override: Some(settings.model.clone()),
                    route: Route::ProviderConfig(Box::new(settings)),
                });
            }
        }
    }

    if !surface_disabled("gemini_api_credits") {
        for env_name in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
            if env_var_nonempty(env_name).is_some() {
                if let Ok(settings) = build_env_direct_settings(
                    AccessMode::GeminiApiKey,
                    env_name,
                    DEFAULT_GEMINI_MODEL,
                    "default",
                ) {
                    return Some(DiscoveredSubscription {
                        source: "gemini_api_key_env",
                        model_override: Some(settings.model.clone()),
                        route: Route::ProviderConfig(Box::new(settings)),
                    });
                }
            }
        }
        if let Some(path) = find_valid_key_file(AccessMode::GeminiApiKey, "gemini.key") {
            return Some(DiscoveredSubscription {
                source: "gemini_key_file",
                model_override: Some(DEFAULT_GEMINI_MODEL.to_owned()),
                route: Route::GeminiKeyFile(path),
            });
        }
    }

    if !surface_disabled("anthropic_api_key") {
        if env_var_nonempty("ANTHROPIC_API_KEY").is_some() {
            if let Ok(settings) = build_env_direct_settings(
                AccessMode::AnthropicApiKey,
                "ANTHROPIC_API_KEY",
                DEFAULT_ANTHROPIC_MODEL,
                "default",
            ) {
                return Some(DiscoveredSubscription {
                    source: "anthropic_api_key_env",
                    model_override: Some(settings.model.clone()),
                    route: Route::ProviderConfig(Box::new(settings)),
                });
            }
        }
        if let Some(path) = find_valid_key_file(AccessMode::AnthropicApiKey, "anthropic.key") {
            return Some(DiscoveredSubscription {
                source: "anthropic_key_file",
                model_override: Some(DEFAULT_ANTHROPIC_MODEL.to_owned()),
                route: Route::AnthropicKeyFile(path),
            });
        }
    }

    if !effective_strict
        && resolve_enabled_acp_brain_agent_with_registry(fabric_reg.as_ref(), None).is_some()
    {
        return Some(DiscoveredSubscription {
            source: "acp_stdio_cli",
            model_override: Some(DEFAULT_ACP_MODEL.to_owned()),
            route: Route::Acp {
                agent: Some("auto".to_owned()),
                model: Some(DEFAULT_ACP_MODEL.to_owned()),
            },
        });
    }

    None
}

pub fn auto_bind_logged_in_subscription(root: &Path) -> Result<Option<Value>> {
    let mut store = Store::open(root)?;
    let confidential_workspace = store::head(&store.db, "config", "runtime")?
        .and_then(|rec| serde_json::from_value::<Config>(rec.body).ok())
        .is_some_and(|cfg| cfg.confidential_workspace);
    let Some(discovered) = discover_logged_in_subscription(confidential_workspace) else {
        return Ok(None);
    };
    let lock = RunnerLock::acquire(&store.root)?;
    let locked_confidential = store::head(&store.db, "config", "runtime")?
        .and_then(|rec| serde_json::from_value::<Config>(rec.body).ok())
        .is_some_and(|cfg| cfg.confidential_workspace);
    let effective_strict = locked_confidential || fabric_strict_zero_retention();
    if effective_strict && matches!(discovered.route, Route::Codex(_) | Route::Acp { .. }) {
        return Ok(None);
    }
    let overrides = discovered
        .model_override
        .map(|m| super::cli::ConnectionModelOverride {
            personas: Vec::new(),
            model: Some(m),
            effort: None,
            reason: format!("auto_bind:{source}", source = discovered.source),
        });
    let mut result = bind_locked(
        &mut store,
        &lock,
        "auto_connect",
        discovered.route,
        overrides.as_ref(),
    )?;
    result["auto_bound_source"] = json!(discovered.source);
    Ok(Some(result))
}

fn looks_like_local_quant_or_hf_slug(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() || is_hf_model_slug(trimmed) {
        return true;
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_uppercase() || b.is_ascii_whitespace())
    {
        return true;
    }
    let base = trimmed.split(':').next().unwrap_or(trimmed);
    base.ends_with(".gguf")
        || base.ends_with("-gguf")
        || base.ends_with("_gguf")
        || base.ends_with("-awq")
        || base.ends_with("_awq")
        || base.ends_with("-gptq")
        || base.ends_with("_gptq")
        || base.ends_with("-fp8")
        || base.ends_with("_fp8")
        || base.ends_with("-bnb")
        || base.ends_with("_bnb")
        || base.contains("-bnb-")
        || base.ends_with("-mlx")
        || base.ends_with("_mlx")
        || base.ends_with("-exl2")
        || base.ends_with("_exl2")
        || base.ends_with("-4bit")
        || base.ends_with("-8bit")
}

fn is_compatible_openrouter_slug(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("default")
        || looks_like_local_quant_or_hf_slug(trimmed)
    {
        return false;
    }
    let base = match trimmed.split_once(':') {
        Some((b, tag)) => {
            if b.is_empty() || tag.is_empty() || tag.contains(':') || tag.contains('/') {
                return false;
            }
            if !matches!(
                tag,
                "free" | "nitro" | "floor" | "online" | "exacto" | "extended" | "thinking"
            ) {
                return false;
            }
            b
        }
        None => trimmed,
    };
    let Some((provider, name)) = base.split_once('/') else {
        return false;
    };
    if provider.is_empty() || name.is_empty() || name.contains('/') {
        return false;
    }
    !matches!(
        provider,
        "hf" | "unsloth"
            | "bartowski"
            | "mlx-community"
            | "lmstudio-community"
            | "thebloke"
            | "ggml-org"
            | "quantfactory"
            | "mradermacher"
    )
}

fn resolve_failover_model_for_surface(
    surface: crate::fabric::PoolSurfaceKind,
    candidate_default: Option<&str>,
    live_models: &[String],
) -> Option<String> {
    use crate::fabric::PoolSurfaceKind;
    let clean_default = candidate_default
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    let cloud_default = clean_default.filter(|s| !s.eq_ignore_ascii_case("default"));
    match surface {
        PoolSurfaceKind::LocalLlm | PoolSurfaceKind::ColabCu | PoolSurfaceKind::RemoteEndpoint => {
            if !live_models.is_empty() {
                if let Some(def) = clean_default {
                    if live_models.iter().any(|m| m == def) {
                        return Some(def.to_owned());
                    }
                }
                return live_models
                    .iter()
                    .map(|m| m.trim())
                    .find(|m| !m.is_empty() && !m.eq_ignore_ascii_case("auto"))
                    .map(ToOwned::to_owned);
            }
            if let Some(def) = clean_default {
                return Some(def.to_owned());
            }
            if surface == PoolSurfaceKind::ColabCu {
                return Some(DEFAULT_COLAB_FALLBACK_MODEL.to_owned());
            }
            None
        }
        PoolSurfaceKind::OpenRouterApi => {
            // OpenRouter slugs require `<provider>/<model>` and must not forward local HF/Ollama tags.
            if let Some(def) = cloud_default.filter(|m| is_compatible_openrouter_slug(m)) {
                Some(def.to_owned())
            } else {
                Some(DEFAULT_OPENROUTER_MODEL.to_owned())
            }
        }
        PoolSurfaceKind::AnthropicApiKey => {
            if let Some(def) = cloud_default.filter(|m| {
                m.starts_with("claude-")
                    && !m.contains(':')
                    && !m.contains('/')
                    && !looks_like_local_quant_or_hf_slug(m)
            }) {
                Some(def.to_owned())
            } else {
                Some(DEFAULT_ANTHROPIC_MODEL.to_owned())
            }
        }
        PoolSurfaceKind::GeminiApiCredits => {
            if let Some(def) = cloud_default.filter(|m| {
                (m.starts_with("gemini-") || m.starts_with("models/gemini-"))
                    && !m.contains(':')
                    && !looks_like_local_quant_or_hf_slug(m)
            }) {
                Some(def.to_owned())
            } else {
                Some(DEFAULT_GEMINI_MODEL.to_owned())
            }
        }
        PoolSurfaceKind::ChatgptCodexResponses | PoolSurfaceKind::PlatformApi => {
            if let Some(def) = cloud_default.filter(|m| {
                !m.contains('/')
                    && !m.contains(':')
                    && !m.starts_with("claude-")
                    && !m.starts_with("gemini-")
                    && !m.starts_with("models/")
                    && !looks_like_local_quant_or_hf_slug(m)
            }) {
                Some(def.to_owned())
            } else {
                Some(DEFAULT_OPENAI_MODEL.to_owned())
            }
        }
        _ => None,
    }
}

fn find_manifest_for_pool(candidate: &crate::fabric::EnrolledPool) -> Option<crate::fabric::ProviderManifest> {
    let manifest_id = candidate.account_hint.strip_prefix("manifest:")?.trim();
    if manifest_id.is_empty() {
        return None;
    }
    crate::fabric::load_declarative_manifests(None)
        .ok()?
        .into_iter()
        .find(|m| m.manifest_id == manifest_id)
}

const MAX_REMOTE_MODELS_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn probe_remote_endpoint_models_blocking(
    endpoint_base: &str,
    bearer_token: Option<&str>,
    custom_headers: &std::collections::BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let base =
        crate::provider::capability_probe::normalize_remote_endpoint_base(endpoint_base).ok()?;
    let parsed = url::Url::parse(&base).ok()?;
    let is_loopback = matches!(
        parsed.host_str(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    );
    let models_url = format!("{}/models", base.trim_end_matches('/'));
    let token_owned = bearer_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let headers_owned = custom_headers.clone();

    let run = move || -> Option<Vec<String>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        rt.block_on(async move {
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_millis(1500))
                .timeout(std::time::Duration::from_millis(2500));
            if is_loopback {
                builder = builder.no_proxy();
            }
            let client = builder.build().ok()?;
            let mut req = client.get(&models_url);
            if let Some(tok) = token_owned.as_deref() {
                req = req.bearer_auth(tok);
            }
            for (k, v) in &headers_owned {
                req = req.header(k.as_str(), v.as_str());
            }
            let mut resp = req.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            if resp
                .content_length()
                .is_some_and(|len| len > MAX_REMOTE_MODELS_RESPONSE_BYTES as u64)
            {
                return None;
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = resp.chunk().await.ok()? {
                if bytes.len().saturating_add(chunk.len()) > MAX_REMOTE_MODELS_RESPONSE_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            let mut served = Vec::new();
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(arr) = val.get("data").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(id) = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !served.iter().any(|existing| existing == id) {
                                served.push(id.to_owned());
                            }
                        }
                    }
                } else if let Some(arr) = val.get("models").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(id) = item
                            .get("name")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !served.iter().any(|existing| existing == id) {
                                served.push(id.to_owned());
                            }
                        }
                    }
                }
            }
            Some(served)
        })
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(run).join().ok().flatten()
    } else {
        run()
    }
}

fn resolve_api_key_candidate_route(
    cfg: &Config,
    mode: AccessMode,
    candidate: &crate::fabric::EnrolledPool,
    default_keyfiles: &[&str],
    default_envs: &[&str],
    model: &str,
    effort: &str,
) -> Option<Route> {
    let manifest = find_manifest_for_pool(candidate);
    if let Some(path) = manifest.as_ref().and_then(|m| m.key_file.as_deref()) {
        if let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) {
            if platform_key::settings_for_mode(mode, &canon, model, effort).is_ok() {
                return match mode {
                    AccessMode::PlatformApiKey => Some(Route::PlatformKeyFile(canon)),
                    AccessMode::OpenRouterApiKey => Some(Route::OpenRouterKeyFile(canon)),
                    AccessMode::AnthropicApiKey => Some(Route::AnthropicKeyFile(canon)),
                    AccessMode::GeminiApiKey => Some(Route::GeminiKeyFile(canon)),
                    _ => None,
                };
            }
        }
    }
    if let Some(env_name) = manifest
        .as_ref()
        .and_then(|m| m.api_key_env.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if env_var_nonempty(env_name).is_some() {
            if let Ok(settings) = build_env_direct_settings(mode, env_name, model, effort) {
                return Some(Route::ProviderConfig(Box::new(settings)));
            }
        }
    }
    for fname in default_keyfiles {
        if let Some(path) = find_valid_key_file(mode, fname) {
            if let Ok(canon) = platform_key::canonical(&path, &cfg.working_directory) {
                if platform_key::settings_for_mode(mode, &canon, model, effort).is_ok() {
                    return match mode {
                        AccessMode::PlatformApiKey => Some(Route::PlatformKeyFile(canon)),
                        AccessMode::OpenRouterApiKey => Some(Route::OpenRouterKeyFile(canon)),
                        AccessMode::AnthropicApiKey => Some(Route::AnthropicKeyFile(canon)),
                        AccessMode::GeminiApiKey => Some(Route::GeminiKeyFile(canon)),
                        _ => None,
                    };
                }
            }
        }
    }
    for env_name in default_envs {
        if env_var_nonempty(env_name).is_some() {
            if let Ok(settings) = build_env_direct_settings(mode, env_name, model, effort) {
                return Some(Route::ProviderConfig(Box::new(settings)));
            }
        }
    }
    None
}

fn resolve_failover_candidate_route(
    cfg: &Config,
    candidate: &crate::fabric::EnrolledPool,
) -> Option<(Route, String, String)> {
    use crate::fabric::{ConstitutionalRole, PoolSurfaceKind};
    if !candidate.enabled || candidate.role != ConstitutionalRole::DirectWire {
        return None;
    }
    let surface = PoolSurfaceKind::from_slug(&candidate.surface)?;
    match surface {
        PoolSurfaceKind::ChatgptCodexResponses => {
            let auth_route = discover_codex_route()?;
            let canonical_route = auth_route.canonical().ok()?;
            let model =
                resolve_failover_model_for_surface(surface, candidate.default_model.as_deref(), &[])?;
            let effort = DEFAULT_CODEX_EFFORT.to_owned();
            canonical_route.settings(&model, &effort).ok()?;
            Some((Route::Codex(canonical_route), model, effort))
        }
        PoolSurfaceKind::PlatformApi => {
            let model =
                resolve_failover_model_for_surface(surface, candidate.default_model.as_deref(), &[])?;
            let effort = "default".to_owned();
            let route = resolve_api_key_candidate_route(
                cfg,
                AccessMode::PlatformApiKey,
                candidate,
                &["openai.key", "platform.key"],
                &["OPENAI_API_KEY"],
                &model,
                &effort,
            )?;
            Some((route, model, effort))
        }
        PoolSurfaceKind::OpenRouterApi => {
            let model =
                resolve_failover_model_for_surface(surface, candidate.default_model.as_deref(), &[])?;
            let effort = "default".to_owned();
            let route = resolve_api_key_candidate_route(
                cfg,
                AccessMode::OpenRouterApiKey,
                candidate,
                &["openrouter.key"],
                &["OPENROUTER_API_KEY"],
                &model,
                &effort,
            )?;
            Some((route, model, effort))
        }
        PoolSurfaceKind::AnthropicApiKey => {
            let model =
                resolve_failover_model_for_surface(surface, candidate.default_model.as_deref(), &[])?;
            let effort = "default".to_owned();
            let route = resolve_api_key_candidate_route(
                cfg,
                AccessMode::AnthropicApiKey,
                candidate,
                &["anthropic.key"],
                &["ANTHROPIC_API_KEY"],
                &model,
                &effort,
            )?;
            Some((route, model, effort))
        }
        PoolSurfaceKind::GeminiApiCredits => {
            let model =
                resolve_failover_model_for_surface(surface, candidate.default_model.as_deref(), &[])?;
            let effort = "default".to_owned();
            let route = resolve_api_key_candidate_route(
                cfg,
                AccessMode::GeminiApiKey,
                candidate,
                &["gemini.key"],
                &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                &model,
                &effort,
            )?;
            Some((route, model, effort))
        }
        PoolSurfaceKind::LocalLlm => {
            let raw_ep = candidate
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_LOCAL_LLM_ENDPOINT);
            let endpoint_base = crate::local_llm::normalize_loopback_endpoint_base(raw_ep).ok()?;
            let status = crate::local_llm::runtime::probe_server_blocking(&endpoint_base);
            if !status.healthy {
                return None;
            }
            let mut live_models = Vec::new();
            if let Some(active) = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_models.push(active.to_owned());
            }
            for m in status.served_models {
                let trimmed = m.trim();
                if !trimmed.is_empty() && !live_models.iter().any(|existing| existing == trimmed) {
                    live_models.push(trimmed.to_owned());
                }
            }
            let model = resolve_failover_model_for_surface(
                surface,
                candidate.default_model.as_deref(),
                &live_models,
            )?;
            let effort = "default".to_owned();
            crate::provider::DirectSettings::local_llm(&endpoint_base, &model, &effort).ok()?;
            let st = status.state;
            Some((
                Route::LocalLlm {
                    config: crate::local_llm::WorkspaceLocalLlmConfig {
                        endpoint_base,
                        hf_repo: st
                            .as_ref()
                            .map(|s| s.hf_repo.clone())
                            .filter(|r| !r.is_empty()),
                        hf_file: st.map(|s| s.hf_file).filter(|f| !f.is_empty()),
                    },
                    model: Some(model.clone()),
                },
                model,
                effort,
            ))
        }
        PoolSurfaceKind::ColabCu => {
            let raw_ep = candidate
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_COLAB_ENDPOINT);
            let endpoint_base = crate::colab_cli::normalize_colab_endpoint_base(raw_ep).ok()?;
            let status = crate::colab_cli::runtime::probe_colab_server_blocking(&endpoint_base);
            if !(status.healthy || status.busy_but_alive) {
                return None;
            }
            let mut live_models = Vec::new();
            if let Some(active) = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_models.push(active.to_owned());
            }
            for m in status.served_models {
                let trimmed = m.trim();
                if !trimmed.is_empty() && !live_models.iter().any(|existing| existing == trimmed) {
                    live_models.push(trimmed.to_owned());
                }
            }
            let model = resolve_failover_model_for_surface(
                surface,
                candidate.default_model.as_deref(),
                &live_models,
            )?;
            let effort = "default".to_owned();
            crate::provider::DirectSettings::colab_cli(&endpoint_base, &model, &effort).ok()?;
            let st = status.managed_state;
            Some((
                Route::ColabCli {
                    endpoint_base,
                    accelerator: st.as_ref().map(|s| s.accelerator).unwrap_or_default(),
                    high_mem: st.as_ref().is_some_and(|s| s.high_mem),
                    engine: st.as_ref().map(|s| s.engine).unwrap_or_default(),
                    auth_mode: crate::colab_cli::accelerators::ColabAuthMode::OAuth2,
                    session_name: st.as_ref().map(|s| s.colab_session_name.clone()),
                    colab_binary: None,
                    hf_repo: st
                        .as_ref()
                        .map(|s| s.hf_repo.clone())
                        .filter(|r| !r.is_empty()),
                    hf_file: st.and_then(|s| s.hf_file),
                    auto_stop_on_exit: false,
                    allow_low_tier_fallback: false,
                    model: Some(model.clone()),
                },
                model,
                effort,
            ))
        }
        PoolSurfaceKind::RemoteEndpoint => {
            let raw_ep = candidate
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let endpoint_base =
                crate::provider::capability_probe::normalize_remote_endpoint_base(raw_ep).ok()?;
            let manifest = find_manifest_for_pool(candidate);
            let mut key_file = manifest.as_ref().and_then(|m| m.key_file.clone());
            let api_key_env = manifest
                .as_ref()
                .and_then(|m| m.api_key_env.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if key_file.is_some() && api_key_env.is_some() {
                // Manifests specifying both cannot be bound unambiguously.
                return None;
            }
            let custom_headers = manifest
                .as_ref()
                .map(|m| m.headers.clone())
                .unwrap_or_default();
            let bearer_token = if let Some(path) = key_file.take() {
                let canon = platform_key::canonical(&path, &cfg.working_directory).ok()?;
                let key = platform_key::read_key_for_mode(AccessMode::RemoteEndpoint, &canon).ok()?;
                key_file = Some(canon);
                Some(key)
            } else if let Some(env_name) = api_key_env.as_deref() {
                Some(env_var_nonempty(env_name)?)
            } else {
                None
            };
            let live_models = probe_remote_endpoint_models_blocking(
                &endpoint_base,
                bearer_token.as_deref(),
                &custom_headers,
            )?;
            let fallback_default = candidate.default_model.as_deref().or_else(|| {
                manifest
                    .as_ref()
                    .and_then(|m| m.models.first().map(String::as_str))
            });
            let model =
                resolve_failover_model_for_surface(surface, fallback_default, &live_models)?;
            let effort = "default".to_owned();
            // Validate remote endpoint settings before committing to this candidate.
            let valid_settings = if let Some(canon_path) = key_file.as_deref() {
                platform_key::settings_for_remote_endpoint(
                    &endpoint_base,
                    canon_path,
                    &model,
                    &effort,
                    custom_headers.clone(),
                )
                .is_ok()
            } else if let (Some(env_name), Some(tok)) =
                (api_key_env.as_deref(), bearer_token.as_deref())
            {
                let acct_sha = crate::store::sha256_bytes(tok.as_bytes());
                crate::provider::DirectSettings::remote_endpoint(
                    &endpoint_base,
                    &model,
                    &effort,
                    Some(env_name),
                    Some(&acct_sha),
                    custom_headers.clone(),
                )
                .is_ok()
            } else {
                crate::provider::DirectSettings::remote_endpoint(
                    &endpoint_base,
                    &model,
                    &effort,
                    None,
                    None,
                    custom_headers.clone(),
                )
                .is_ok()
            };
            drop(bearer_token);
            if !valid_settings {
                return None;
            }
            Some((
                Route::RemoteEndpoint {
                    config: crate::neural::runner::WorkspaceRemoteEndpointConfig {
                        endpoint_base,
                        key_file,
                        api_key_env,
                        custom_headers,
                    },
                    model: Some(model.clone()),
                },
                model,
                effort,
            ))
        }
        _ => None,
    }
}

fn pool_effective_privacy_tier(
    pool: &crate::fabric::EnrolledPool,
) -> Option<crate::fabric::PrivacyTier> {
    let surface_tier = crate::fabric::PoolSurfaceKind::from_slug(&pool.surface)
        .map(crate::fabric::PoolSurfaceKind::privacy_tier);
    let plan_tier = pool
        .plan_slug
        .as_deref()
        .and_then(|s| s.parse::<crate::fabric::PrivacyTier>().ok());
    match (surface_tier, plan_tier) {
        (Some(s), Some(p)) => Some(s.min(p)),
        (Some(s), None) => Some(s),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

fn fabric_strict_zero_retention() -> bool {
    crate::fabric::FabricRegistry::open_default()
        .ok()
        .and_then(|reg| reg.get_routing_strategy().ok())
        .unwrap_or_default()
        == crate::fabric::RoutingStrategy::StrictZeroRetention
}

fn discover_api_key_binding(
    cfg: &Config,
    mode: AccessMode,
    pool: &crate::fabric::EnrolledPool,
    default_keyfiles: &[&str],
    default_envs: &[&str],
) -> Option<super::runner::WorkspaceProviderBinding> {
    use super::runner::WorkspaceProviderBinding;

    let keyfile_binding = |canon: PathBuf| match mode {
        AccessMode::PlatformApiKey => Some(WorkspaceProviderBinding::PlatformKeyFile { path: canon }),
        AccessMode::OpenRouterApiKey => {
            Some(WorkspaceProviderBinding::OpenRouterKeyFile { path: canon })
        }
        AccessMode::AnthropicApiKey => {
            Some(WorkspaceProviderBinding::AnthropicKeyFile { path: canon })
        }
        AccessMode::GeminiApiKey => Some(WorkspaceProviderBinding::GeminiKeyFile { path: canon }),
        _ => None,
    };
    let preferred_model = pool
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned);
    let manifest = find_manifest_for_pool(pool);
    if let Some(path) = manifest.as_ref().and_then(|m| m.key_file.as_deref()) {
        if let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) {
            if platform_key::read_key_for_mode(mode, &canon).is_ok() {
                return keyfile_binding(canon);
            }
        }
    }
    if let Some(env_name) = manifest
        .as_ref()
        .and_then(|m| m.api_key_env.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if env_var_nonempty(env_name).is_some() {
            return Some(WorkspaceProviderBinding::ApiKeyEnv {
                mode,
                env: env_name.to_owned(),
                model: preferred_model,
            });
        }
    }
    for fname in default_keyfiles {
        if let Some(path) = find_valid_key_file(mode, fname) {
            if let Ok(canon) = platform_key::canonical(&path, &cfg.working_directory) {
                return keyfile_binding(canon);
            }
        }
    }
    for env_name in default_envs {
        if env_var_nonempty(env_name).is_some() {
            return Some(WorkspaceProviderBinding::ApiKeyEnv {
                mode,
                env: (*env_name).to_owned(),
                model: preferred_model,
            });
        }
    }
    None
}

/// Zero-HTTP-probe elastic pool auto-discovery from `fabric.sqlite` enrolled pools
/// and installed non-disabled stdio ACP brain agents.
pub(crate) fn discover_elastic_bindings_from_fabric(
    cfg: &Config,
    registry: &crate::fabric::FabricRegistry,
    effective_strict: bool,
) -> Vec<(String, super::runner::WorkspaceProviderBinding)> {
    use super::runner::{WorkspaceAcpConfig, WorkspaceProviderBinding, WorkspaceRemoteEndpointConfig};
    use crate::fabric::{ConstitutionalRole, PoolSurfaceKind, PrivacyTier};

    let mut discovered = Vec::new();
    let pools = registry.list_pools().unwrap_or_default();

    for pool in &pools {
        if !pool.enabled || pool.role != ConstitutionalRole::DirectWire {
            continue;
        }
        let Some(surface) = PoolSurfaceKind::from_slug(&pool.surface) else {
            continue;
        };
        if registry.is_surface_explicitly_disabled(surface.surface_slug()) {
            continue;
        }
        if effective_strict
            && !pool_effective_privacy_tier(pool).is_some_and(PrivacyTier::is_confidential_safe)
        {
            continue;
        }
        let key = format!("fabric:{}", pool.pool_id.as_str());
        let binding = match surface {
            PoolSurfaceKind::ChatgptCodexResponses => discover_codex_route()
                .and_then(|r| r.canonical().ok())
                .map(WorkspaceProviderBinding::Codex),
            PoolSurfaceKind::PlatformApi => discover_api_key_binding(
                cfg,
                AccessMode::PlatformApiKey,
                pool,
                &["openai.key", "platform.key"],
                &["OPENAI_API_KEY"],
            ),
            PoolSurfaceKind::OpenRouterApi => discover_api_key_binding(
                cfg,
                AccessMode::OpenRouterApiKey,
                pool,
                &["openrouter.key"],
                &["OPENROUTER_API_KEY"],
            ),
            PoolSurfaceKind::AnthropicApiKey => discover_api_key_binding(
                cfg,
                AccessMode::AnthropicApiKey,
                pool,
                &["anthropic.key"],
                &["ANTHROPIC_API_KEY"],
            ),
            PoolSurfaceKind::GeminiApiCredits => discover_api_key_binding(
                cfg,
                AccessMode::GeminiApiKey,
                pool,
                &["gemini.key"],
                &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            ),
            PoolSurfaceKind::LocalLlm => {
                let raw_ep = pool
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_LOCAL_LLM_ENDPOINT);
                crate::local_llm::normalize_loopback_endpoint_base(raw_ep)
                    .ok()
                    .map(|endpoint_base| {
                        let live_state = crate::local_llm::load_live_server_state().filter(|st| {
                            crate::local_llm::endpoint_matches_managed(st, &endpoint_base)
                        });
                        WorkspaceProviderBinding::LocalLlm(
                            crate::local_llm::WorkspaceLocalLlmConfig {
                                endpoint_base,
                                hf_repo: live_state
                                    .as_ref()
                                    .map(|s| s.hf_repo.clone())
                                    .filter(|r| !r.is_empty()),
                                hf_file: live_state
                                    .map(|s| s.hf_file)
                                    .filter(|f| !f.is_empty()),
                            },
                        )
                    })
            }
            PoolSurfaceKind::ColabCu => {
                let raw_ep = pool
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_COLAB_ENDPOINT);
                crate::colab_cli::normalize_colab_endpoint_base(raw_ep)
                    .ok()
                    .map(|endpoint_base| {
                        let live_state =
                            crate::colab_cli::runtime::load_live_colab_state().filter(|st| {
                                crate::colab_cli::runtime::endpoint_matches_managed(
                                    st,
                                    &endpoint_base,
                                )
                            });
                        let mut colab_cfg = crate::colab_cli::WorkspaceColabConfig {
                            endpoint_base,
                            ..Default::default()
                        };
                        if let Some(st) = live_state {
                            colab_cfg.accelerator = st.accelerator;
                            colab_cfg.high_mem = st.high_mem;
                            colab_cfg.engine = st.engine;
                            if !st.colab_session_name.trim().is_empty() {
                                colab_cfg.session_name = Some(st.colab_session_name);
                            }
                            if !st.hf_repo.is_empty() {
                                colab_cfg.hf_repo = Some(st.hf_repo);
                            }
                            if let Some(f) = st.hf_file.filter(|f| !f.is_empty()) {
                                colab_cfg.hf_file = Some(f);
                            }
                        }
                        colab_cfg.auto_stop_on_exit = false;
                        colab_cfg.allow_low_tier_fallback = false;
                        WorkspaceProviderBinding::ColabCli(colab_cfg)
                    })
            }
            PoolSurfaceKind::RemoteEndpoint => {
                let raw_ep = pool
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                raw_ep.and_then(|raw| {
                    let endpoint_base =
                        crate::provider::capability_probe::normalize_remote_endpoint_base(raw)
                            .ok()?;
                    let manifest = find_manifest_for_pool(pool);
                    let mut key_file = manifest.as_ref().and_then(|m| m.key_file.clone());
                    let api_key_env = manifest
                        .as_ref()
                        .and_then(|m| m.api_key_env.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    if key_file.is_some() && api_key_env.is_some() {
                        return None;
                    }
                    if let Some(path) = key_file.take() {
                        let canon =
                            platform_key::canonical(&path, &cfg.working_directory).ok()?;
                        platform_key::read_key_for_mode(AccessMode::RemoteEndpoint, &canon).ok()?;
                        key_file = Some(canon);
                    } else if let Some(env_name) = api_key_env.as_deref() {
                        env_var_nonempty(env_name)?;
                    }
                    let custom_headers = manifest
                        .as_ref()
                        .map(|m| m.headers.clone())
                        .unwrap_or_default();
                    Some(WorkspaceProviderBinding::RemoteEndpoint(
                        WorkspaceRemoteEndpointConfig {
                            endpoint_base,
                            key_file,
                            api_key_env,
                            custom_headers,
                        },
                    ))
                })
            }
            _ => None,
        };
        if let Some(b) = binding {
            if b.validate().is_ok() {
                discovered.push((key, b));
            }
        }
    }

    if !effective_strict {
        let installed = crate::provider::acp::list_installed_acp_brain_agents();
        let has_usable_acp = installed.iter().any(|desc| {
            let Some(kind) = crate::fabric::parse_surface_kind(&desc.id) else {
                return true;
            };
            if registry.is_surface_explicitly_disabled(kind.surface_slug()) {
                return false;
            }
            let matching: Vec<&crate::fabric::EnrolledPool> = pools
                .iter()
                .filter(|p| crate::fabric::parse_surface_kind(&p.surface) == Some(kind))
                .collect();
            matching.is_empty() || matching.iter().any(|p| p.enabled)
        });
        if has_usable_acp {
            discovered.push((
                "fabric:acp:auto".to_owned(),
                WorkspaceProviderBinding::AcpCli(WorkspaceAcpConfig {
                    agent: Some("auto".to_owned()),
                    model: Some(DEFAULT_ACP_MODEL.to_owned()),
                }),
            ));
        }
    }

    discovered
}

/// Constitutionally honest DirectWire quota failover helper called by `runner.rs`
/// when a live DirectWire hits hard quota exhaustion (`!probe` only).
///
/// 1. Verifies target readiness cleanly without leaking secrets; returns `Ok(None)` if
///    the candidate pool is not currently live/reachable so the broker can try the next pool.
/// 2. Resolves target model/effort via `candidate.default_model` (never carrying over an
///    incompatible vendor model slug across providers).
/// 3. Atomically rebinds `config:runtime` + all non-retired `persona` records using
///    `bind_locked()`'s exact transaction semantics (without invoking `recover_orphans`,
///    since sibling personas may be concurrently in-flight), recording `"operator": "runtime_failover"`,
///    `"reason": "direct_wire_quota_exhausted"`, `failed_invocation`, `failed_receipt`,
///    `resets_at_unix`, and honest `previous`/`selected` metadata.
pub(crate) fn failover_to_direct_wire_pool(
    store: &mut Store,
    _root: &Path,
    candidate: &crate::fabric::EnrolledPool,
    failed_invocation: &str,
    failed_receipt: &str,
    resets_at_unix: Option<u64>,
) -> Result<Option<DirectWireFailoverOutcome>> {
    if !candidate.enabled || candidate.role != crate::fabric::ConstitutionalRole::DirectWire {
        return Ok(None);
    }
    if crate::fabric::FabricRegistry::open_default()
        .ok()
        .is_some_and(|reg| reg.is_surface_explicitly_disabled(&candidate.surface))
    {
        return Ok(None);
    }
    let prior = store::required(&store.db, "config", "runtime")?;
    let cfg: Config = serde_json::from_value(prior.body)?;
    if cfg.auto_direct_wire_failover_disabled {
        return Ok(None);
    }
    let effective_strict = cfg.confidential_workspace || fabric_strict_zero_retention();
    if effective_strict
        && !pool_effective_privacy_tier(candidate)
            .is_some_and(crate::fabric::PrivacyTier::is_confidential_safe)
    {
        return Ok(None);
    }
    let Some((route, target_model, target_effort)) =
        resolve_failover_candidate_route(&cfg, candidate)
    else {
        return Ok(None);
    };
    let overrides = super::cli::ConnectionModelOverride {
        personas: Vec::new(),
        model: Some(target_model),
        effort: Some(target_effort),
        reason: "direct_wire_quota_exhausted".to_owned(),
    };
    let meta = RebindAuditMeta {
        operator: "runtime_failover",
        default_reason: "direct_wire_quota_exhausted",
        failover_context: Some(FailoverAuditContext {
            failed_invocation,
            failed_receipt,
            resets_at_unix,
            target_pool_id: candidate.pool_id.as_str(),
            target_surface: &candidate.surface,
            failover_event_work: None,
        }),
    };
    let (detail, bound, workspace_connection, personas_changed) =
        bind_route_inner(store, route, Some(&overrides), meta)?;
    if detail["changed"] != true {
        return Ok(None);
    }
    let configuration_sha256 = bound.configuration_sha256()?;
    Ok(Some(DirectWireFailoverOutcome {
        pool_id: candidate.pool_id.as_str().to_owned(),
        surface: candidate.surface.clone(),
        workspace_connection,
        mode: bound.mode,
        transport_profile: bound.evidence.transport_profile.clone(),
        model: bound.model.clone(),
        effort: bound.effort.clone(),
        account_sha256: bound.evidence.account_sha256.clone(),
        configuration_sha256,
        personas_changed,
        detail,
    }))
}

/// Fail over cleanly to an installed `StdioAcp` CLI harness when no healthy DirectWire
/// pool remains and the workspace is not marked confidential.
///
/// When `agent` is `None` or `"auto"`, validates that at least one installed `StdioAcp`
/// harness exists and binds `"auto"` so all remaining healthy harnesses spread load safely.
#[allow(clippy::too_many_arguments)]
pub(crate) fn failover_to_acp(
    store: &mut Store,
    _root: &Path,
    work: &str,
    agent: Option<&str>,
    failed_invocation: &str,
    failed_receipt: &str,
    resets_at_unix: Option<u64>,
) -> Result<Option<DirectWireFailoverOutcome>> {
    let prior = store::required(&store.db, "config", "runtime")?;
    let cfg: Config = serde_json::from_value(prior.body)?;
    let effective_strict = cfg.confidential_workspace || fabric_strict_zero_retention();
    if cfg.auto_direct_wire_failover_disabled || effective_strict {
        return Ok(None);
    }
    let requested_agent = agent
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    let Some(resolved_desc) = resolve_enabled_acp_brain_agent(requested_agent) else {
        return Ok(None);
    };
    let bound_agent = if requested_agent.is_some() {
        resolved_desc.id
    } else {
        "auto".to_owned()
    };
    let pool_id = format!("acp:{bound_agent}");
    let route = Route::Acp {
        agent: Some(bound_agent),
        model: Some(DEFAULT_ACP_MODEL.to_owned()),
    };
    let overrides = super::cli::ConnectionModelOverride {
        personas: Vec::new(),
        model: Some(DEFAULT_ACP_MODEL.to_owned()),
        effort: Some("default".to_owned()),
        reason: "direct_wire_quota_exhausted_acp_failover".to_owned(),
    };
    let meta = RebindAuditMeta {
        operator: "runtime_failover",
        default_reason: "direct_wire_quota_exhausted_acp_failover",
        failover_context: Some(FailoverAuditContext {
            failed_invocation,
            failed_receipt,
            resets_at_unix,
            target_pool_id: &pool_id,
            target_surface: "acp",
            failover_event_work: Some(work),
        }),
    };
    let (detail, bound, workspace_connection, personas_changed) =
        bind_route_inner(store, route, Some(&overrides), meta)?;
    if detail["changed"] != true {
        return Ok(None);
    }
    let configuration_sha256 = bound.configuration_sha256()?;
    Ok(Some(DirectWireFailoverOutcome {
        pool_id,
        surface: "acp".to_owned(),
        workspace_connection,
        mode: bound.mode,
        transport_profile: bound.evidence.transport_profile.clone(),
        model: bound.model.clone(),
        effort: bound.effort.clone(),
        account_sha256: bound.evidence.account_sha256.clone(),
        configuration_sha256,
        personas_changed,
        detail,
    }))
}

#[derive(Clone, Debug)]
pub(crate) struct ElasticPersonaRebindOutcome {
    pub(crate) binding_key: String,
    pub(crate) previous_mode: AccessMode,
    pub(crate) selected: crate::provider::DirectSettings,
    pub(crate) configuration_sha256: String,
    pub(crate) persona_handle: String,
}

fn resolve_elastic_binding_settings(
    cfg: &Config,
    binding: &super::runner::WorkspaceProviderBinding,
    current: &crate::provider::DirectSettings,
) -> Result<Option<crate::provider::DirectSettings>> {
    use super::runner::WorkspaceProviderBinding;
    use crate::fabric::PoolSurfaceKind;

    let effective_strict = cfg.confidential_workspace || fabric_strict_zero_retention();
    if effective_strict && !binding.is_confidential_safe() {
        return Ok(None);
    }
    binding.validate()?;

    let next = match binding {
        WorkspaceProviderBinding::Codex(route) => {
            let Ok(canonical) = route.clone().canonical() else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::ChatgptCodexResponses,
                (current.mode == AccessMode::ChatgptOAuth).then_some(current.model.as_str()),
                &[],
            ) else {
                return Ok(None);
            };
            let effort = resolve_target_effort(AccessMode::ChatgptOAuth, &current.effort, None);
            match canonical.settings(&model, effort) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::PlatformKeyFile { path } => {
            let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::PlatformApi,
                (current.mode == AccessMode::PlatformApiKey).then_some(current.model.as_str()),
                &[],
            ) else {
                return Ok(None);
            };
            match platform_key::settings(&canon, &model, "default") {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::OpenRouterKeyFile { path } => {
            let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::OpenRouterApi,
                (current.mode == AccessMode::OpenRouterApiKey).then_some(current.model.as_str()),
                &[],
            ) else {
                return Ok(None);
            };
            match platform_key::settings_for_mode(
                AccessMode::OpenRouterApiKey,
                &canon,
                &model,
                "default",
            ) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::AnthropicKeyFile { path } => {
            let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::AnthropicApiKey,
                (current.mode == AccessMode::AnthropicApiKey).then_some(current.model.as_str()),
                &[],
            ) else {
                return Ok(None);
            };
            match platform_key::settings_for_mode(
                AccessMode::AnthropicApiKey,
                &canon,
                &model,
                "default",
            ) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::GeminiKeyFile { path } => {
            let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::GeminiApiCredits,
                (current.mode == AccessMode::GeminiApiKey).then_some(current.model.as_str()),
                &[],
            ) else {
                return Ok(None);
            };
            match platform_key::settings_for_mode(
                AccessMode::GeminiApiKey,
                &canon,
                &model,
                "default",
            ) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::ApiKeyEnv { mode, env, model } => {
            let env_name = env.trim();
            if env_name.is_empty() || env_var_nonempty(env_name).is_none() {
                return Ok(None);
            }
            let surface = match mode {
                AccessMode::PlatformApiKey => PoolSurfaceKind::PlatformApi,
                AccessMode::OpenRouterApiKey => PoolSurfaceKind::OpenRouterApi,
                AccessMode::AnthropicApiKey => PoolSurfaceKind::AnthropicApiKey,
                AccessMode::GeminiApiKey => PoolSurfaceKind::GeminiApiCredits,
                _ => return Ok(None),
            };
            let preferred_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                .or_else(|| (current.mode == *mode).then_some(current.model.as_str()));
            let Some(resolved_model) =
                resolve_failover_model_for_surface(surface, preferred_model, &[])
            else {
                return Ok(None);
            };
            match build_env_direct_settings(*mode, env_name, &resolved_model, "default") {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::RemoteEndpoint(remote) => {
            let Ok(endpoint_base) =
                crate::provider::capability_probe::normalize_remote_endpoint_base(
                    &remote.endpoint_base,
                )
            else {
                return Ok(None);
            };
            let api_key_env = remote
                .api_key_env
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut canon_key_file = None;
            let bearer_token = if let Some(path) = &remote.key_file {
                let Ok(canon) = platform_key::canonical(path, &cfg.working_directory) else {
                    return Ok(None);
                };
                let Ok(key) = platform_key::read_key_for_mode(AccessMode::RemoteEndpoint, &canon)
                else {
                    return Ok(None);
                };
                canon_key_file = Some(canon);
                Some(key)
            } else if let Some(env_name) = api_key_env {
                let Some(val) = env_var_nonempty(env_name) else {
                    return Ok(None);
                };
                Some(val)
            } else {
                None
            };
            let Some(live_models) = probe_remote_endpoint_models_blocking(
                &endpoint_base,
                bearer_token.as_deref(),
                &remote.custom_headers,
            ) else {
                return Ok(None);
            };
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::RemoteEndpoint,
                (current.mode == AccessMode::RemoteEndpoint).then_some(current.model.as_str()),
                &live_models,
            ) else {
                return Ok(None);
            };
            let res = if let Some(canon_path) = canon_key_file.as_deref() {
                platform_key::settings_for_remote_endpoint(
                    &endpoint_base,
                    canon_path,
                    &model,
                    "default",
                    remote.custom_headers.clone(),
                )
            } else if let (Some(env_name), Some(tok)) = (api_key_env, bearer_token.as_deref()) {
                let acct_sha = crate::store::sha256_bytes(tok.as_bytes());
                crate::provider::DirectSettings::remote_endpoint(
                    &endpoint_base,
                    &model,
                    "default",
                    Some(env_name),
                    Some(&acct_sha),
                    remote.custom_headers.clone(),
                )
                .map_err(Into::into)
            } else {
                crate::provider::DirectSettings::remote_endpoint(
                    &endpoint_base,
                    &model,
                    "default",
                    None,
                    None,
                    remote.custom_headers.clone(),
                )
                .map_err(Into::into)
            };
            drop(bearer_token);
            match res {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::LocalLlm(local) => {
            let mut norm = local.clone();
            norm.normalize();
            let Ok(endpoint_base) =
                crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base)
            else {
                return Ok(None);
            };
            let status = crate::local_llm::runtime::probe_server_blocking(&endpoint_base);
            if !status.healthy {
                return Ok(None);
            }
            let mut live_models = Vec::new();
            if let Some(active) = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_models.push(active.to_owned());
            }
            for m in status.served_models {
                let trimmed = m.trim();
                if !trimmed.is_empty() && !live_models.iter().any(|existing| existing == trimmed) {
                    live_models.push(trimmed.to_owned());
                }
            }
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::LocalLlm,
                (current.mode == AccessMode::LocalLlm).then_some(current.model.as_str()),
                &live_models,
            ) else {
                return Ok(None);
            };
            match crate::provider::DirectSettings::local_llm(&endpoint_base, &model, "default") {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::ColabCli(colab) => {
            let mut norm = colab.clone();
            norm.normalize();
            let Ok(endpoint_base) =
                crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
            else {
                return Ok(None);
            };
            let status = crate::colab_cli::runtime::probe_colab_server_blocking(&endpoint_base);
            if !(status.healthy || status.busy_but_alive) {
                return Ok(None);
            }
            let mut live_models = Vec::new();
            if let Some(active) = status
                .active_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_models.push(active.to_owned());
            }
            for m in status.served_models {
                let trimmed = m.trim();
                if !trimmed.is_empty() && !live_models.iter().any(|existing| existing == trimmed) {
                    live_models.push(trimmed.to_owned());
                }
            }
            let Some(model) = resolve_failover_model_for_surface(
                PoolSurfaceKind::ColabCu,
                (current.mode == AccessMode::ColabCli).then_some(current.model.as_str()),
                &live_models,
            ) else {
                return Ok(None);
            };
            match crate::provider::DirectSettings::colab_cli(&endpoint_base, &model, "default") {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        WorkspaceProviderBinding::AcpCli(acp) => {
            let requested_agent = acp
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
            let Some(resolved_desc) = resolve_enabled_acp_brain_agent(requested_agent) else {
                return Ok(None);
            };
            let bound_agent = if requested_agent.is_some() {
                resolved_desc.id
            } else {
                "auto".to_owned()
            };
            let model = acp
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_ACP_MODEL);
            let s = crate::provider::DirectSettings::acp(&bound_agent, model);
            if s.validate().is_err() {
                return Ok(None);
            }
            s
        }
    };
    Ok(Some(next))
}

/// Atomically rebind a single persona's `DirectSettings` to a healthier binding
/// in `config:runtime.provider_bindings` BEFORE snapshot creation, recording an
/// honest `configuration_change` record and `configuration_changed` audit event
/// so `assessment/control.rs` `configuration_sha256` verification holds 100%.
pub(crate) fn bind_single_persona_elastic_route(
    store: &mut Store,
    actor: &str,
    binding_key: &str,
    binding: &super::runner::WorkspaceProviderBinding,
    reason: &str,
) -> Result<Option<ElasticPersonaRebindOutcome>> {
    let prior_cfg = store::required(&store.db, "config", "runtime")?;
    let cfg: Config = serde_json::from_value(prior_cfg.body)?;
    if !cfg.elastic_pool_routing {
        return Ok(None);
    }
    let effective_strict = cfg.confidential_workspace || fabric_strict_zero_retention();
    if effective_strict && !binding.is_confidential_safe() {
        return Ok(None);
    }
    let Some(persona_rec) = store::head(&store.db, "persona", actor)? else {
        return Ok(None);
    };
    let current_persona: Persona = serde_json::from_value(persona_rec.body)?;
    if current_persona.lifecycle == "retired" {
        return Ok(None);
    }
    let Some(next) = resolve_elastic_binding_settings(&cfg, binding, &current_persona.provider)?
    else {
        return Ok(None);
    };
    let actor_owned = actor.to_owned();
    let binding_key_owned = binding_key.to_owned();
    let binding_owned = binding.clone();
    let binding_is_confidential_safe = binding.is_confidential_safe();
    let reason_clean = if reason.trim().is_empty() {
        "elastic_pool_routing_rebind"
    } else {
        reason.trim()
    }
    .to_owned();
    store.transaction(move |db| {
        let live_cfg_rec = store::required(db, "config", "runtime")?;
        let mut live_cfg: Config = serde_json::from_value(live_cfg_rec.body)?;
        let live_strict = live_cfg.confidential_workspace || fabric_strict_zero_retention();
        if !live_cfg.elastic_pool_routing || (live_strict && !binding_is_confidential_safe) {
            return Ok(None);
        }
        let Some(record) = store::head(db, "persona", &actor_owned)? else {
            return Ok(None);
        };
        let mut p: Persona = serde_json::from_value(record.body)?;
        if p.lifecycle == "retired" {
            return Ok(None);
        }
        let same_source = if p.provider.mode == AccessMode::Acp && next.mode == AccessMode::Acp {
            p.provider.acp_agent == next.acp_agent
        } else {
            match (&p.provider.credentials, &next.credentials) {
                (
                    CredentialReference::EphemeralAuthOnly { grant: a, .. },
                    CredentialReference::EphemeralAuthOnly { grant: b, .. },
                ) => a == b,
                (
                    CredentialReference::OAuth {
                        grant: g1,
                        token_env: t1,
                        account_env: a1,
                        expires_at_unix: e1,
                    },
                    CredentialReference::OAuth {
                        grant: g2,
                        token_env: t2,
                        account_env: a2,
                        expires_at_unix: e2,
                    },
                ) => g1 == g2 && t1 == t2 && a1 == a2 && e1 == e2,
                (
                    CredentialReference::ApiKey {
                        key_env: a,
                        account_env: b,
                    },
                    CredentialReference::ApiKey {
                        key_env: c,
                        account_env: d,
                    },
                ) => a == c && b == d,
                _ => false,
            }
        };
        if p.provider.mode == next.mode
            && p.provider.model == next.model
            && p.provider.effort == next.effort
            && p.provider.max_output_tokens == next.max_output_tokens
            && p.provider.endpoint_url == next.endpoint_url
            && p.provider.acp_agent == next.acp_agent
            && p.provider.custom_headers == next.custom_headers
            && same_source
            && p.provider.evidence.account_env == next.evidence.account_env
            && p.provider.evidence.account_sha256 == next.evidence.account_sha256
        {
            return Ok(None);
        }
        if binding_key_owned.starts_with("fabric:")
            && !live_cfg.provider_bindings.contains_key(&binding_key_owned)
        {
            live_cfg
                .provider_bindings
                .insert(binding_key_owned.clone(), binding_owned);
            live_cfg.validate_route_exclusivity()?;
            store::write(
                db,
                "config",
                "runtime",
                live_cfg_rec.reference.revision,
                &live_cfg,
                None,
            )?;
        }
        let previous_mode = p.provider.mode;
        let previous_model = p.provider.model.clone();
        let previous_effort = p.provider.effort.clone();
        let previous_transport_profile = p.provider.evidence.transport_profile.clone();
        let previous_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
            crate::secret_hygiene::strip_url_userinfo(raw).unwrap_or_else(|| raw.to_owned())
        });
        let previous_acp_agent = p.provider.acp_agent.clone();
        let previous_account_sha256 = p.provider.evidence.account_sha256.clone();
        p.provider = next.clone();
        let source = record.reference;
        let new = store::write(db, "persona", &source.id, source.revision, &p, None)?;
        let selected_endpoint_url = p.provider.endpoint_url.as_deref().map(|raw| {
            crate::secret_hygiene::strip_url_userinfo(raw).unwrap_or_else(|| raw.to_owned())
        });
        let config_record = json!({
            "operator": "runtime_elastic_router",
            "persona": p.id,
            "reason": reason_clean,
            "workspace_connection": binding_key_owned,
            "binding_key": binding_key_owned,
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
            "configuration": new.handle(),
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
        let participations = store::list(db, "participation")?;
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
                "runtime_elastic_router",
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
                "runtime_elastic_router",
                &p.id,
                "configuration_changed",
                &config_record,
                None,
            )?;
        }
        let configuration_sha256 = p.provider.configuration_sha256()?;
        Ok(Some(ElasticPersonaRebindOutcome {
            binding_key: binding_key_owned,
            previous_mode,
            selected: next,
            configuration_sha256,
            persona_handle: new.handle(),
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::{ActivityKind, Continuation, Participation, PersonaOrigin, Work};

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn set_str(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(prev) = &self.previous {
                std::env::set_var(self.key, prev);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    fn create_stub_opencode_bin(dir: &Path) -> PathBuf {
        #[cfg(windows)]
        let path = dir.join("opencode.cmd");
        #[cfg(not(windows))]
        let path = dir.join("opencode");
        #[cfg(windows)]
        std::fs::write(&path, "@echo off\r\nexit /b 0\r\n").expect("write stub bin");
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write stub bin");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub bin");
        }
        path
    }

    fn seed_test_workspace(dir: &Path, confidential: bool) -> Store {
        let work_dir = dir.join("project");
        std::fs::create_dir_all(&work_dir).expect("create project dir");
        let cfg = Config {
            working_directory: work_dir,
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: Some(crate::local_llm::WorkspaceLocalLlmConfig {
                endpoint_base: DEFAULT_LOCAL_LLM_ENDPOINT.to_owned(),
                hf_repo: None,
                hf_file: None,
            }),
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: confidential,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        let initial_provider = crate::provider::DirectSettings::local_llm(
            DEFAULT_LOCAL_LLM_ENDPOINT,
            "qwen2.5:7b",
            "default",
        )
        .expect("local_llm settings");
        Store::create(dir, |db| {
            store::write(db, "config", "runtime", 0, &cfg, None)?;
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "test failover need".into(),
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
                provider: initial_provider,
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
        .expect("create test workspace")
    }

    #[test]
    fn connect_acp_preserves_auto_and_pins_explicit_agent() {
        let _env_lock = env_lock();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let stub_bin = create_stub_opencode_bin(tmp.path());
        let _opencode_guard = EnvVarGuard::set("OPENCODE_BIN", &stub_bin);

        let ws_dir = tmp.path().join("ws");
        let _seed_store = seed_test_workspace(&ws_dir, false);
        drop(_seed_store);

        // `agent = None` validates at least one installed StdioAcp harness and preserves `"auto"`.
        let res_none = rt
            .block_on(connect_acp(&ws_dir, "operator", None, None, None))
            .expect("connect_acp(None) should succeed");
        assert_eq!(res_none["changed"], true);
        {
            let store = Store::open(&ws_dir).expect("reopen store");
            let cfg: Config =
                serde_json::from_value(store::required(&store.db, "config", "runtime").unwrap().body)
                    .unwrap();
            assert_eq!(
                cfg.acp_cli.as_ref().and_then(|c| c.agent.as_deref()),
                Some("auto")
            );
            let p: Persona =
                serde_json::from_value(store::required(&store.db, "persona", "p1").unwrap().body)
                    .unwrap();
            assert_eq!(p.provider.mode, AccessMode::Acp);
            assert_eq!(p.provider.acp_agent.as_deref(), Some("auto"));
        }

        // Explicit `"auto"` also preserves `"auto"`.
        let _res_auto = rt
            .block_on(connect_acp(
                &ws_dir,
                "operator",
                Some("auto".to_owned()),
                Some("default".to_owned()),
                None,
            ))
            .expect("connect_acp(auto) should succeed");
        {
            let store = Store::open(&ws_dir).expect("reopen store");
            let cfg: Config =
                serde_json::from_value(store::required(&store.db, "config", "runtime").unwrap().body)
                    .unwrap();
            assert_eq!(
                cfg.acp_cli.as_ref().and_then(|c| c.agent.as_deref()),
                Some("auto")
            );
            let p: Persona =
                serde_json::from_value(store::required(&store.db, "persona", "p1").unwrap().body)
                    .unwrap();
            assert_eq!(p.provider.acp_agent.as_deref(), Some("auto"));
        }

        // Explicit agent pins that exact agent id.
        let res_explicit = rt
            .block_on(connect_acp(
                &ws_dir,
                "operator",
                Some("opencode".to_owned()),
                Some("default".to_owned()),
                None,
            ))
            .expect("connect_acp(opencode) should succeed");
        assert_eq!(res_explicit["changed"], true);
        {
            let store = Store::open(&ws_dir).expect("reopen store");
            let cfg: Config =
                serde_json::from_value(store::required(&store.db, "config", "runtime").unwrap().body)
                    .unwrap();
            assert_eq!(
                cfg.acp_cli.as_ref().and_then(|c| c.agent.as_deref()),
                Some("opencode")
            );
            let p: Persona =
                serde_json::from_value(store::required(&store.db, "persona", "p1").unwrap().body)
                    .unwrap();
            assert_eq!(p.provider.acp_agent.as_deref(), Some("opencode"));
        }
    }

    #[test]
    fn failover_to_acp_emits_provider_failover_with_auto() {
        let _env_lock = env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let stub_bin = create_stub_opencode_bin(tmp.path());
        let _opencode_guard = EnvVarGuard::set("OPENCODE_BIN", &stub_bin);

        let ws_dir = tmp.path().join("ws-failover");
        let mut store = seed_test_workspace(&ws_dir, false);

        let outcome = failover_to_acp(
            &mut store,
            &ws_dir,
            "w1",
            Some("auto"),
            "inv-failed-1",
            "object:0000",
            Some(1_900_000_000),
        )
        .expect("failover_to_acp should not error")
        .expect("failover_to_acp should rebind to acp:auto");

        assert_eq!(outcome.pool_id, "acp:auto");
        assert_eq!(outcome.surface, "acp");
        assert_eq!(outcome.mode, AccessMode::Acp);
        assert_eq!(outcome.personas_changed, 1);

        let cfg: Config =
            serde_json::from_value(store::required(&store.db, "config", "runtime").unwrap().body)
                .unwrap();
        assert_eq!(
            cfg.acp_cli.as_ref().and_then(|c| c.agent.as_deref()),
            Some("auto")
        );
        let p: Persona =
            serde_json::from_value(store::required(&store.db, "persona", "p1").unwrap().body)
                .unwrap();
        assert_eq!(p.provider.mode, AccessMode::Acp);
        assert_eq!(p.provider.acp_agent.as_deref(), Some("auto"));

        let body_bytes: Vec<u8> = store
            .db
            .query_row(
                "SELECT o.bytes
                 FROM events e JOIN objects o ON o.digest = e.digest
                 WHERE e.work = 'w1' AND e.kind = 'provider_failover'
                 ORDER BY e.seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("provider_failover event must be emitted");
        let event_body: Value = serde_json::from_slice(&body_bytes).expect("valid event json");
        assert_eq!(event_body["target_pool_id"], "acp:auto");
        assert_eq!(event_body["target_surface"], "acp");
        assert_eq!(event_body["failed_invocation"], "inv-failed-1");
        assert_eq!(event_body["selected"]["mode"], "acp");
        assert_eq!(event_body["selected"]["acp_agent"], "auto");

        // Confidential workspaces must never fail over to ConsumerPlan ACP.
        let conf_dir = tmp.path().join("ws-confidential");
        let mut conf_store = seed_test_workspace(&conf_dir, true);
        let conf_outcome = failover_to_acp(
            &mut conf_store,
            &conf_dir,
            "w1",
            None,
            "inv-failed-2",
            "object:0001",
            None,
        )
        .expect("confidential failover check should not error");
        assert!(conf_outcome.is_none());
    }

    #[test]
    fn discover_elastic_bindings_from_fabric_zero_http_and_strict_privacy() {
        let _env_lock = env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = create_stub_opencode_bin(tmp.path());
        let _opencode_guard = EnvVarGuard::set("OPENCODE_BIN", &stub_bin);

        let registry = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open temp fabric registry");
        let now_unix = 1_766_700_300u64;

        let local_pool = crate::fabric::EnrolledPool {
            pool_id: crate::fabric::QuotaPoolId::new("compute", "local", "box1"),
            vendor: "compute".to_owned(),
            surface: "local".to_owned(),
            role: crate::fabric::ConstitutionalRole::DirectWire,
            label: "Local Box".to_owned(),
            account_hint: "box1".to_owned(),
            endpoint: Some("http://127.0.0.1:19876/v1".to_owned()),
            default_model: Some("qwen2.5:7b".to_owned()),
            plan_slug: Some("self_hosted_private".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        let remote_safe_pool = crate::fabric::EnrolledPool {
            pool_id: crate::fabric::QuotaPoolId::new("compute", "remote", "gpu_safe"),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: crate::fabric::ConstitutionalRole::DirectWire,
            label: "Safe Remote GPU".to_owned(),
            account_hint: "gpu_safe".to_owned(),
            endpoint: Some("https://192.0.2.10:8443/v1".to_owned()),
            default_model: Some("llama-3".to_owned()),
            plan_slug: Some("self_hosted_private".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        let remote_consumer_downgraded = crate::fabric::EnrolledPool {
            pool_id: crate::fabric::QuotaPoolId::new("compute", "remote", "gpu_consumer"),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: crate::fabric::ConstitutionalRole::DirectWire,
            label: "Downgraded Consumer Remote".to_owned(),
            account_hint: "gpu_consumer".to_owned(),
            endpoint: Some("https://192.0.2.11:8443/v1".to_owned()),
            default_model: Some("llama-3".to_owned()),
            plan_slug: Some("consumer_plan".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        let disabled_remote = crate::fabric::EnrolledPool {
            pool_id: crate::fabric::QuotaPoolId::new("compute", "remote", "gpu_disabled"),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: crate::fabric::ConstitutionalRole::DirectWire,
            label: "Disabled Remote".to_owned(),
            account_hint: "gpu_disabled".to_owned(),
            endpoint: Some("https://192.0.2.12:8443/v1".to_owned()),
            default_model: None,
            plan_slug: None,
            monthly_list_usd: None,
            included_units: None,
            enabled: false,
            updated_unix: now_unix,
        };
        let workcell_pool = crate::fabric::EnrolledPool {
            pool_id: crate::fabric::QuotaPoolId::new("google", "gemini_web_tasks", "web1"),
            vendor: "google".to_owned(),
            surface: "gemini_web_tasks".to_owned(),
            role: crate::fabric::ConstitutionalRole::DelegatedWorkcell,
            label: "Gemini Browser".to_owned(),
            account_hint: "web1".to_owned(),
            endpoint: Some("https://gemini.google.com/app".to_owned()),
            default_model: None,
            plan_slug: Some("consumer_plan".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        for p in [
            &local_pool,
            &remote_safe_pool,
            &remote_consumer_downgraded,
            &disabled_remote,
            &workcell_pool,
        ] {
            registry.upsert_pool(p).expect("upsert pool");
        }

        let cfg = Config {
            working_directory: tmp.path().join("project"),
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
            provider_bindings: std::collections::BTreeMap::new(),
        };

        // Non-strict mode discovers enabled DirectWire pools + fabric:acp:auto without any HTTP probe.
        let open_discovered = discover_elastic_bindings_from_fabric(&cfg, &registry, false);
        let open_keys: Vec<&str> = open_discovered.iter().map(|(k, _)| k.as_str()).collect();
        assert!(open_keys.contains(&format!("fabric:{}", local_pool.pool_id.as_str()).as_str()));
        assert!(
            open_keys.contains(&format!("fabric:{}", remote_safe_pool.pool_id.as_str()).as_str())
        );
        assert!(open_keys
            .contains(&format!("fabric:{}", remote_consumer_downgraded.pool_id.as_str()).as_str()));
        assert!(open_keys.contains(&"fabric:acp:auto"));
        assert!(
            !open_keys.contains(&format!("fabric:{}", disabled_remote.pool_id.as_str()).as_str())
        );
        assert!(
            !open_keys.contains(&format!("fabric:{}", workcell_pool.pool_id.as_str()).as_str())
        );

        // Strict mode honors effective_privacy_tier (drops downgraded consumer_plan + drops fabric:acp:auto).
        let strict_discovered = discover_elastic_bindings_from_fabric(&cfg, &registry, true);
        let strict_keys: Vec<&str> = strict_discovered.iter().map(|(k, _)| k.as_str()).collect();
        assert!(strict_keys.contains(&format!("fabric:{}", local_pool.pool_id.as_str()).as_str()));
        assert!(
            strict_keys.contains(&format!("fabric:{}", remote_safe_pool.pool_id.as_str()).as_str())
        );
        assert!(!strict_keys
            .contains(&format!("fabric:{}", remote_consumer_downgraded.pool_id.as_str()).as_str()));
        assert!(!strict_keys.contains(&"fabric:acp:auto"));

        // Disabling all ACP surfaces suppresses fabric:acp:auto even in non-strict mode.
        for slug in [
            "opencode",
            "antigravity",
            "gemini_cli",
            "claude_subscription",
            "codex_acp",
        ] {
            registry
                .set_surface_enabled(slug, false)
                .expect("disable acp surface");
        }
        let no_acp_discovered = discover_elastic_bindings_from_fabric(&cfg, &registry, false);
        let no_acp_keys: Vec<&str> = no_acp_discovered.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!no_acp_keys.contains(&"fabric:acp:auto"));
    }

    #[test]
    fn elastic_rebind_api_key_env_persists_fabric_binding_atomically() {
        let _env_lock = env_lock();
        let _key_guard =
            EnvVarGuard::set_str("AI_PERSONAS_TEST_ELASTIC_OPENAI_KEY", "sk-test-elastic-12345");
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let ws_dir = tmp.path().join("ws-elastic-env");
        let mut store = seed_test_workspace(&ws_dir, false);
        store
            .transaction(|db| {
                let rec = store::required(db, "config", "runtime")?;
                let mut cfg: Config = serde_json::from_value(rec.body)?;
                cfg.elastic_pool_routing = true;
                store::write(db, "config", "runtime", rec.reference.revision, &cfg, None)?;
                Ok(())
            })
            .expect("enable elastic_pool_routing");

        let binding_key = "fabric:platform:platform_api:test12345678";
        let binding = crate::neural::runner::WorkspaceProviderBinding::ApiKeyEnv {
            mode: AccessMode::PlatformApiKey,
            env: "AI_PERSONAS_TEST_ELASTIC_OPENAI_KEY".to_owned(),
            model: Some("gpt-5.4".to_owned()),
        };
        let outcome = bind_single_persona_elastic_route(
            &mut store,
            "p1",
            binding_key,
            &binding,
            "elastic_rebind:test_api_key_env",
        )
        .expect("elastic rebind should succeed")
        .expect("elastic rebind should produce outcome");

        assert_eq!(outcome.binding_key, binding_key);
        assert_eq!(outcome.selected.mode, AccessMode::PlatformApiKey);
        assert_eq!(outcome.selected.model, "gpt-5.4");
        assert!(!platform_key::uses_key_file_binding(&outcome.selected));

        // Verify config:runtime persisted the auto-discovered fabric:* binding atomically.
        let persisted_cfg: Config =
            serde_json::from_value(store::required(&store.db, "config", "runtime").unwrap().body)
                .unwrap();
        assert_eq!(
            persisted_cfg.provider_bindings.get(binding_key),
            Some(&binding)
        );
        let persisted_persona: Persona =
            serde_json::from_value(store::required(&store.db, "persona", "p1").unwrap().body)
                .unwrap();
        assert_eq!(persisted_persona.provider.mode, AccessMode::PlatformApiKey);
        assert_eq!(
            persisted_persona.provider.configuration_sha256().unwrap(),
            outcome.configuration_sha256
        );
    }

    #[test]
    fn failover_to_acp_rebinds_later_persona_when_first_is_already_on_acp() {
        let _env_lock = env_lock();
        let _or_key_guard = EnvVarGuard::set_str(
            "AI_PERSONAS_TEST_OPENROUTER_FAILOVER_KEY",
            "sk-or-test-failover-12345",
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let stub_bin = create_stub_opencode_bin(tmp.path());
        let _opencode_guard = EnvVarGuard::set("OPENCODE_BIN", &stub_bin);

        let ws_dir = tmp.path().join("ws-mixed-acp-failover");
        let work_dir = ws_dir.join("project");
        std::fs::create_dir_all(&work_dir).expect("create project dir");

        let cfg = Config {
            working_directory: work_dir,
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: Some(crate::neural::runner::WorkspaceAcpConfig {
                agent: Some("auto".to_owned()),
                model: Some(DEFAULT_ACP_MODEL.to_owned()),
            }),
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: true,
            provider_bindings: std::collections::BTreeMap::new(),
        };
        let acp_provider = crate::provider::DirectSettings::acp("auto", DEFAULT_ACP_MODEL);
        let openrouter_provider = build_env_direct_settings(
            AccessMode::OpenRouterApiKey,
            "AI_PERSONAS_TEST_OPENROUTER_FAILOVER_KEY",
            DEFAULT_OPENROUTER_MODEL,
            "default",
        )
        .expect("openrouter settings");

        let mut store = Store::create(&ws_dir, |db| {
            store::write(db, "config", "runtime", 0, &cfg, None)?;
            let work = Work {
                id: "w1".into(),
                kind: ActivityKind::Task,
                original_need: "mixed persona failover test".into(),
                from_edition: None,
                materials: Vec::new(),
                requester: "operator".into(),
                phase: "open".into(),
                last_dissolution: None,
                amendments: Vec::new(),
            };
            store::write(db, "work", "w1", 0, &work, None)?;

            let make_persona = |id: &str, lifecycle: &str, provider| Persona {
                id: id.into(),
                label: id.into(),
                seed: "seed".into(),
                seed_author: "operator".into(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: lifecycle.into(),
                provider,
            };
            let retired = make_persona("aaa_retired", "retired", openrouter_provider.clone());
            let chief = make_persona("chief_editor", "active", acp_provider.clone());
            let strategist =
                make_persona("venue_strategist", "active", openrouter_provider.clone());
            store::write(db, "persona", "aaa_retired", 0, &retired, None)?;
            store::write(db, "persona", "chief_editor", 0, &chief, None)?;
            store::write(db, "persona", "venue_strategist", 0, &strategist, None)?;

            for actor in ["chief_editor", "venue_strategist"] {
                let part = Participation {
                    persona: actor.into(),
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
                store::write(db, "participation", &format!("w1/{actor}"), 0, &part, None)?;
            }
            Ok(())
        })
        .expect("create mixed test workspace");

        let chief_rev_before = store::required(&store.db, "persona", "chief_editor")
            .unwrap()
            .reference
            .revision;

        // Alphabetically first non-retired persona (`chief_editor`) is already on Acp(auto),
        // while `venue_strategist` is on OpenRouterApiKey. Failover MUST NOT short-circuit!
        let outcome = failover_to_acp(
            &mut store,
            &ws_dir,
            "w1",
            Some("auto"),
            "inv-openrouter-402",
            "object:0000",
            None,
        )
        .expect("failover_to_acp should not error")
        .expect("failover_to_acp must rebind venue_strategist instead of short-circuiting");

        assert_eq!(outcome.detail["changed"], true);
        assert_eq!(outcome.mode, AccessMode::Acp);
        assert_eq!(outcome.personas_changed, 1);
        assert_eq!(outcome.detail["previous"]["mode"], "open_router_api_key");
        assert_eq!(outcome.detail["selected"]["mode"], "acp");
        assert_eq!(outcome.detail["selected"]["acp_agent"], "auto");

        // `venue_strategist` is rebound to Acp(auto).
        let strategist_after: Persona = serde_json::from_value(
            store::required(&store.db, "persona", "venue_strategist")
                .unwrap()
                .body,
        )
        .unwrap();
        assert_eq!(strategist_after.provider.mode, AccessMode::Acp);
        assert_eq!(strategist_after.provider.acp_agent.as_deref(), Some("auto"));

        // Healthy ACP peer `chief_editor` was NOT spuriously rewritten/bumped.
        let chief_rec_after = store::required(&store.db, "persona", "chief_editor").unwrap();
        assert_eq!(chief_rec_after.reference.revision, chief_rev_before);

        // Retired persona stays frozen on its historical binding.
        let retired_after: Persona = serde_json::from_value(
            store::required(&store.db, "persona", "aaa_retired")
                .unwrap()
                .body,
        )
        .unwrap();
        assert_eq!(retired_after.provider.mode, AccessMode::OpenRouterApiKey);

        // Now that ALL non-retired personas match Acp(auto), a repeat failover cleanly short-circuits.
        let repeat = failover_to_acp(
            &mut store,
            &ws_dir,
            "w1",
            Some("auto"),
            "inv-openrouter-402-repeat",
            "object:0001",
            None,
        )
        .expect("repeat failover_to_acp should not error");
        assert!(repeat.is_none());
    }

    #[test]
    fn cross_provider_model_slugs_never_leak_into_cloud_apis_or_codex() {
        use crate::fabric::PoolSurfaceKind;
        let _env_lock = env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let _openai_guard = EnvVarGuard::set_str(
            "AI_PERSONAS_TEST_SLUG_OPENAI_KEY",
            "sk-test-slug-openai-12345",
        );

        // 1. Direct unit check of `resolve_failover_model_for_surface` for PlatformApi & Codex.
        for surface in [
            PoolSurfaceKind::PlatformApi,
            PoolSurfaceKind::ChatgptCodexResponses,
        ] {
            for bad in [
                "default",
                "DEFAULT",
                "qwen2.5:7b",
                "llama3.2:latest",
                "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M",
                "openai/gpt-5.4",
                "claude-sonnet-4-5",
                "gemini-2.5-flash",
            ] {
                assert_eq!(
                    resolve_failover_model_for_surface(surface, Some(bad), &[]),
                    Some(DEFAULT_OPENAI_MODEL.to_owned()),
                    "surface {surface:?} must reject incompatible slug {bad:?}"
                );
            }
            assert_eq!(
                resolve_failover_model_for_surface(surface, Some("gpt-5.3-codex"), &[]),
                Some("gpt-5.3-codex".to_owned())
            );
        }

        // 2. OpenRouter must reject `"default"`, Ollama tags, and local HuggingFace/GGUF slugs,
        //    while accepting valid OpenRouter `<provider>/<model>` slugs.
        for bad_or in [
            "default",
            "qwen2.5:7b",
            "qwen/qwen2.5:7b",
            "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M",
            "unsloth/Qwen3.5-9B-GGUF",
            "unsloth/qwen3-8b-gguf",
            "Qwen/Qwen2.5-7B-Instruct",
        ] {
            assert_eq!(
                resolve_failover_model_for_surface(PoolSurfaceKind::OpenRouterApi, Some(bad_or), &[]),
                Some(DEFAULT_OPENROUTER_MODEL.to_owned()),
                "OpenRouter must reject incompatible slug {bad_or:?}"
            );
        }
        assert_eq!(
            resolve_failover_model_for_surface(
                PoolSurfaceKind::OpenRouterApi,
                Some("anthropic/claude-sonnet-4-5"),
                &[]
            ),
            Some("anthropic/claude-sonnet-4-5".to_owned())
        );
        assert_eq!(
            resolve_failover_model_for_surface(
                PoolSurfaceKind::OpenRouterApi,
                Some("deepseek/deepseek-r1:free"),
                &[]
            ),
            Some("deepseek/deepseek-r1:free".to_owned())
        );

        // 3. `resolve_elastic_binding_settings`: Acp("default") and LocalLlm("qwen2.5:7b")
        //    rebounding to PlatformKeyFile / ApiKeyEnv must pick valid provider defaults.
        let work_dir = tmp.path().join("project");
        std::fs::create_dir_all(&work_dir).expect("create work dir");
        let keys_dir = tmp.path().join("keys");
        std::fs::create_dir_all(&keys_dir).expect("create keys dir");
        let openai_key_file =
            platform_key::save_private_key(&keys_dir.join("openai.key"), "sk-test-keyfile-12345")
                .expect("save openai key");
        let openrouter_key_file = platform_key::save_private_key(
            &keys_dir.join("openrouter.key"),
            "sk-or-test-keyfile-12345",
        )
        .expect("save openrouter key");

        let cfg = Config {
            working_directory: work_dir,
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
            provider_bindings: std::collections::BTreeMap::new(),
        };

        let acp_current = crate::provider::DirectSettings::acp("auto", "default");
        let local_current = crate::provider::DirectSettings::local_llm(
            DEFAULT_LOCAL_LLM_ENDPOINT,
            "qwen2.5:7b",
            "default",
        )
        .expect("local_llm settings");

        let platform_key_binding = crate::neural::runner::WorkspaceProviderBinding::PlatformKeyFile {
            path: openai_key_file,
        };
        let platform_env_binding = crate::neural::runner::WorkspaceProviderBinding::ApiKeyEnv {
            mode: AccessMode::PlatformApiKey,
            env: "AI_PERSONAS_TEST_SLUG_OPENAI_KEY".to_owned(),
            model: None,
        };
        let openrouter_key_binding =
            crate::neural::runner::WorkspaceProviderBinding::OpenRouterKeyFile {
                path: openrouter_key_file,
            };

        for current in [&acp_current, &local_current] {
            let resolved_kf =
                resolve_elastic_binding_settings(&cfg, &platform_key_binding, current)
                    .expect("platform keyfile resolve")
                    .expect("platform keyfile settings");
            assert_eq!(resolved_kf.mode, AccessMode::PlatformApiKey);
            assert_eq!(resolved_kf.model, DEFAULT_OPENAI_MODEL);

            let resolved_env =
                resolve_elastic_binding_settings(&cfg, &platform_env_binding, current)
                    .expect("platform env resolve")
                    .expect("platform env settings");
            assert_eq!(resolved_env.mode, AccessMode::PlatformApiKey);
            assert_eq!(resolved_env.model, DEFAULT_OPENAI_MODEL);

            let resolved_or =
                resolve_elastic_binding_settings(&cfg, &openrouter_key_binding, current)
                    .expect("openrouter keyfile resolve")
                    .expect("openrouter keyfile settings");
            assert_eq!(resolved_or.mode, AccessMode::OpenRouterApiKey);
            assert_eq!(resolved_or.model, DEFAULT_OPENROUTER_MODEL);
        }
    }

    #[test]
    fn failover_to_acp_respects_disabled_surface_and_skips_noop_event() {
        let _env_lock = env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_guard = EnvVarGuard::set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let stub_bin = create_stub_opencode_bin(tmp.path());
        let _opencode_guard = EnvVarGuard::set("OPENCODE_BIN", &stub_bin);

        // 1. Explicitly disabling `opencode` blocks explicit `failover_to_acp(Some("opencode"))`.
        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        reg.set_surface_enabled("opencode", false)
            .expect("disable opencode");
        let ws_disabled = tmp.path().join("ws-disabled-acp");
        let mut store_disabled = seed_test_workspace(&ws_disabled, false);
        let denied = failover_to_acp(
            &mut store_disabled,
            &ws_disabled,
            "w1",
            Some("opencode"),
            "inv-disabled-1",
            "object:0000",
            None,
        )
        .expect("disabled acp failover check should not error");
        assert!(
            denied.is_none(),
            "explicitly disabled ACP surface must not be selected by failover_to_acp"
        );

        // 2. Re-enable `opencode`, and seed a workspace whose `config:runtime` still points to
        //    `local_llm` while every non-retired persona is ALREADY on `Acp(auto)`.
        //    `failover_to_acp` must NOT emit a bogus no-op `provider_failover` event (`changed: true` with 0 personas).
        reg.set_surface_enabled("opencode", true)
            .expect("re-enable opencode");
        let ws_noop = tmp.path().join("ws-noop-acp");
        let mut store_noop = seed_test_workspace(&ws_noop, false);
        store_noop
            .transaction(|db| {
                let rec = store::required(db, "persona", "p1")?;
                let mut p: Persona = serde_json::from_value(rec.body)?;
                p.provider = crate::provider::DirectSettings::acp("auto", DEFAULT_ACP_MODEL);
                store::write(db, "persona", "p1", rec.reference.revision, &p, None)?;
                Ok(())
            })
            .expect("rebind p1 to acp(auto) leaving config:runtime on local_llm");

        let noop_outcome = failover_to_acp(
            &mut store_noop,
            &ws_noop,
            "w1",
            Some("auto"),
            "inv-noop-1",
            "object:0000",
            None,
        )
        .expect("noop failover_to_acp should not error");
        assert!(
            noop_outcome.is_none(),
            "failover must return None when all active personas already match the target route"
        );
        let failover_events: i64 = store_noop
            .db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE work = 'w1' AND kind = 'provider_failover'",
                [],
                |r| r.get(0),
            )
            .expect("count provider_failover events");
        assert_eq!(
            failover_events, 0,
            "must not emit a bogus no-op provider_failover event when 0 personas changed"
        );
    }

    #[test]
    fn persona_matches_bound_route_checks_model_effort_and_custom_headers() {
        let mut base_headers = std::collections::BTreeMap::new();
        base_headers.insert("X-Tenant".to_owned(), "alpha".to_owned());
        let bound = crate::provider::DirectSettings::remote_endpoint(
            "http://127.0.0.1:18088/v1",
            "model-a",
            "default",
            None,
            None,
            base_headers.clone(),
        )
        .expect("bound remote settings");
        let mut persona = Persona {
            id: "p1".into(),
            label: "P1".into(),
            seed: "seed".into(),
            seed_author: "operator".into(),
            origin: PersonaOrigin::FreshSeed,
            model: None,
            epoch: 0,
            lifecycle: "active".into(),
            provider: bound.clone(),
        };
        assert!(persona_matches_bound_route(&persona, &bound));

        // Different model must NOT match.
        persona.provider.model = "model-b".to_owned();
        assert!(!persona_matches_bound_route(&persona, &bound));
        persona.provider.model = "model-a".to_owned();

        // Different effort must NOT match.
        persona.provider.effort = "high".to_owned();
        assert!(!persona_matches_bound_route(&persona, &bound));
        persona.provider.effort = "default".to_owned();

        // Different custom_headers must NOT match.
        persona
            .provider
            .custom_headers
            .insert("X-Tenant".to_owned(), "beta".to_owned());
        assert!(!persona_matches_bound_route(&persona, &bound));
    }

    #[test]
    fn probe_remote_endpoint_blocks_redirects_and_oversized_bodies() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 1. 302 redirect must NOT be followed to a reachable target server.
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind target server");
        let target_addr = target_listener.local_addr().expect("target addr");
        let target_hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let target_hit_bg = target_hit.clone();
        let target_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = target_listener.accept() {
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n > 0 && std::str::from_utf8(&buf[..n]).is_ok_and(|s| s.contains("/leak")) {
                    target_hit_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                    let body = r#"{"data":[{"id":"leaked-model"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
        let redirect_addr = redirect_listener.local_addr().expect("local addr");
        let redirect_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = redirect_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let redirect_res = probe_remote_endpoint_models_blocking(
            &format!("http://{redirect_addr}/v1"),
            Some("secret-bearer"),
            &Default::default(),
        );
        let _ = redirect_thread.join();
        let _ = std::net::TcpStream::connect(target_addr);
        let _ = target_thread.join();
        assert!(
            redirect_res.is_none(),
            "3xx redirect responses must be rejected without following"
        );
        assert!(
            !target_hit.load(std::sync::atomic::Ordering::SeqCst),
            "redirect target must never receive a forwarded request or credentials"
        );

        // 2. Oversized (> 2 MiB) Content-Length must be rejected.
        let big_listener = TcpListener::bind("127.0.0.1:0").expect("bind oversized server");
        let big_addr = big_listener.local_addr().expect("local addr");
        let big_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = big_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_REMOTE_MODELS_RESPONSE_BYTES + 1024
                );
                let _ = stream.write_all(hdr.as_bytes());
            }
        });
        let big_res = probe_remote_endpoint_models_blocking(
            &format!("http://{big_addr}/v1"),
            None,
            &Default::default(),
        );
        let _ = big_thread.join();
        assert!(
            big_res.is_none(),
            "oversized remote /models response must be rejected"
        );
    }
}
