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
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs::{self, OpenOptions},
        io::{Read, Write},
        path::{Path, PathBuf},
    };

    const MAX_SAVED_CONFIG_BYTES: usize = 32_768;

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
    fn is_secret_header_name(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "authorization"
                | "proxy-authorization"
                | "cookie"
                | "set-cookie"
                | "x-api-key"
                | "api-key"
                | "apikey"
                | "x-auth-token"
                | "x-access-token"
                | "x-secret-key"
                | "x-client-secret"
                | "x-session-token"
                | "x-goog-api-key"
        ) || lower.ends_with("-api-key")
            || lower.ends_with("-secret")
            || lower.ends_with("-password")
            || lower.contains("authorization")
            || lower.contains("credential")
    }

    fn split_header_entry(item: &str) -> Option<(&str, &str)> {
        // Split on whichever delimiter (`:` or `=`) appears first so `Name: a=b`
        // keeps `a=b` intact in the value and `Name=http://host:80/a=b` keeps the URL intact.
        let idx = match (item.find(':'), item.find('=')) {
            (Some(c), Some(e)) => c.min(e),
            (Some(c), None) => c,
            (None, Some(e)) => e,
            (None, None) => return None,
        };
        Some((&item[..idx], &item[idx + 1..]))
    }

    fn parse_custom_headers(raw_headers: &[String]) -> backend::Result<BTreeMap<String, String>> {
        let mut headers = BTreeMap::new();
        let mut seen_lower = BTreeSet::new();
        for item in raw_headers {
            let (name, value) =
                split_header_entry(item).ok_or(backend::Code::InvalidRequest)?;
            let name = name.trim();
            let value = value.trim();
            if name.is_empty()
                || value.is_empty()
                || !name.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
                })
                || value.chars().any(char::is_control)
            {
                return Err(backend::Code::InvalidRequest);
            }
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection"
            ) || is_secret_header_name(name)
                || ai_personas::secret_hygiene::env_value_contains_secret(name, value)
                || !seen_lower.insert(lower)
            {
                return Err(backend::Code::InvalidRequest);
            }
            headers.insert(name.to_owned(), value.to_owned());
        }
        Ok(headers)
    }

    fn write_atomic_private(out_path: &Path, bytes: &[u8]) -> backend::Result<()> {
        if out_path.as_os_str().is_empty() {
            return Err(backend::Code::InvalidRequest);
        }
        if fs::symlink_metadata(out_path)
            .is_ok_and(|meta| ai_personas::platform::is_reparse_or_symlink(&meta) || meta.is_dir())
        {
            return Err(backend::Code::InvalidRequest);
        }
        let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent_dir) = parent {
            ai_personas::platform::create_private_dir_all(parent_dir)
                .map_err(|_| backend::Code::InvalidRequest)?;
        }
        let mut suffix = [0u8; 8];
        getrandom::fill(&mut suffix).map_err(|_| backend::Code::InvalidState)?;
        let fname = out_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or(backend::Code::InvalidRequest)?;
        let tmp_name = format!(".{fname}.{}.tmp", hex::encode(suffix));
        let tmp_path = match parent {
            Some(dir) => dir.join(tmp_name),
            None => PathBuf::from(tmp_name),
        };

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|_| backend::Code::InvalidRequest)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file
                .set_permissions(fs::Permissions::from_mode(0o600))
                .is_err()
            {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err(backend::Code::InvalidRequest);
            }
        }
        let write_ok = file
            .write_all(bytes)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all());
        drop(file);
        if write_ok.is_err() {
            let _ = fs::remove_file(&tmp_path);
            return Err(backend::Code::InvalidRequest);
        }
        if fs::rename(&tmp_path, out_path).is_err() {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(out_path);
                if fs::rename(&tmp_path, out_path).is_err() {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(backend::Code::InvalidRequest);
                }
            }
            #[cfg(not(windows))]
            {
                let _ = fs::remove_file(&tmp_path);
                return Err(backend::Code::InvalidRequest);
            }
        }
        #[cfg(unix)]
        if let Some(dir) = parent {
            if let Ok(dir_file) = fs::File::open(dir) {
                let _ = dir_file.sync_all();
            }
        }
        Ok(())
    }

    fn read_saved_config_bounded(path: &Path) -> backend::Result<Vec<u8>> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(not(unix))]
        if fs::symlink_metadata(path)
            .is_ok_and(|meta| ai_personas::platform::is_reparse_or_symlink(&meta))
        {
            return Err(backend::Code::InvalidRequest);
        }
        let file = opts.open(path).map_err(|_| backend::Code::InvalidRequest)?;
        let meta = file
            .metadata()
            .map_err(|_| backend::Code::InvalidRequest)?;
        if !meta.is_file() || meta.len() > MAX_SAVED_CONFIG_BYTES as u64 {
            return Err(backend::Code::InvalidRequest);
        }
        let mut bytes = Vec::new();
        file.take((MAX_SAVED_CONFIG_BYTES as u64) + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| backend::Code::InvalidRequest)?;
        if bytes.len() > MAX_SAVED_CONFIG_BYTES {
            return Err(backend::Code::InvalidRequest);
        }
        Ok(bytes)
    }

    struct ApiKeyConfigArgs<'a> {
        provider: ApiKeyProvider,
        model: &'a str,
        effort: &'a str,
        key_env: Option<&'a str>,
        key_file: Option<&'a Path>,
        endpoint: Option<&'a str>,
        raw_headers: &'a [String],
        out: Option<&'a Path>,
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

    fn configure_api_key(args: ApiKeyConfigArgs<'_>) -> backend::Result<DirectSettings> {
        let ApiKeyConfigArgs {
            provider,
            model,
            effort,
            key_env,
            key_file,
            endpoint,
            raw_headers,
            out,
        } = args;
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
            let mut bytes =
                serde_json::to_vec_pretty(&settings).map_err(|_| backend::Code::InvalidState)?;
            bytes.push(b'\n');
            write_atomic_private(out_path, &bytes)?;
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
            let settings = configure_api_key(ApiKeyConfigArgs {
                provider: *provider,
                model,
                effort,
                key_env: key_env.as_deref(),
                key_file: key_file.as_deref(),
                endpoint: endpoint.as_deref(),
                raw_headers: headers,
                out: out.as_deref(),
            })?;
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
        let vault = cli
            .vault
            .clone()
            .ok_or(backend::Code::InvalidRequest)?;
        // Explicit commands retain their actual evidence without another approval flag.
        let mut host = tokio::task::spawn_blocking(move || backend::Backend::open(&vault))
            .await
            .map_err(|_| backend::Code::VaultUnavailable)??;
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
                let bytes = read_saved_config_bounded(&saved_config)?;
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_custom_headers_handles_colon_with_equals_and_equals_with_colon() {
            let parsed = parse_custom_headers(&[
                "X-Custom: a=b=c".to_owned(),
                "X-Routing:env=prod:v2".to_owned(),
                "X-Url=https://example.com:8443/path?k=v".to_owned(),
                "X-Tenant=acme".to_owned(),
            ])
            .expect("valid custom headers");
            assert_eq!(parsed.get("X-Custom").map(String::as_str), Some("a=b=c"));
            assert_eq!(
                parsed.get("X-Routing").map(String::as_str),
                Some("env=prod:v2")
            );
            assert_eq!(
                parsed.get("X-Url").map(String::as_str),
                Some("https://example.com:8443/path?k=v")
            );
            assert_eq!(parsed.get("X-Tenant").map(String::as_str), Some("acme"));
        }

        #[test]
        fn parse_custom_headers_rejects_secret_headers_and_secret_values() {
            for bad in [
                "Authorization: Bearer abc123",
                "Proxy-Authorization: Basic dXNlcjpwYXNz",
                "X-Api-Key: secret-val",
                "Cookie: session=abc",
                "X-Custom-Secret: topsecret",
                "X-Custom: sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx",
                "Host: evil.example",
                "X-Empty:",
                "Bad Name: value",
            ] {
                assert_eq!(
                    parse_custom_headers(&[bad.to_owned()]).err(),
                    Some(backend::Code::InvalidRequest),
                    "expected rejection for header: {bad}"
                );
            }
            // Duplicate headers (case-insensitive) are rejected.
            assert_eq!(
                parse_custom_headers(&["X-Tenant: a".to_owned(), "x-tenant: b".to_owned()]).err(),
                Some(backend::Code::InvalidRequest)
            );
        }

        #[test]
        fn write_atomic_private_writes_0600_and_rejects_symlinks() {
            let dir = tempfile::tempdir().expect("tempdir");
            let out_path = dir.path().join("nested").join("provider.json");
            write_atomic_private(&out_path, b"{\"ok\":true}\n").expect("atomic write");
            assert_eq!(fs::read(&out_path).expect("read"), b"{\"ok\":true}\n");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&out_path).expect("meta").permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);

                let target = dir.path().join("victim.txt");
                fs::write(&target, b"keep").expect("write victim");
                let link = dir.path().join("link.json");
                std::os::unix::fs::symlink(&target, &link).expect("symlink");
                assert_eq!(
                    write_atomic_private(&link, b"overwrite").err(),
                    Some(backend::Code::InvalidRequest)
                );
                assert_eq!(fs::read(&target).expect("victim intact"), b"keep");
            }
        }

        #[test]
        fn read_saved_config_bounded_enforces_size_limit_and_rejects_symlinks() {
            let dir = tempfile::tempdir().expect("tempdir");
            let small = dir.path().join("small.json");
            fs::write(&small, b"{}").expect("write small");
            assert_eq!(read_saved_config_bounded(&small).expect("read small"), b"{}");

            let oversized = dir.path().join("oversized.json");
            fs::write(&oversized, vec![b'a'; MAX_SAVED_CONFIG_BYTES + 1])
                .expect("write oversized");
            assert_eq!(
                read_saved_config_bounded(&oversized).err(),
                Some(backend::Code::InvalidRequest)
            );

            #[cfg(unix)]
            {
                let link = dir.path().join("link.json");
                std::os::unix::fs::symlink(&small, &link).expect("symlink");
                assert_eq!(
                    read_saved_config_bounded(&link).err(),
                    Some(backend::Code::InvalidRequest)
                );
            }
        }
    }
}
#[tokio::main]
async fn main() {
    std::process::exit(cli::main().await);
}
