//! Machine boundary for a later dialogue. No interactive shell or credential input.
mod cli {
    use ai_personas::{auth::onboarding as backend, provider::Cancellation};
    use clap::{error::ErrorKind, Parser, Subcommand};
    use serde::Serialize;
    use serde_json::{json, Value};
    use std::path::PathBuf;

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
    async fn run(
        cli: Cli,
        cancellation: Cancellation,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> backend::Result<Value> {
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
            Command::ConfigureCodex { .. } | Command::CatalogueCodex { .. } | Command::AccountCodex { .. } => unreachable!("handled before vault access"),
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
