//! Machine boundary for a later dialogue. No interactive shell or credential input.
mod cli {
    use ai_personas::{
        auth::onboarding as backend,
        provider::{
            AccessMode, AccountBindingReference, Cancellation, CapabilityEvidence,
            CredentialReference, DirectSettings, Failure, ProviderError, SecretReference,
        },
    };
    use clap::{error::ErrorKind, Parser, Subcommand, ValueEnum};
    use serde::Serialize;
    use serde_json::{json, Value};
    use std::{collections::BTreeMap, path::PathBuf};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum ApiKeyProvider {
        #[value(name = "openai")]
        Openai,
        #[value(name = "openrouter")]
        Openrouter,
        #[value(name = "anthropic")]
        Anthropic,
        #[value(name = "gemini")]
        Gemini,
        #[value(name = "remote")]
        Remote,
    }

    impl ApiKeyProvider {
        fn access_mode(self) -> AccessMode {
            match self {
                Self::Openai => AccessMode::PlatformApiKey,
                Self::Openrouter => AccessMode::OpenRouterApiKey,
                Self::Anthropic => AccessMode::AnthropicApiKey,
                Self::Gemini => AccessMode::GeminiApiKey,
                Self::Remote => AccessMode::RemoteEndpoint,
            }
        }

        fn default_key_env(self) -> &'static str {
            match self {
                Self::Openai => "OPENAI_API_KEY",
                Self::Openrouter => "OPENROUTER_API_KEY",
                Self::Anthropic => "ANTHROPIC_API_KEY",
                Self::Gemini => "GEMINI_API_KEY",
                Self::Remote => "REMOTE_API_KEY",
            }
        }
    }

    #[derive(Parser)]
    #[command(name = "personas-provider", version, about = "Provider setup and optional capability checks", after_help = backend::COST_NOTICE)]
    struct Cli {
        /// Selected vault; relative paths and existing aliases are accepted.
        #[arg(long, global = true)]
        vault: Option<PathBuf>,
        #[command(subcommand)]
        command: Command,
    }
    #[derive(Subcommand)]
    enum Command {
        /// Read selected Codex account metadata, or sign in without exporting tokens.
        AccountCodex {
            #[arg(long)]
            codex_executable: PathBuf,
            #[arg(long)]
            host_home: PathBuf,
            #[arg(long)]
            codex_home: PathBuf,
            /// Start browser sign-in. Authorization events are JSON lines on stderr.
            #[arg(long)]
            sign_in: bool,
            /// Use device-code sign-in instead of a local browser callback.
            #[arg(long, requires = "sign_in")]
            device_code: bool,
        },
        /// Discover Codex model names, reasoning options and defaults. No model call.
        CatalogueCodex {
            #[arg(long)]
            codex_executable: PathBuf,
            #[arg(long)]
            host_home: PathBuf,
            #[arg(long)]
            codex_home: PathBuf,
        },
        /// Use an existing Codex ChatGPT login for direct inference. No model call.
        ConfigureCodex {
            #[arg(long)]
            codex_executable: PathBuf,
            #[arg(long)]
            host_home: PathBuf,
            #[arg(long)]
            codex_home: PathBuf,
            #[arg(long)]
            model: String,
            #[arg(long)]
            effort: String,
        },
        /// Generate settings for explicit model/effort choices. No catalogue or inference.
        Configure {
            #[arg(long)]
            model: String,
            #[arg(long)]
            effort: String,
        },
        /// Generate DirectSettings JSON with automatic SHA-256 account binding for BYOK API keys or remote endpoints. No model call.
        ConfigureApiKey {
            /// Target provider surface: openai, openrouter, anthropic, gemini, or remote.
            #[arg(long, value_enum)]
            provider: ApiKeyProvider,
            #[arg(long)]
            model: String,
            #[arg(long, default_value = "default")]
            effort: String,
            /// Environment variable holding the API key (read locally to compute SHA-256 account binding; never written to output).
            #[arg(long, conflicts_with = "key_file")]
            key_env: Option<String>,
            /// Private API key file (read locally to compute SHA-256 account binding; never written to output).
            #[arg(long, conflicts_with = "key_env")]
            key_file: Option<PathBuf>,
            /// Remote endpoint base URL (required for `--provider remote`; rejected for cloud presets).
            #[arg(long)]
            endpoint: Option<String>,
            /// Optional custom HTTP header (`Name=Value` or `Name: Value`) for `--provider remote` (repeatable).
            #[arg(long = "header")]
            headers: Vec<String>,
            /// Optional path to write the DirectSettings JSON file (no secrets).
            #[arg(long)]
            out: Option<PathBuf>,
        },
        /// Read the selected account's LIVE catalogue. No inference.
        Catalogue,
        /// Retain a plan and return its exact request identity digest; no inference.
        Plan {
            #[arg(long)]
            id: String,
            #[arg(long)]
            catalogue_sha256: Option<String>,
            #[arg(long)]
            model: String,
            /// Unverified candidate, not an assertion of model support. No default.
            #[arg(long)]
            effort: String,
        },
        /// Consume one exact plan once; MAY consume plan usage. No automatic retries.
        Probe {
            #[arg(long)]
            id: String,
            #[arg(long)]
            plan_sha256: String,
        },
        /// Retained historical metadata only. Never replays or resolves credentials.
        ProbeStatus {
            #[arg(long)]
            id: String,
            #[arg(long)]
            plan_sha256: String,
        },
        /// Generate native DirectSettings from exact completed proof; no secrets.
        /// Does not save a runtime configuration or grant runtime sharing/funding.
        Configuration {
            #[arg(long)]
            id: String,
            #[arg(long)]
            plan_sha256: String,
        },
        /// Diagnose same-account expiry rebinding; never refreshes or migrates.
        RenewalStatus {
            #[arg(long)]
            saved_config: PathBuf,
        },
    }
    fn value(v: impl Serialize) -> backend::Result<Value> {
        serde_json::to_value(v).map_err(|_| backend::Code::InvalidState)
    }
    #[cfg(unix)]
    async fn next_signal(
        sigint: &mut Option<tokio::signal::unix::Signal>,
        sigterm: &mut Option<tokio::signal::unix::Signal>,
    ) -> i32 {
        match (sigint.as_mut(), sigterm.as_mut()) {
            (Some(i), Some(t)) => tokio::select! {
                _ = i.recv() => 130,
                _ = t.recv() => 143,
            },
            (Some(i), None) => {
                let _ = i.recv().await;
                130
            }
            (None, Some(t)) => {
                let _ = t.recv().await;
                143
            }
            (None, None) => {
                let _ = tokio::signal::ctrl_c().await;
                130
            }
        }
    }
    #[cfg(not(unix))]
    async fn next_signal() -> i32 {
        let _ = tokio::signal::ctrl_c().await;
        130
    }
    async fn cancelled_watch(rx: &mut tokio::sync::watch::Receiver<bool>) {
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
    fn parse_custom_headers(raw_headers: &[String]) -> backend::Result<BTreeMap<String, String>> {
        let mut headers = BTreeMap::new();
        for item in raw_headers {
            let (name, value) = item
                .split_once('=')
                .or_else(|| item.split_once(':'))
                .ok_or(backend::Code::InvalidRequest)?;
            let name = name.trim();
            let value = value.trim();
            if name.is_empty()
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
                || value.chars().any(char::is_control)
            {
                return Err(backend::Code::InvalidRequest);
            }
            headers.insert(name.to_owned(), value.to_owned());
        }
        Ok(headers)
    }

    fn valid_env_name(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_uppercase() || (i > 0 && b.is_ascii_digit()))
    }

    fn map_provider_error(err: ProviderError) -> backend::Code {
        match err {
            ProviderError::Rejected(Failure::CredentialMissing | Failure::InvalidCredential) => {
                backend::Code::CredentialUnavailable
            }
            ProviderError::Rejected(Failure::CredentialExpired) => backend::Code::CredentialExpired,
            ProviderError::Rejected(Failure::Cancelled) => backend::Code::Cancelled,
            _ => backend::Code::InvalidRequest,
        }
    }

    fn configure_api_key(
        provider: ApiKeyProvider,
        model: &str,
        effort: &str,
        key_env: Option<&str>,
        key_file: Option<&std::path::Path>,
        endpoint: Option<&str>,
        raw_headers: &[String],
        out: Option<&std::path::Path>,
    ) -> backend::Result<DirectSettings> {
        let model = model.trim();
        let effort = effort.trim();
        if model.is_empty() || effort.is_empty() {
            return Err(backend::Code::InvalidRequest);
        }
        if provider == ApiKeyProvider::Remote {
            if endpoint.is_none_or(|e| e.trim().is_empty()) {
                return Err(backend::Code::InvalidRequest);
            }
        } else if endpoint.is_some() || !raw_headers.is_empty() {
            return Err(backend::Code::InvalidRequest);
        }
        let custom_headers = parse_custom_headers(raw_headers)?;
        let mode = provider.access_mode();

        let key_binding: Option<(String, String)> = if let Some(path) = key_file {
            let key = ai_personas::neural::platform_key::read_key_for_mode(mode, path)
                .map_err(|_| backend::Code::CredentialUnavailable)?;
            let sha = ai_personas::store::sha256_bytes(key.as_bytes());
            Some((provider.default_key_env().to_owned(), sha))
        } else if let Some(env_raw) = key_env {
            let env_name = env_raw.trim();
            if !valid_env_name(env_name) {
                return Err(backend::Code::InvalidRequest);
            }
            let raw = std::env::var(env_name).map_err(|_| backend::Code::CredentialUnavailable)?;
            let key = raw.trim();
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(backend::Code::CredentialUnavailable);
            }
            let sha = ai_personas::store::sha256_bytes(key.as_bytes());
            Some((env_name.to_owned(), sha))
        } else if provider == ApiKeyProvider::Remote {
            None
        } else {
            let env_name = provider.default_key_env();
            let raw = std::env::var(env_name).map_err(|_| backend::Code::CredentialUnavailable)?;
            let key = raw.trim();
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(backend::Code::CredentialUnavailable);
            }
            let sha = ai_personas::store::sha256_bytes(key.as_bytes());
            Some((env_name.to_owned(), sha))
        };

        let settings = match provider {
            ApiKeyProvider::Anthropic => {
                let (env_name, sha) = key_binding.ok_or(backend::Code::CredentialUnavailable)?;
                DirectSettings::anthropic_api_key(model, effort, &env_name, &sha)
                    .map_err(map_provider_error)?
            }
            ApiKeyProvider::Gemini => {
                let (env_name, sha) = key_binding.ok_or(backend::Code::CredentialUnavailable)?;
                DirectSettings::gemini_api_key(model, effort, &env_name, &sha)
                    .map_err(map_provider_error)?
            }
            ApiKeyProvider::Remote => {
                let ep = endpoint
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or(backend::Code::InvalidRequest)?;
                match key_binding {
                    Some((env_name, sha)) => DirectSettings::remote_endpoint(
                        ep,
                        model,
                        effort,
                        Some(&env_name),
                        Some(&sha),
                        custom_headers,
                    )
                    .map_err(map_provider_error)?,
                    None => DirectSettings::remote_endpoint(
                        ep,
                        model,
                        effort,
                        None,
                        None,
                        custom_headers,
                    )
                    .map_err(map_provider_error)?,
                }
            }
            ApiKeyProvider::Openai | ApiKeyProvider::Openrouter => {
                let (env_name, sha) = key_binding.ok_or(backend::Code::CredentialUnavailable)?;
                let key_ref = SecretReference { env: env_name };
                let s = DirectSettings {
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
                    evidence: CapabilityEvidence {
                        mode,
                        model: model.to_owned(),
                        efforts: Default::default(),
                        account_env: AccountBindingReference::Environment(key_ref),
                        account_sha256: sha,
                        transport_profile: mode.profile().to_owned(),
                        catalog_evidence_sha256: None,
                        structured_output_evidence_sha256: None,
                    },
                };
                s.validate().map_err(map_provider_error)?;
                s
            }
        };

        if let Some(out_path) = out {
            if out_path.as_os_str().is_empty() {
                return Err(backend::Code::InvalidRequest);
            }
            if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|_| backend::Code::InvalidRequest)?;
            }
            let mut bytes =
                serde_json::to_vec_pretty(&settings).map_err(|_| backend::Code::InvalidState)?;
            bytes.push(b'\n');
            std::fs::write(out_path, bytes).map_err(|_| backend::Code::InvalidRequest)?;
        }

        Ok(settings)
    }

    async fn run(
        cli: Cli,
        cancellation: Cancellation,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> backend::Result<Value> {
        if let Command::ConfigureApiKey {
            provider,
            model,
            effort,
            key_env,
            key_file,
            endpoint,
            headers,
            out,
        } = &cli.command
        {
            if cli.vault.is_some() {
                return Err(backend::Code::InvalidRequest);
            }
            let settings = configure_api_key(
                *provider,
                model,
                effort,
                key_env.as_deref(),
                key_file.as_deref(),
                endpoint.as_deref(),
                headers,
                out.as_deref(),
            )?;
            return value(settings);
        }
        if let Command::AccountCodex { codex_executable, host_home, codex_home, sign_in, device_code } = &cli.command {
            if cli.vault.is_some() { return Err(backend::Code::InvalidRequest); }
            let (executable, home, state, login) = (codex_executable.clone(), host_home.clone(), codex_home.clone(), sign_in.then_some(*device_code));
            return tokio::task::spawn_blocking(move || ai_personas::auth::codex_account(
                &executable, &home, &state, login, cancellation, |event| eprintln!("{event}"),
            )).await.map_err(|_| backend::Code::CredentialUnavailable)?;
        }
        if let Command::CatalogueCodex { codex_executable, host_home, codex_home } = &cli.command {
            if cli.vault.is_some() {
                return Err(backend::Code::InvalidRequest);
            }
            let (executable, home, state) = (codex_executable.clone(), host_home.clone(), codex_home.clone());
            return value(tokio::task::spawn_blocking(move || ai_personas::auth::catalogue_codex_cancellable(
                &executable, &home, &state, cancellation,
            )).await.map_err(|_| backend::Code::CatalogueUnavailable)??);
        }
        if let Command::ConfigureCodex { codex_executable, host_home, codex_home, model, effort } = &cli.command {
            if cli.vault.is_some() {
                return Err(backend::Code::InvalidRequest);
            }
            let (executable, home, state, model, effort) = (
                codex_executable.clone(),
                host_home.clone(),
                codex_home.clone(),
                model.clone(),
                effort.clone(),
            );
            return value(
                tokio::task::spawn_blocking(move || {
                    ai_personas::auth::configure_codex_cancellable(
                        &executable,
                        &home,
                        &state,
                        &model,
                        &effort,
                        cancellation,
                    )
                })
                .await
                .map_err(|_| backend::Code::CredentialUnavailable)?
                .map_err(|error| match error {
                    ai_personas::provider::ProviderError::Rejected(ai_personas::provider::Failure::Configuration) => backend::Code::InvalidRequest,
                    ai_personas::provider::ProviderError::Rejected(ai_personas::provider::Failure::CredentialExpired) => backend::Code::CredentialExpired,
                    ai_personas::provider::ProviderError::Rejected(ai_personas::provider::Failure::Cancelled) => backend::Code::Cancelled,
                    _ => backend::Code::CredentialUnavailable,
                })?,
            );
        }
        // Global Clap options cannot be required. Enforce explicit selection here,
        // before any backend or path access; help exits before calling run.
        let vault = cli.vault.as_deref().ok_or(backend::Code::InvalidRequest)?;
        // Explicit commands retain their actual evidence without another approval flag.
        let mut host = backend::Backend::open(vault)?;
        match cli.command {
            Command::ConfigureCodex { .. }
            | Command::CatalogueCodex { .. }
            | Command::AccountCodex { .. }
            | Command::ConfigureApiKey { .. } => unreachable!("handled before vault access"),
            Command::Configure { model, effort } => value(host.configure(&model, &effort)?),
            Command::Catalogue => {
                let view = tokio::select! {
                    biased;
                    _ = cancelled_watch(&mut cancel_rx) => return Err(backend::Code::Cancelled),
                    res = host.catalogue() => res?,
                };
                value(view)
            }
            Command::Plan {
                id,
                catalogue_sha256,
                model,
                effort,
            } => value(host.plan(backend::PlanRequest {
                id,
                catalogue_sha256,
                model,
                effort,
            })?),
            Command::Probe {
                id,
                plan_sha256,
            } => value(
                host.execute(&id, &plan_sha256, cancellation)
                .await?,
            ),
            Command::ProbeStatus { id, plan_sha256 } => {
                value(host.probe_status(&id, &plan_sha256)?)
            }
            Command::Configuration { id, plan_sha256 } => {
                value(host.configuration(&id, &plan_sha256)?)
            }
            Command::RenewalStatus { saved_config } => {
                let bytes = std::fs::read(&saved_config)
                    .map_err(|_| backend::Code::InvalidRequest)?;
                if bytes.len() > 32_768 {
                    return Err(backend::Code::InvalidRequest);
                }
                let saved_value = ai_personas::files::parse_json_unique(&bytes)
                    .map_err(|_| backend::Code::InvalidRequest)?;
                let saved: ai_personas::provider::DirectSettings =
                    serde_json::from_value(saved_value)
                        .map_err(|_| backend::Code::InvalidRequest)?;
                value(host.renewal_status(&saved)?)
            }
        }
    }
    pub async fn main() -> i32 {
        let cli = match Cli::try_parse() {
            Ok(v) => v,
            Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
                let _ = e.print();
                return 0;
            }
            Err(_) => {
                eprintln!(
                    "{}",
                    json!({"status":"error","code":"invalid_arguments","automatic_retry":false})
                );
                return 2;
            }
        };
        let cancellation = Cancellation::default();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        #[cfg(unix)]
        let result = {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigint = signal(SignalKind::interrupt()).ok();
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let running = run(cli, cancellation.clone(), cancel_rx);
            tokio::pin!(running);
            tokio::select! {
                biased;
                _ = next_signal(&mut sigint, &mut sigterm) => {
                    cancellation.cancel();
                    let _ = cancel_tx.send_replace(true);
                    tokio::select! {
                        biased;
                        code = next_signal(&mut sigint, &mut sigterm) => return code,
                        result = &mut running => result,
                    }
                }
                result = &mut running => result,
            }
        };
        #[cfg(not(unix))]
        let result = {
            let running = run(cli, cancellation.clone(), cancel_rx);
            tokio::pin!(running);
            tokio::select! {
                biased;
                _ = next_signal() => {
                    cancellation.cancel();
                    let _ = cancel_tx.send_replace(true);
                    tokio::select! {
                        biased;
                        code = next_signal() => return code,
                        result = &mut running => result,
                    }
                }
                result = &mut running => result,
            }
        };
        match result {
            Ok(data) => {
                println!(
                    "{}",
                    json!({"status":"ok","data":data,"automatic_retry":false})
                );
                0
            }
            Err(code) => {
                eprintln!(
                    "{}",
                    json!({"status":"error","code":code,"automatic_retry":false})
                );
                1
            }
        }
    }
}
#[tokio::main]
async fn main() {
    std::process::exit(cli::main().await);
}
