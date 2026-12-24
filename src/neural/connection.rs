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
    ProviderConfig(crate::provider::DirectSettings),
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
}

fn validate_ollama_model_tag(tag: &str) -> std::result::Result<(), String> {
    let trimmed = tag.trim();
    if trimmed.is_empty()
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
        AccessMode::LocalLlm | AccessMode::ColabCli | AccessMode::RemoteEndpoint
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
        AccessMode::LocalLlm | AccessMode::ColabCli => "default",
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
    let prior = store::required(&store.db, "config", "runtime")?;
    let mut cfg: Config = serde_json::from_value(prior.body)?;
    let mut first: Option<Persona> = None;
    for rec in store::list(&store.db, "persona")? {
        let p: Persona = serde_json::from_value(rec.body)?;
        if p.lifecycle != "retired" {
            first = Some(p);
            break;
        }
    }
    let first = first.ok_or_else(|| failure("This workspace has no non-retired personas"))?;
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
                bound: settings,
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
        bound,
    } = selected;
    let same_config = cfg.auth_route == auth_route
        && cfg.platform_key_file == key_file
        && cfg.openrouter_key_file == openrouter_file
        && cfg.anthropic_key_file == anthropic_file
        && cfg.gemini_key_file == gemini_file
        && cfg.remote_endpoint == remote_endpoint
        && cfg.local_llm == local_llm
        && cfg.colab_cli == colab_cli;
    let same_remote_endpoint = match (&cfg.remote_endpoint, &remote_endpoint) {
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
    let same_local_endpoint = match (&cfg.local_llm, &local_llm) {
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
    let same_colab_endpoint = match (&cfg.colab_cli, &colab_cli) {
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
    let same_provider_route = cfg.auth_route == auth_route
        && cfg.platform_key_file == key_file
        && cfg.openrouter_key_file == openrouter_file
        && cfg.anthropic_key_file == anthropic_file
        && cfg.gemini_key_file == gemini_file
        && same_remote_endpoint
        && same_local_endpoint
        && same_colab_endpoint;
    cfg.auth_route = auth_route;
    cfg.platform_key_file = key_file;
    cfg.openrouter_key_file = openrouter_file;
    cfg.anthropic_key_file = anthropic_file;
    cfg.gemini_key_file = gemini_file;
    cfg.remote_endpoint = remote_endpoint;
    cfg.local_llm = local_llm;
    cfg.colab_cli = colab_cli;
    cfg.validate_route_exclusivity()?;
    store.transaction(|db| {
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
        let config = if same_config { prior.reference.clone() } else {
            store::write(db, "config", "runtime", prior.reference.revision, &cfg, None)?
        };
        let mut changes = Vec::new();
        let mut retired_skipped = Vec::new();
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
            let same_source = match (&p.provider.credentials, &next.credentials) {
                (CredentialReference::EphemeralAuthOnly { grant: a, .. },
                 CredentialReference::EphemeralAuthOnly { grant: b, .. }) => a == b,
                (CredentialReference::OAuth { grant: g1, token_env: t1, account_env: a1, expires_at_unix: e1 },
                 CredentialReference::OAuth { grant: g2, token_env: t2, account_env: a2, expires_at_unix: e2 }) => {
                    g1 == g2 && t1 == t2 && a1 == a2 && e1 == e2
                }
                (CredentialReference::ApiKey { key_env: a, account_env: b },
                 CredentialReference::ApiKey { key_env: c, account_env: d }) => a == c && b == d,
                _ => false,
            };
            if same_provider_route && previous_mode == next.mode
                && p.provider.model == next.model
                && p.provider.effort == next.effort
                && p.provider.max_output_tokens == next.max_output_tokens
                && p.provider.endpoint_url == next.endpoint_url
                && p.provider.custom_headers == next.custom_headers
                && same_source && p.provider.evidence.account_env == next.evidence.account_env
                && p.provider.evidence.account_sha256 == next.evidence.account_sha256 {
                continue;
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
                .unwrap_or("Workspace provider/connection change");
            let config_record = json!({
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
                    "account_sha256": previous_account_sha256,
                },
                "selected": {
                    "mode": p.provider.mode,
                    "transport_profile": p.provider.evidence.transport_profile,
                    "model": p.provider.model,
                    "effort": p.provider.effort,
                    "endpoint_url": selected_endpoint_url,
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
        let mut result = json!({
            "workspace_connection": name,
            "mode": bound.mode,
            "transport_profile": bound.evidence.transport_profile,
            "prior_config": prior.reference.handle(),
            "config": config.handle(),
            "operator": operator,
            "personas_changed": changes,
            "retired_personas_skipped": retired_skipped,
            "changed": !same_config || !changes.is_empty(),
            "inference_started": false,
            "stopped_participations_resumed": false,
            "character_weights_unchanged": true,
            "fresh_live_proof_required": true,
        });
        if let Some(ov) = overrides {
            result["models_updated"] = json!({
                "model": trimmed_nonempty(ov.model.as_deref()),
                "effort": trimmed_nonempty(ov.effort.as_deref()),
            });
        }
        if result["changed"] == true {
            store::event(db, "", operator, operator, "workspace_connection_changed", &result, None)?;
        }
        Ok(result)
    })
}

fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary}.exe"));
            if exe.is_file() {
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
        candidates.into_iter().find(|p| p.is_file())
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
    for path in candidate_key_files(filename) {
        if path.is_file() && platform_key::read_key_for_mode(mode, &path).is_ok() {
            return Some(path);
        }
    }
    None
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

pub(super) fn discover_logged_in_subscription() -> Option<DiscoveredSubscription> {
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

    let local_status = crate::local_llm::runtime::probe_server_blocking(DEFAULT_LOCAL_LLM_ENDPOINT);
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

    if let Some(auth_route) = discover_codex_route() {
        return Some(DiscoveredSubscription {
            source: "codex_oauth",
            model_override: Some(DEFAULT_OPENAI_MODEL.to_owned()),
            route: Route::Codex(auth_route),
        });
    }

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
                route: Route::ProviderConfig(settings),
            });
        }
    }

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
                route: Route::ProviderConfig(settings),
            });
        }
    }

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
                    route: Route::ProviderConfig(settings),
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
                route: Route::ProviderConfig(settings),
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

    None
}

pub fn auto_bind_logged_in_subscription(root: &Path) -> Result<Option<Value>> {
    let Some(discovered) = discover_logged_in_subscription() else {
        return Ok(None);
    };
    let mut store = Store::open(root)?;
    let lock = RunnerLock::acquire(&store.root)?;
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
