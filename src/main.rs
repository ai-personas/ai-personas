use clap::{Parser, Subcommand};
use serde::Serialize;
use std::path::{Path, PathBuf};

type CliResult<T> = std::result::Result<T, String>;

fn read_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> CliResult<T> {
    let bytes = std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let value = ai_personas::files::parse_json_unique(&bytes)
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    serde_json::from_value(value)
        .map_err(|e| format!("failed to decode {}: {e}", path.display()))
}

fn read_character_package(path: &Path) -> CliResult<ai_personas::persona_model::ModelPackage> {
    let value: serde_json::Value = read_json_file(path)?;
    if ai_personas::neural::vault::is_vault_entry_value(&value) {
        let entry = ai_personas::neural::vault::parse_and_validate_entry(&value, None)
            .map_err(|e| format!("invalid vault entry in {}: {e}", path.display()))?;
        Ok(entry.package)
    } else {
        serde_json::from_value(value)
            .map_err(|e| format!("failed to decode {}: {e}", path.display()))
    }
}

#[derive(Parser)]
#[command(
    name = "ai-personas",
    version,
    about = "Explicit, transactional local AI Personas application"
)]
struct Cli {
    /// State directory (required for neural subcommands; optional for manifest). Relative paths and symlinks resolve to the actual directory.
    #[arg(long, global = true)]
    state_root: Option<PathBuf>,
    /// Operator attribution, never persona authorship or proof of external authentication.
    #[arg(long, global = true)]
    operator: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum LocalLlmCommand {
    /// Detect local GPU/VRAM, CPU cores/SIMD, RAM, and accelerator profile.
    Hardware,
    /// List Hugging Face GGUF models with hardware-estimated tok/s and best recommendation.
    Models {
        /// Optional live Hugging Face search query (e.g. "qwen3", "llama").
        #[arg(long, conflicts_with = "repo")]
        search: Option<String>,
        /// Optional specific Hugging Face repo to inspect (e.g. "unsloth/Qwen3-4B-Instruct-2507-GGUF").
        #[arg(long, conflicts_with = "search")]
        repo: Option<String>,
        /// Refresh trending GGUF models live from Hugging Face Hub.
        #[arg(long, conflicts_with_all = ["search", "repo"])]
        trending: bool,
        /// Port to check for currently running local LLM server.
        #[arg(
            long,
            default_value_t = ai_personas::local_llm::DEFAULT_LOCAL_LLM_PORT,
            value_parser = clap::value_parser!(u16).range(1..=65535)
        )]
        port: u16,
        /// Show only models that fit in this machine's detected memory/VRAM.
        #[arg(long)]
        runnable_only: bool,
    },
    /// Automatically install llama-server (GPU or CPU), pull the chosen (or best suggested) HF model, and start serving.
    Start {
        /// Model ID, HF repo[:QUANT], or "auto" (default: best hardware-suggested model).
        #[arg(long)]
        model: Option<String>,
        /// Optional explicit HF repo ID (used with --hf-file for custom GGUF models).
        #[arg(long, requires = "hf_file")]
        hf_repo: Option<String>,
        /// Optional explicit `.gguf` file inside `--hf-repo`.
        #[arg(long, requires = "hf_repo")]
        hf_file: Option<String>,
        /// Loopback HTTP port (default 18080).
        #[arg(
            long,
            default_value_t = ai_personas::local_llm::DEFAULT_LOCAL_LLM_PORT,
            value_parser = clap::value_parser!(u16).range(1..=65535)
        )]
        port: u16,
    },
    /// Check local LLM server health, active model, and accelerator details.
    Status {
        /// Loopback HTTP port to probe (default 18080).
        #[arg(
            long,
            default_value_t = ai_personas::local_llm::DEFAULT_LOCAL_LLM_PORT,
            value_parser = clap::value_parser!(u16).range(1..=65535),
            conflicts_with = "endpoint"
        )]
        port: u16,
        /// Explicit loopback endpoint base URL to probe (e.g. http://127.0.0.1:18080/v1).
        #[arg(long, conflicts_with = "port")]
        endpoint: Option<String>,
    },
    /// Stop the managed local llama-server process.
    Stop,
}

#[derive(Subcommand)]
enum ColabCommand {
    /// Check Google Colab CLI installation, OAuth2/ADC authentication status, and account info.
    Auth {
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Sign in to Google Colab interactively via the official `colab` CLI.
    Login {
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Sign out of Google Colab OAuth2 and clear cached credentials.
    Logout {
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Install `google-colab-cli` using `uv`.
    InstallCli,
    /// Query live Google Colab Compute Units balance, hourly burn rate, and active assignments.
    Usage {
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Inspect Google Colab GPU/TPU/CPU accelerator profiles, VRAM/HBM envelopes, and CU/hr rates.
    Hardware {
        /// Target Colab GPU accelerator (t4, l4, g4, a100, h100, or cpu).
        #[arg(long, conflicts_with = "tpu")]
        gpu: Option<String>,
        /// Target Colab TPU accelerator (v5e1, v6e1).
        #[arg(long)]
        tpu: Option<String>,
        /// Select high-memory VM variant where supported (cpu, t4, a100).
        #[arg(long)]
        high_mem: bool,
    },
    /// List and rank Hugging Face GGUF and vLLM/SGLang/TPU safetensors models for a Google Colab accelerator.
    Models {
        /// Target Colab GPU accelerator (t4, l4, g4, a100, h100, or cpu).
        #[arg(long, conflicts_with = "tpu")]
        gpu: Option<String>,
        /// Target Colab TPU accelerator (v5e1, v6e1).
        #[arg(long)]
        tpu: Option<String>,
        /// Select high-memory VM variant where supported (cpu, t4, a100).
        #[arg(long)]
        high_mem: bool,
        /// Optional serving engine filter: auto (default), llama_server, vllm, sglang, vllm_tpu, sglang_jax, or ollama.
        #[arg(long)]
        engine: Option<String>,
        /// Optional live Hugging Face search query (e.g. "qwen3", "llama", or "owner/repo").
        #[arg(long, conflicts_with = "repo")]
        search: Option<String>,
        /// Optional specific Hugging Face repo to inspect (GGUF or safetensors, e.g. "Qwen/Qwen3-14B-FP8").
        #[arg(long, conflicts_with = "search")]
        repo: Option<String>,
        /// Refresh trending GGUF and safetensors models live from Hugging Face Hub.
        #[arg(long, conflicts_with_all = ["search", "repo"])]
        trending: bool,
        /// Show only models that fit in the selected accelerator's memory envelope.
        #[arg(long)]
        runnable_only: bool,
    },
    /// List active Google Colab CLI sessions and orphan/Web UI assignments (matching orphans are auto-adopted on `colab start` / Studio Start).
    Sessions {
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Provision (or auto-adopt a matching active Colab Web UI / orphan) GPU/TPU/CPU VM, launch an OpenAI-compatible server, and bridge it to loopback.
    Start {
        /// Model ID, any Hugging Face repo[:QUANT] (GGUF or safetensors), Ollama tag, or "auto" (default: best accelerator-matched model).
        #[arg(long)]
        model: Option<String>,
        /// Target Colab GPU accelerator (t4, l4, g4, a100, h100, or cpu).
        #[arg(long, conflicts_with = "tpu")]
        gpu: Option<String>,
        /// Target Colab TPU accelerator (v5e1, v6e1).
        #[arg(long)]
        tpu: Option<String>,
        /// Request high-memory VM variant where supported (cpu, t4, a100).
        #[arg(long)]
        high_mem: bool,
        /// Remote serving engine: auto (default), llama_server, vllm, sglang, vllm_tpu, sglang_jax, or ollama.
        #[arg(long)]
        engine: Option<String>,
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Named Colab CLI session (default: ai-personas).
        #[arg(long)]
        session: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
        /// Optional explicit Hugging Face repository ID (`owner/repo`).
        #[arg(long)]
        hf_repo: Option<String>,
        /// Optional explicit `.gguf` file inside `--hf-repo`.
        #[arg(long, requires = "hf_repo")]
        hf_file: Option<String>,
        /// Loopback HTTP port for the local bridge (default 18081).
        #[arg(
            long,
            default_value_t = ai_personas::colab_cli::DEFAULT_COLAB_CLI_PORT,
            value_parser = clap::value_parser!(u16).range(1..=65535)
        )]
        port: u16,
        /// Allow falling back from high-end Colab GPUs/TPUs to T4 or CPU when capacity is unavailable (default: false).
        #[arg(long)]
        allow_low_tier_fallback: bool,
    },
    /// Check Google Colab bridge health, active model, accelerator, and auth status.
    Status {
        /// Loopback HTTP port to probe (default 18081).
        #[arg(
            long,
            default_value_t = ai_personas::colab_cli::DEFAULT_COLAB_CLI_PORT,
            value_parser = clap::value_parser!(u16).range(1..=65535),
            conflicts_with = "endpoint"
        )]
        port: u16,
        /// Explicit loopback endpoint base URL to probe (e.g. http://127.0.0.1:18081/v1).
        #[arg(long, conflicts_with = "port")]
        endpoint: Option<String>,
        /// Authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
    },
    /// Stop the local Colab bridge and terminate the remote Colab VM (unless --keep-vm).
    Stop {
        /// Stop only the local bridge and keep the remote Google Colab VM running.
        #[arg(long)]
        keep_vm: bool,
    },
}

#[derive(Subcommand)]
enum FabricCommand {
    /// Enroll a subscription, API key, local GPU, or remote GPU quota pool into fabric.sqlite.
    Enroll {
        /// Surface slug: gemini, colab, antigravity, gemini_cli, opencode, codex, gemini_tasks, gemini_web_chat, gemini_web_agent, gemini_web_notebook, chatgpt, anthropic, claude, openrouter, platform, local, remote.
        surface: String,
        /// Human-readable label for this pool (e.g. "Google AI Ultra 20x").
        #[arg(long)]
        label: Option<String>,
        /// Account identifier or email hint used to hash-isolate independent quota buckets.
        #[arg(long, default_value = "default")]
        account: String,
        /// Optional endpoint URL (required for remote GPU endpoints; https:// or ssh -L loopback http://).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional default model ID.
        #[arg(long)]
        model: Option<String>,
        /// Optional plan tier slug (e.g. ai_ultra_20x, ai_pro, plus, pro, max).
        #[arg(long)]
        plan: Option<String>,
    },
    /// Show all enrolled quota pools in the machine-wide fabric.sqlite registry.
    Status,
    /// View or update persistent routing strategy and browser budget preset in fabric.sqlite.
    Config {
        /// Persist a multi-surface routing strategy slug in fabric.sqlite (max_subscription_value|balanced_elastic|strict_zero_retention).
        #[arg(long, value_name = "STRATEGY", conflicts_with = "reset")]
        routing_strategy: Option<String>,
        /// Persist a browser safety budget preset slug in fabric.sqlite (conservative|balanced_pro|power_ultra|auto).
        #[arg(long, value_name = "PRESET", conflicts_with = "reset")]
        browser_budget_preset: Option<String>,
        /// Clear persisted routing strategy and browser budget preset overrides back to defaults.
        #[arg(long, conflicts_with_all = ["routing_strategy", "browser_budget_preset"])]
        reset: bool,
    },
    /// Sync declarative provider manifests (*.toml / *.json) into fabric.sqlite.
    SyncManifests {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Probe Colab state, ACP CLI binaries, API credit env keys, tunnel backends, and MCP pairing config.
    Probe {
        #[arg(long, default_value_t = 18090)]
        mcp_port: u16,
    },
    /// Build a ToS-clean single-line `@AI-Personas` atomic ticket seed + signed `ap-envelope/v1` handoff.
    Handoff {
        #[arg(long, default_value = "gemini_tasks")]
        surface: String,
        #[arg(long)]
        brief: String,
        #[arg(long, default_value = "wc_manual01")]
        task_id: String,
        #[arg(long, default_value = "operator")]
        actor: String,
        #[arg(long)]
        open_browser: bool,
    },
    /// Run the embedded loopback Streamable-HTTP MCP 2026-07-28 gateway until Ctrl-C.
    McpServe {
        #[arg(long, default_value_t = 18090)]
        port: u16,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        public_base_url: Option<String>,
        #[arg(long)]
        allowed_host: Vec<String>,
    },
    /// Run the 5-phase PersonaBootstrapFsm to PersonaAwake, emit BootstrapReport, and shut down cleanly.
    Bootstrap {
        #[arg(long)]
        workspace: PathBuf,
        #[arg(long, default_value_t = 0)]
        mcp_port: u16,
        #[arg(long)]
        prewarm_browser: bool,
    },
    /// Inspect delegated workcell tasks, mid-task consultations, and homeostasis evolution proposals.
    Tasks {
        #[arg(long)]
        workspace: PathBuf,
    },
    /// Verify a signed inbound ap-envelope/v1 JSON payload and mark its delegated task completed.
    IngestEnvelope {
        #[arg(long)]
        workspace: PathBuf,
        /// Lease bearer token (falls back to the `AI_PERSONAS_LEASE_TOKEN` environment variable when omitted).
        #[arg(long)]
        lease_token: Option<String>,
        #[arg(long)]
        envelope_json: String,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Detect hardware, browse/rank Hugging Face GGUF models by tok/s, pull and run a local LLM server.
    LocalLlm {
        /// Output structured JSON instead of formatted human-readable output.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: LocalLlmCommand,
    },
    /// Authenticate with Google Colab CLI, inspect GPUs/TPUs/CU balance, and bridge remote open-weight LLM servers.
    Colab {
        /// Output structured JSON instead of formatted human-readable output.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ColabCommand,
    },
    /// Inspect an owned character package, or show the shared contract when no file is given.
    Character {
        package: Option<PathBuf>,
        /// Evaluate both models on these exact contextual inputs. Omitted inputs are unknown.
        #[arg(long, requires = "package")]
        appraisal: Option<PathBuf>,
        /// Compare another package belonging to the same continuing persona.
        #[arg(long, requires = "package")]
        compare: Option<PathBuf>,
    },
    /// Manage machine-wide multi-pool subscriptions, direct wires, and delegated workcells.
    Fabric {
        /// Output structured JSON instead of formatted human-readable output.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: FabricCommand,
    },
    /// Deterministically verify a shadow WAL-backed `neural.sqlite` database for self-evolution canary gating.
    ForgeVerify {
        /// Path to the shadow `neural.sqlite` snapshot created via `rusqlite::backup::Backup`.
        #[arg(long)]
        shadow_db: PathBuf,
    },
    /// Snapshot a live WAL `neural.sqlite`, verify 18->12 appraisal continuity, and boot an ephemeral `PersonaBootstrapFsm` to `PersonaAwake`.
    CanaryVerify {
        /// Path to the live or shadow `neural.sqlite` database.
        #[arg(long)]
        sqlite: PathBuf,
        /// Require the ephemeral `PersonaBootstrapFsm` to reach `PersonaAwake`.
        #[arg(long)]
        require_awake: bool,
    },
    /// Emit the canonical Ten Studio Box Labels deployment manifest (optionally inspecting --state-root read-only).
    Manifest,
    /// Forward-only editable persona networks with indexed state and direct inference.
    Neural {
        /// Stable identity for retrying an operator action with exactly the same content.
        #[arg(long, global = true)]
        request_id: Option<String>,
        #[command(subcommand)]
        command: Box<ai_personas::neural::cli::Command>,
    },
}

fn emit(value: &impl Serialize) -> CliResult<()> {
    println!("{}", serde_json::to_string_pretty(value).map_err(|e| e.to_string())?);
    Ok(())
}

fn argument(name: &str) -> String {
    format!("{name} is required for this command")
}

fn local_llm_simd_label(hw: &ai_personas::local_llm::LocalHardwareProfile) -> &'static str {
    if hw.has_avx512 {
        "AVX-512"
    } else if hw.has_avx2 {
        "AVX2"
    } else if hw.has_neon {
        "NEON"
    } else {
        "scalar"
    }
}

fn local_llm_tok_source_tag(m: &ai_personas::local_llm::RankedLocalModel) -> &'static str {
    if m.measured_decode_tok_s.is_some() {
        "meas"
    } else if !m.estimate.matched_profile.is_empty() {
        "bench"
    } else {
        "est"
    }
}

fn local_llm_ctx_label(ctx: u32) -> String {
    if ctx >= 1024 {
        format!("{}K", ctx / 1024)
    } else {
        ctx.to_string()
    }
}

fn local_llm_fit_short(m: &ai_personas::local_llm::RankedLocalModel) -> String {
    match m.estimate.fit {
        ai_personas::local_llm::ExecutionFit::GpuOptimal => "GPU 100%".into(),
        ai_personas::local_llm::ExecutionFit::GpuPartial => {
            format!("Hybrid {}%", m.estimate.gpu_offload_pct)
        }
        ai_personas::local_llm::ExecutionFit::CpuOptimal => "CPU RAM".into(),
        ai_personas::local_llm::ExecutionFit::CpuTight => "CPU Tight".into(),
        ai_personas::local_llm::ExecutionFit::TooLarge => "Too Large".into(),
    }
}

fn local_llm_status_cell(m: &ai_personas::local_llm::RankedLocalModel) -> String {
    let base = if m.running {
        "RUNNING"
    } else if !m.estimate.fit.runnable() {
        "too large"
    } else if m.downloaded {
        "cached"
    } else {
        "remote"
    };
    let badge = match m.badge.as_deref() {
        Some("SUGGESTED BEST") => Some("BEST"),
        Some("FASTEST TOK/S") => Some("FAST"),
        Some("HIGHEST QUALITY") => Some("QUAL"),
        Some(other) => Some(other),
        None => None,
    };
    match badge {
        Some(tag) => format!("{base} [{tag}]"),
        None => base.to_owned(),
    }
}

fn local_llm_pick_callouts(
    ranked: &[ai_personas::local_llm::RankedLocalModel],
) -> (
    Option<ai_personas::local_llm::RankedLocalModel>,
    Option<ai_personas::local_llm::RankedLocalModel>,
    Option<ai_personas::local_llm::RankedLocalModel>,
) {
    let suggested = ranked.iter().find(|m| m.is_suggested_best).cloned();
    let fastest = ranked
        .iter()
        .enumerate()
        .filter(|(_, m)| m.estimate.fit.runnable() && m.spec.total_params_b >= 2.5)
        .max_by(|(ia, a), (ib, b)| {
            a.effective_tok_s()
                .partial_cmp(&b.effective_tok_s())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ib.cmp(ia))
        })
        .or_else(|| {
            ranked
                .iter()
                .enumerate()
                .filter(|(_, m)| m.estimate.fit.runnable())
                .max_by(|(ia, a), (ib, b)| {
                    a.effective_tok_s()
                        .partial_cmp(&b.effective_tok_s())
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| ib.cmp(ia))
                })
        })
        .map(|(_, m)| m.clone());
    let highest_quality = ranked
        .iter()
        .enumerate()
        .filter(|(_, m)| m.estimate.fit.runnable() && m.effective_tok_s() >= 6.0)
        .max_by(|(ia, a), (ib, b)| {
            a.spec
                .supports_tools
                .cmp(&b.spec.supports_tools)
                .then_with(|| a.spec.quality_tier.cmp(&b.spec.quality_tier))
                .then_with(|| {
                    a.spec
                        .total_params_b
                        .partial_cmp(&b.spec.total_params_b)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    a.estimate
                        .recommendation_score
                        .partial_cmp(&b.estimate.recommendation_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| ib.cmp(ia))
        })
        .or_else(|| {
            ranked
                .iter()
                .enumerate()
                .filter(|(_, m)| m.estimate.fit.runnable())
                .max_by(|(ia, a), (ib, b)| {
                    a.spec
                        .quality_tier
                        .cmp(&b.spec.quality_tier)
                        .then_with(|| {
                            a.spec
                                .total_params_b
                                .partial_cmp(&b.spec.total_params_b)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .then_with(|| ib.cmp(ia))
                })
        })
        .map(|(_, m)| m.clone());
    (suggested, fastest, highest_quality)
}

fn push_unexposed_gpu_banner(
    lines: &mut Vec<String>,
    hw: &ai_personas::local_llm::LocalHardwareProfile,
) {
    if !hw.unexposed_host_gpus.is_empty() {
        lines.push(String::new());
        lines.push("==============================================================================".into());
        lines.push(
            "WARNING: Unexposed host GPU(s) detected — currently falling back to CPU mode!".into(),
        );
        for gpu in &hw.unexposed_host_gpus {
            lines.push(format!(
                "  Host GPU: {} (~{:.0} GB VRAM, via {})",
                gpu.name, gpu.vram_gb, gpu.detection_source
            ));
        }
        if let Some(hint) = hw
            .gpu_access_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("  Hint:     {hint}"));
        }
        lines.push("==============================================================================".into());
    } else if let Some(hint) = hw
        .gpu_access_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(String::new());
        lines.push(format!("NOTE (GPU access): {hint}"));
    }
}

fn format_local_llm_hardware_human(
    hw: &ai_personas::local_llm::LocalHardwareProfile,
    llama_server_path: Option<&PathBuf>,
    suggested: Option<&ai_personas::local_llm::RankedLocalModel>,
    bench_ref: Option<&ai_personas::local_llm::ModelHardwareEstimate>,
) -> String {
    let mut lines = vec![
        "Local LLM Hardware Profile".to_owned(),
        format!(
            "  CPU:          {} ({} physical cores / {} threads, {}, ~{:.0} GB/s)",
            hw.cpu_model,
            hw.physical_cores,
            hw.logical_cores,
            local_llm_simd_label(hw),
            hw.cpu_bandwidth_gb_s
        ),
        format!(
            "  RAM:          {:.1} GB available / {:.1} GB total",
            hw.ram_available_gb, hw.ram_total_gb
        ),
        format!(
            "  Accelerator:  {} — {}",
            hw.accelerator.label(),
            hw.gpu_headline()
        ),
    ];
    for (i, gpu) in hw.gpus.iter().enumerate() {
        let mem = if gpu.unified_memory { "unified" } else { "VRAM" };
        lines.push(format!(
            "  GPU #{}:       {} · {:.0} GB {} (~{:.0}W TDP, {})",
            i + 1,
            gpu.name,
            gpu.vram_gb,
            mem,
            gpu.tdp_watts,
            gpu.detection_source
        ));
    }
    push_unexposed_gpu_banner(&mut lines, hw);
    if let Some(est) = bench_ref.filter(|e| !e.matched_profile.is_empty()) {
        lines.push(format!(
            "  Benchmarks:   {} ({})",
            est.matched_profile, est.confidence
        ));
        if !est.benchmark_source.is_empty() {
            lines.push(format!("  Bench Source: {}", est.benchmark_source));
        }
    }
    match llama_server_path {
        Some(path) => lines.push(format!("  llama-server: installed ({})", path.display())),
        None => lines.push(
            "  llama-server: not installed yet (auto-installed on `ai-personas local-llm start`)"
                .into(),
        ),
    }
    if let Some(best) = suggested {
        let tag = local_llm_tok_source_tag(best);
        lines.push(format!(
            "  Top Model:    {} ({:.1} GB · {} · {:.1}/{:.0} tok/s [{}] · {} ctx)",
            best.spec.model_id,
            best.spec.size_gb(),
            local_llm_fit_short(best),
            best.effective_tok_s(),
            best.estimate.estimated_prefill_tok_s,
            tag,
            local_llm_ctx_label(best.estimate.recommended_ctx_size),
        ));
        lines.push(format!("                {}", best.estimate.fit_note));
    } else {
        lines.push("  Top Model:    no runnable catalog model fits detected memory".into());
    }
    lines.join("\n")
}

fn format_local_llm_models_human(
    hw: &ai_personas::local_llm::LocalHardwareProfile,
    status: &ai_personas::local_llm::LocalServerStatus,
    suggested: Option<&ai_personas::local_llm::RankedLocalModel>,
    fastest: Option<&ai_personas::local_llm::RankedLocalModel>,
    highest_quality: Option<&ai_personas::local_llm::RankedLocalModel>,
    models: &[ai_personas::local_llm::RankedLocalModel],
) -> String {
    let mut lines = vec![
        format!("Hardware: {}", hw.summary_line()),
        format!("Server:   {} — {}", status.endpoint_base, status.detail),
    ];
    push_unexposed_gpu_banner(&mut lines, hw);
    if let Some(sample) = suggested
        .or_else(|| models.iter().find(|m| !m.estimate.matched_profile.is_empty()))
    {
        if !sample.estimate.matched_profile.is_empty() {
            lines.push(format!(
                "Benchmarks: {} ({}) · {}",
                sample.estimate.matched_profile,
                sample.estimate.confidence,
                sample.estimate.benchmark_source
            ));
        }
    }
    let fmt_callout = |label: &str, m: &ai_personas::local_llm::RankedLocalModel| -> String {
        format!(
            "  {:<16} {}  ({:.1} GB · {} · {:.1}/{:.0} tok/s [{}] · {} ctx)",
            label,
            m.spec.model_id,
            m.spec.size_gb(),
            local_llm_fit_short(m),
            m.effective_tok_s(),
            m.estimate.estimated_prefill_tok_s,
            local_llm_tok_source_tag(m),
            local_llm_ctx_label(m.estimate.recommended_ctx_size),
        )
    };
    if suggested.is_some() || fastest.is_some() || highest_quality.is_some() {
        lines.push(String::new());
        if let Some(m) = suggested {
            lines.push(fmt_callout("SUGGESTED BEST:", m));
        }
        if let Some(m) = fastest {
            lines.push(fmt_callout("FASTEST TOK/S:", m));
        }
        if let Some(m) = highest_quality {
            lines.push(fmt_callout("HIGHEST QUALITY:", m));
        }
    }
    lines.push(String::new());
    if models.is_empty() {
        lines.push("No matching local LLM models found.".into());
        return lines.join("\n");
    }
    let rows: Vec<[String; 6]> = models
        .iter()
        .map(|m| {
            let speed = if m.estimate.fit.runnable() {
                format!(
                    "{:.1}/{:.0} tok/s [{}]",
                    m.effective_tok_s(),
                    m.estimate.estimated_prefill_tok_s,
                    local_llm_tok_source_tag(m)
                )
            } else {
                "-".into()
            };
            let ctx = if m.estimate.fit.runnable() {
                local_llm_ctx_label(m.estimate.recommended_ctx_size)
            } else {
                "-".into()
            };
            [
                m.spec.model_id.clone(),
                format!("{:.1} GB", m.spec.size_gb()),
                local_llm_fit_short(m),
                speed,
                ctx,
                local_llm_status_cell(m),
            ]
        })
        .collect();
    let headers = [
        "MODEL ID",
        "SIZE",
        "FIT",
        "DECODE/PREFILL",
        "CTX",
        "STATUS",
    ];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    lines.push(format!(
        "{:<w0$}  {:>w1$}  {:<w2$}  {:<w3$}  {:>w4$}  {:<w5$}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
    ));
    lines.push(format!(
        "{}  {}  {}  {}  {}  {}",
        "-".repeat(widths[0]),
        "-".repeat(widths[1]),
        "-".repeat(widths[2]),
        "-".repeat(widths[3]),
        "-".repeat(widths[4]),
        "-".repeat(widths[5]),
    ));
    for row in &rows {
        lines.push(format!(
            "{:<w0$}  {:>w1$}  {:<w2$}  {:<w3$}  {:>w4$}  {:<w5$}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        ));
    }
    lines.join("\n")
}

fn format_local_llm_start_ready_human(
    hw: &ai_personas::local_llm::LocalHardwareProfile,
    state: &ai_personas::local_llm::ManagedServerState,
) -> String {
    let mut lines = vec![
        "Local LLM Ready".to_owned(),
        format!("  Model:       {}", state.model_id),
        format!("  Endpoint:    {}", state.endpoint_base),
        format!(
            "  Accelerator: {} (gpu_layers={}, threads={})",
            state.accelerator, state.gpu_layers, state.threads
        ),
        format!(
            "  Context:     {} ({} slot{})",
            local_llm_ctx_label(state.ctx_size),
            state.parallel_slots,
            if state.parallel_slots == 1 { "" } else { "s" }
        ),
        format!(
            "  Auth:        {}",
            if state.auth_enabled {
                "enabled (loopback API key)"
            } else {
                "disabled"
            }
        ),
        format!("  PID:         {}", state.pid),
        format!("  Log:         {}", state.log_path.display()),
    ];
    push_unexposed_gpu_banner(&mut lines, hw);
    lines.join("\n")
}

fn format_local_llm_status_human(status: &ai_personas::local_llm::LocalServerStatus) -> String {
    let mut lines = vec![
        format!("Endpoint: {}", status.endpoint_base),
        format!(
            "State:    {} ({})",
            if status.healthy {
                "RUNNING"
            } else {
                "NOT RUNNING"
            },
            if status.managed {
                "managed llama-server"
            } else if status.healthy {
                "external server"
            } else {
                "no active managed server"
            }
        ),
        format!("Detail:   {}", status.detail),
    ];
    if let Some(active) = &status.active_model {
        lines.push(format!("Model:    {active}"));
    }
    if !status.served_models.is_empty() {
        lines.push(format!("Served:   {}", status.served_models.join(", ")));
    }
    if let Some(st) = &status.state {
        lines.push(format!(
            "Process:  PID {} · {} · {} ctx · {} slot{} · auth={}",
            st.pid,
            st.accelerator,
            local_llm_ctx_label(st.ctx_size),
            st.parallel_slots,
            if st.parallel_slots == 1 { "" } else { "s" },
            if st.auth_enabled { "on" } else { "off" }
        ));
        lines.push(format!("Log:      {}", st.log_path.display()));
    }
    lines.join("\n")
}

struct LocalLlmSignalCancelGuard {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl LocalLlmSignalCancelGuard {
    fn spawn() -> (std::sync::Arc<std::sync::atomic::AtomicBool>, Self) {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            ai_personas::process_control::signal().is_some(),
        ));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_watch = cancel.clone();
        let done_watch = done.clone();
        let handle = tokio::spawn(async move {
            while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
                if ai_personas::process_control::signal().is_some() {
                    cancel_watch.store(true, std::sync::atomic::Ordering::Release);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
        (
            cancel,
            Self {
                done,
                handle: Some(handle),
            },
        )
    }

    async fn finish(mut self) {
        self.done
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for LocalLlmSignalCancelGuard {
    fn drop(&mut self) {
        self.done
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn local_llm_quant_matches(actual: &str, requested: &str) -> bool {
    actual.eq_ignore_ascii_case(requested)
        || actual.to_ascii_uppercase().replace('-', "_")
            == requested.to_ascii_uppercase().replace('-', "_")
}

fn parse_colab_accelerator(
    gpu: Option<&str>,
    tpu: Option<&str>,
) -> CliResult<ai_personas::colab_cli::accelerators::ColabAccelerator> {
    use ai_personas::colab_cli::accelerators::ColabAccelerator;
    let gpu = gpu.map(str::trim).filter(|s| !s.is_empty());
    let tpu = tpu.map(str::trim).filter(|s| !s.is_empty());
    if gpu.is_some() && tpu.is_some() {
        return Err(
            "Cannot specify both --gpu and --tpu at the same time. Pass either --gpu or --tpu."
                .to_owned(),
        );
    }
    if let Some(raw) = tpu {
        let accel = ColabAccelerator::parse(raw).ok_or_else(|| {
            format!("Unknown Colab TPU '{raw}'. Supported TPUs: v5e1, v6e1.")
        })?;
        if !accel.is_tpu() {
            return Err(format!(
                "'{raw}' is not a Google Colab TPU accelerator. Use --gpu for GPUs/CPU or pass v5e1 / v6e1 to --tpu."
            ));
        }
        return Ok(accel);
    }
    if let Some(raw) = gpu {
        let accel = ColabAccelerator::parse(raw).ok_or_else(|| {
            format!(
                "Unknown Colab GPU '{raw}'. Supported GPUs: t4, l4, g4, a100, h100 (or cpu)."
            )
        })?;
        if accel.is_tpu() {
            return Err(format!(
                "'{raw}' is a Google Colab TPU accelerator. Pass it via --tpu instead of --gpu."
            ));
        }
        return Ok(accel);
    }
    Ok(ColabAccelerator::T4)
}

fn parse_colab_auth_mode(
    raw: Option<&str>,
) -> CliResult<ai_personas::colab_cli::accelerators::ColabAuthMode> {
    use ai_personas::colab_cli::accelerators::ColabAuthMode;
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(ColabAuthMode::OAuth2),
        Some(v) => ColabAuthMode::parse(v).ok_or_else(|| {
            format!("Unknown Colab auth mode '{v}'. Supported modes: oauth2, adc.")
        }),
    }
}

fn parse_colab_engine(
    raw: Option<&str>,
) -> CliResult<ai_personas::colab_cli::accelerators::ColabServingEngine> {
    use ai_personas::colab_cli::accelerators::ColabServingEngine;
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(ColabServingEngine::Auto),
        Some(v) => ColabServingEngine::parse(v).ok_or_else(|| {
            format!(
                "Unknown Colab serving engine '{v}'. Supported engines: auto, llama_server, vllm, sglang, vllm_tpu, sglang_jax, ollama."
            )
        }),
    }
}

fn colab_preset_fits(
    preset: &ai_personas::colab_cli::accelerators::ColabPresetModel,
    accel: ai_personas::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
) -> bool {
    let mem_gb = accel.accelerator_memory_gb(high_mem);
    ai_personas::colab_cli::accelerators::preset_compatible_with_accelerator(preset, accel)
        && mem_gb >= preset.min_memory_gb
}

fn colab_cli_flags_label(
    accel: ai_personas::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
) -> String {
    let base = match accel.cli_flag_pair() {
        Some((flag, val)) => format!("{flag} {val}"),
        None => "--gpu cpu".to_owned(),
    };
    if high_mem && accel.supports_high_mem() {
        format!("{base} --high-mem")
    } else {
        base
    }
}

fn format_colab_auth_human(
    auth: &ai_personas::colab_cli::cli_bridge::ColabAuthStatus,
    bin_path: Option<&std::path::Path>,
    ssh_available: bool,
) -> String {
    use ai_personas::colab_cli::{accelerators::ColabAuthMode, cli_bridge::ColabAuthStatus};
    let mut lines = vec!["Google Colab CLI Authentication".to_owned()];
    match auth {
        ColabAuthStatus::CliMissing { install_hint } => {
            lines.push("  Status:     CLI NOT INSTALLED".into());
            lines.push(format!("  Hint:       {install_hint}"));
            lines.push("  Auto setup: ai-personas colab install-cli".into());
        }
        ColabAuthStatus::SignedOut {
            auth_mode,
            cli_version,
            oauth_url,
            hint,
        } => {
            lines.push("  Status:     SIGNED OUT".into());
            lines.push(format!("  Auth Mode:  {}", auth_mode.label()));
            if let Some(v) = cli_version.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  CLI Ver:    {v}"));
            }
            if let Some(url) = oauth_url.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  Sign-in:    {url}"));
            }
            lines.push(format!("  Hint:       {hint}"));
            match auth_mode {
                ColabAuthMode::Adc => {
                    lines.push(
                        "  Next step:  gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/cloud-platform,https://www.googleapis.com/auth/userinfo.email,https://www.googleapis.com/auth/colaboratory"
                            .into(),
                    );
                }
                ColabAuthMode::OAuth2 => {
                    lines.push("  Next step:  ai-personas colab login".into());
                }
            }
        }
        ColabAuthStatus::ScopeIncomplete {
            auth_mode,
            cli_version,
            email,
            missing_scopes,
            hint,
        } => {
            lines.push("  Status:     SCOPES INCOMPLETE".into());
            lines.push(format!("  Auth Mode:  {}", auth_mode.label()));
            if let Some(v) = cli_version.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  CLI Ver:    {v}"));
            }
            if let Some(addr) = email.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  Account:    {addr}"));
            }
            if !missing_scopes.is_empty() {
                lines.push(format!("  Missing:    {}", missing_scopes.join(", ")));
            }
            lines.push(format!("  Hint:       {hint}"));
        }
        ColabAuthStatus::SignedIn {
            auth_mode,
            cli_version,
            email,
            expires_in_min,
            scopes,
        } => {
            lines.push("  Status:     SIGNED IN".into());
            lines.push(format!("  Auth Mode:  {}", auth_mode.label()));
            if let Some(v) = cli_version.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  CLI Ver:    {v}"));
            }
            if let Some(addr) = email.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  Account:    {addr}"));
            }
            if let Some(mins) = expires_in_min {
                lines.push(format!("  Session:    expires in ~{mins} min"));
            }
            if !scopes.is_empty() {
                lines.push(format!("  Scopes:     {}", scopes.join(", ")));
            }
        }
        ColabAuthStatus::Error {
            auth_mode,
            cli_version,
            detail,
        } => {
            lines.push("  Status:     ERROR".into());
            lines.push(format!("  Auth Mode:  {}", auth_mode.label()));
            if let Some(v) = cli_version.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("  CLI Ver:    {v}"));
            }
            lines.push(format!("  Detail:     {detail}"));
        }
    }
    if let Some(path) = bin_path {
        lines.push(format!("  CLI Binary: {}", path.display()));
    }
    lines.push(format!(
        "  Bridge:     {}",
        if ssh_available {
            "OpenSSH detected (SSH tunnel ready; kernel proxy fallback available)"
        } else {
            "OpenSSH not found (will use kernel HTTP proxy)"
        }
    ));
    lines.join("\n")
}

fn format_colab_usage_human(
    usage: &ai_personas::colab_cli::cli_bridge::ColabUsageInfo,
) -> String {
    let mut lines = vec![
        "Google Colab Compute Units Usage".to_owned(),
        format!("  Balance:            {:.2} CU", usage.balance_compute_units),
        format!(
            "  Consumption Rate:   {:.2} CU/hr",
            usage.consumption_rate_hourly
        ),
        format!("  Active Assignments: {}", usage.active_assignments),
    ];
    if usage.consumption_rate_hourly > 0.0 {
        let runway_hrs = usage.balance_compute_units / usage.consumption_rate_hourly;
        lines.push(format!(
            "  Est. Runway:        {:.1} hrs (at current burn rate)",
            runway_hrs
        ));
    }
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn format_colab_hardware_human(
    selected: ai_personas::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
    hw: &ai_personas::local_llm::LocalHardwareProfile,
    suggested: Option<&ai_personas::local_llm::RankedLocalModel>,
    tpu_preset: Option<&ai_personas::colab_cli::accelerators::ColabPresetModel>,
    bin_path: Option<&std::path::Path>,
    cli_version: Option<&str>,
    ssh_available: bool,
) -> String {
    use ai_personas::colab_cli::accelerators::{ColabAccelerator, ColabServingEngine};
    let mem_gb = selected.accelerator_memory_gb(high_mem);
    let mem_label = if selected.is_tpu() {
        format!("{mem_gb:.2} GB HBM")
    } else if selected.is_gpu() {
        format!("{mem_gb:.0} GB VRAM")
    } else {
        "CPU only".to_owned()
    };
    let default_engine = ColabServingEngine::Auto.resolve(selected, false, "");
    let mut lines = vec![
        "Google Colab Accelerator Profile".to_owned(),
        format!(
            "  Selected:     {} ({})",
            selected.display_label(high_mem),
            colab_cli_flags_label(selected, high_mem)
        ),
        format!("  Variant:      {}", selected.variant_str()),
        format!(
            "  Memory:       {} · {:.0} GB System RAM",
            mem_label,
            selected.system_ram_gb(high_mem)
        ),
        format!(
            "  Ref Cost:     {:.2} CU/hr · Tier: {}",
            selected.ref_cu_per_hour(high_mem),
            selected.capability_tier(high_mem)
        ),
        format!("  Default Eng:  {}", default_engine.label()),
        format!("  Est Profile:  {}", hw.summary_line()),
    ];
    match (bin_path, cli_version) {
        (Some(p), Some(v)) => lines.push(format!("  Colab CLI:    {} ({v})", p.display())),
        (Some(p), None) => lines.push(format!("  Colab CLI:    {}", p.display())),
        (None, _) => lines.push(
            "  Colab CLI:    not installed (run `ai-personas colab install-cli`)".into(),
        ),
    }
    lines.push(format!(
        "  OpenSSH:      {}",
        if ssh_available {
            "available (SSH tunnel)"
        } else {
            "not found (kernel proxy fallback)"
        }
    ));
    if let Some(preset) = tpu_preset.filter(|_| selected.is_tpu()) {
        lines.push(format!(
            "  Top TPU Mod:  {} ({:.1} GB · {} · min {:.0} GB HBM)",
            preset.model_id,
            preset.size_gb,
            preset
                .recommended_engine
                .resolve(selected, preset.hf_file.is_some(), &preset.model_id)
                .label(),
            preset.min_memory_gb,
        ));
    } else if let Some(best) = suggested {
        lines.push(format!(
            "  Top Model:    {} ({:.1} GB · {} · {:.1}/{:.0} tok/s [{}] · {} ctx)",
            best.spec.model_id,
            best.spec.size_gb(),
            local_llm_fit_short(best),
            best.effective_tok_s(),
            best.estimate.estimated_prefill_tok_s,
            local_llm_tok_source_tag(best),
            local_llm_ctx_label(best.estimate.recommended_ctx_size),
        ));
    }

    lines.push(String::new());
    lines.push("Available Google Colab Accelerators:".into());
    let mut rows: Vec<[String; 7]> = Vec::new();
    for accel in ColabAccelerator::ALL {
        let variants: &[bool] = if accel.supports_high_mem() {
            &[false, true]
        } else {
            &[false]
        };
        for &hm in variants {
            let marker = if accel == selected && hm == high_mem {
                "* "
            } else {
                "  "
            };
            let acc_mem = if accel.is_tpu() {
                format!("{:.2} GB HBM", accel.accelerator_memory_gb(hm))
            } else if accel.is_gpu() {
                format!("{:.0} GB VRAM", accel.accelerator_memory_gb(hm))
            } else {
                "-".to_owned()
            };
            rows.push([
                format!("{marker}{}", accel.display_label(hm)),
                accel.variant_str().to_owned(),
                acc_mem,
                format!("{:.0} GB", accel.system_ram_gb(hm)),
                format!("{:.2} CU/hr", accel.ref_cu_per_hour(hm)),
                accel.capability_tier(hm).to_owned(),
                colab_cli_flags_label(accel, hm),
            ]);
        }
    }
    let headers = [
        "  ACCELERATOR",
        "TYPE",
        "VRAM / HBM",
        "SYS RAM",
        "REF CU/HR",
        "TIER",
        "CLI FLAGS",
    ];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    lines.push(format!(
        "{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {:>w4$}  {:<w5$}  {:<w6$}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        headers[6],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
        w6 = widths[6],
    ));
    lines.push(format!(
        "{}  {}  {}  {}  {}  {}  {}",
        "-".repeat(widths[0]),
        "-".repeat(widths[1]),
        "-".repeat(widths[2]),
        "-".repeat(widths[3]),
        "-".repeat(widths[4]),
        "-".repeat(widths[5]),
        "-".repeat(widths[6]),
    ));
    for row in &rows {
        lines.push(format!(
            "{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {:>w4$}  {:<w5$}  {:<w6$}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            row[6],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
            w6 = widths[6],
        ));
    }
    lines.join("\n")
}

#[derive(Clone, Debug, Serialize)]
struct ColabOllamaModelEntry {
    tag: String,
    display_name: String,
    size_gb: f64,
    min_memory_gb: f64,
    fits: bool,
    running: bool,
    notes: String,
}

const COLAB_OLLAMA_GUIDANCE: &str = "Ollama pulls models directly from the Ollama registry by tag (default: qwen2.5:7b). Start with `ai-personas colab start --engine ollama --model <tag>` or pass any Ollama tag (e.g. `llama3.1:8b`, `gemma3:12b`) or `hf.co/<owner>/<repo>` GGUF reference.";

fn curated_colab_ollama_models(
    accel: ai_personas::colab_cli::accelerators::ColabAccelerator,
    effective_high_mem: bool,
    live: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    filter: Option<&str>,
    runnable_only: bool,
) -> Vec<ColabOllamaModelEntry> {
    let available_mem_gb = if accel.is_cpu() {
        accel.system_ram_gb(effective_high_mem)
    } else {
        accel.accelerator_memory_gb(effective_high_mem)
    };
    let catalog: &[(&str, &str, f64, f64, &str)] = &[
        ("qwen2.5:3b", "Qwen 2.5 3B Instruct", 1.9, 4.0, "Fast lightweight general model (CPU / T4)"),
        ("llama3.2:3b", "Llama 3.2 3B Instruct", 2.0, 4.0, "Compact Llama 3.2 instruct model (CPU / T4)"),
        ("qwen2.5:7b", "Qwen 2.5 7B Instruct (default)", 4.7, 8.0, "Default balanced Colab Ollama model (T4 / L4+)"),
        ("llama3.1:8b", "Llama 3.1 8B Instruct", 4.9, 8.0, "General-purpose 8B instruct model (T4 / L4+)"),
        ("qwen3:8b", "Qwen 3 8B", 5.2, 8.0, "Reasoning + instruct 8B model (T4 / L4+)"),
        ("gemma3:12b", "Gemma 3 12B Instruct", 8.1, 12.0, "Strong mid-size instruct model (T4 / L4+)"),
        ("qwen2.5:14b", "Qwen 2.5 14B Instruct", 9.0, 12.0, "High-quality 14B instruct model (T4 / L4+)"),
        ("qwen3:14b", "Qwen 3 14B", 9.3, 12.0, "High-quality 14B reasoning model (T4 / L4+)"),
        ("gemma3:27b", "Gemma 3 27B Instruct", 17.0, 24.0, "Large Gemma 3 model (L4 / A100 / H100)"),
        ("qwen2.5:32b", "Qwen 2.5 32B Instruct", 19.9, 24.0, "Flagship 32B instruct model (L4 / A100 / H100)"),
        ("qwen3:32b", "Qwen 3 32B", 20.2, 24.0, "Flagship 32B reasoning model (L4 / A100 / H100)"),
        ("llama3.3:70b", "Llama 3.3 70B Instruct", 42.5, 48.0, "70B instruct model (A100 80GB / H100)"),
    ];
    let tokens: Vec<String> = filter
        .map(|q| {
            q.split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default();
    catalog
        .iter()
        .filter_map(|&(tag, display_name, size_gb, min_memory_gb, notes)| {
            if !tokens.is_empty() {
                let hay = format!("{tag} {display_name} {notes}").to_ascii_lowercase();
                if !tokens.iter().all(|tok| hay.contains(tok)) {
                    return None;
                }
            }
            let fits = available_mem_gb >= min_memory_gb;
            if runnable_only && !fits {
                return None;
            }
            let running = live.is_some_and(|st| {
                st.status == "running"
                    && st.accelerator == accel
                    && st.high_mem == effective_high_mem
                    && st.model_id.eq_ignore_ascii_case(tag)
            });
            Some(ColabOllamaModelEntry {
                tag: tag.to_owned(),
                display_name: display_name.to_owned(),
                size_gb,
                min_memory_gb,
                fits,
                running,
                notes: notes.to_owned(),
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn format_colab_models_human(
    accel: ai_personas::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
    engine: ai_personas::colab_cli::accelerators::ColabServingEngine,
    live: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    suggested: Option<&ai_personas::local_llm::RankedLocalModel>,
    fastest: Option<&ai_personas::local_llm::RankedLocalModel>,
    highest_quality: Option<&ai_personas::local_llm::RankedLocalModel>,
    models: &[ai_personas::local_llm::RankedLocalModel],
    presets: &[ai_personas::colab_cli::accelerators::ColabPresetModel],
    ollama_models: &[ColabOllamaModelEntry],
) -> String {
    use ai_personas::colab_cli::accelerators::ColabServingEngine;
    let mem_str = if accel.is_tpu() {
        format!("{:.2} GB HBM", accel.accelerator_memory_gb(high_mem))
    } else if accel.is_gpu() {
        format!("{:.0} GB VRAM", accel.accelerator_memory_gb(high_mem))
    } else {
        "CPU only".to_owned()
    };
    let mut lines = vec![
        format!(
            "Colab Target: {} ({} · {:.0} GB RAM · {:.2} CU/hr · Engine: {})",
            accel.display_label(high_mem),
            mem_str,
            accel.system_ram_gb(high_mem),
            accel.ref_cu_per_hour(high_mem),
            engine.label(),
        ),
    ];
    if let Some(st) = live {
        lines.push(format!(
            "Live Bridge:  {} — {} on {} ({})",
            st.endpoint_base,
            st.model_id,
            st.accelerator.display_label(st.high_mem),
            st.engine.label()
        ));
    }

    let push_presets = |out: &mut Vec<String>,
                        title: &str,
                        items: &[ai_personas::colab_cli::accelerators::ColabPresetModel]| {
        out.push(String::new());
        out.push(title.to_owned());
        if items.is_empty() {
            out.push("  No matching vLLM/SGLang/TPU safetensors models.".into());
            return;
        }
        let rows: Vec<[String; 6]> = items
            .iter()
            .map(|p| {
                let fits = colab_preset_fits(p, accel, high_mem);
                let fit_str = if fits {
                    if accel.is_tpu() {
                        "TPU HBM"
                    } else {
                        "GPU VRAM"
                    }
                } else if accel.is_cpu() {
                    "GPU/TPU only"
                } else if !p.supports_tpu && accel.is_tpu() {
                    "GPU only"
                } else if !p.supports_gpu && accel.is_gpu() {
                    "TPU only"
                } else if !accel.supports_fp8()
                    && (ai_personas::colab_cli::accelerators::model_looks_fp8(
                        &p.model_id,
                        Some(p.quant.as_str()),
                    ) || ai_personas::colab_cli::accelerators::model_looks_fp8(
                        &p.hf_repo,
                        None,
                    ))
                {
                    "Ada+/TPU FP8"
                } else {
                    "Too Large"
                };
                let effective_high_mem = high_mem && accel.supports_high_mem();
                let running = live.is_some_and(|st| {
                    st.status == "running"
                        && st.accelerator == accel
                        && st.high_mem == effective_high_mem
                        && st.model_id.eq_ignore_ascii_case(&p.model_id)
                });
                let status = if running {
                    "RUNNING".to_owned()
                } else {
                    fit_str.to_owned()
                };
                let display_engine = if engine.is_vllm_or_sglang() {
                    engine
                } else {
                    p.recommended_engine
                };
                [
                    p.model_id.clone(),
                    p.hf_repo.clone(),
                    display_engine
                        .resolve(accel, p.hf_file.is_some(), &p.model_id)
                        .label()
                        .to_owned(),
                    format!("{:.1} GB", p.size_gb),
                    format!("{:.0} GB", p.min_memory_gb),
                    status,
                ]
            })
            .collect();
        let headers = ["MODEL ID", "HF REPO", "ENGINE", "SIZE", "MIN MEM", "FIT"];
        let mut widths = headers.map(str::len);
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.len());
            }
        }
        out.push(format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:>w3$}  {:>w4$}  {:<w5$}",
            headers[0],
            headers[1],
            headers[2],
            headers[3],
            headers[4],
            headers[5],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        ));
        out.push(format!(
            "{}  {}  {}  {}  {}  {}",
            "-".repeat(widths[0]),
            "-".repeat(widths[1]),
            "-".repeat(widths[2]),
            "-".repeat(widths[3]),
            "-".repeat(widths[4]),
            "-".repeat(widths[5]),
        ));
        for row in &rows {
            out.push(format!(
                "{:<w0$}  {:<w1$}  {:<w2$}  {:>w3$}  {:>w4$}  {:<w5$}",
                row[0],
                row[1],
                row[2],
                row[3],
                row[4],
                row[5],
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2],
                w3 = widths[3],
                w4 = widths[4],
                w5 = widths[5],
            ));
        }
    };

    let push_gguf = |out: &mut Vec<String>, title: &str| {
        out.push(String::new());
        out.push(title.to_owned());
        let fmt_callout = |label: &str, m: &ai_personas::local_llm::RankedLocalModel| -> String {
            format!(
                "  {:<16} {}  ({:.1} GB · {} · {:.1}/{:.0} tok/s [{}] · {} ctx)",
                label,
                m.spec.model_id,
                m.spec.size_gb(),
                local_llm_fit_short(m),
                m.effective_tok_s(),
                m.estimate.estimated_prefill_tok_s,
                local_llm_tok_source_tag(m),
                local_llm_ctx_label(m.estimate.recommended_ctx_size),
            )
        };
        if suggested.is_some() || fastest.is_some() || highest_quality.is_some() {
            if let Some(m) = suggested {
                out.push(fmt_callout("SUGGESTED BEST:", m));
            }
            if let Some(m) = fastest {
                out.push(fmt_callout("FASTEST TOK/S:", m));
            }
            if let Some(m) = highest_quality {
                out.push(fmt_callout("HIGHEST QUALITY:", m));
            }
            out.push(String::new());
        }
        if models.is_empty() {
            out.push("  No matching GGUF models found.".into());
            return;
        }
        let rows: Vec<[String; 6]> = models
            .iter()
            .map(|m| {
                let speed = if m.estimate.fit.runnable() {
                    format!(
                        "{:.1}/{:.0} tok/s [{}]",
                        m.effective_tok_s(),
                        m.estimate.estimated_prefill_tok_s,
                        local_llm_tok_source_tag(m)
                    )
                } else {
                    "-".into()
                };
                let ctx = if m.estimate.fit.runnable() {
                    local_llm_ctx_label(m.estimate.recommended_ctx_size)
                } else {
                    "-".into()
                };
                [
                    m.spec.model_id.clone(),
                    format!("{:.1} GB", m.spec.size_gb()),
                    local_llm_fit_short(m),
                    speed,
                    ctx,
                    local_llm_status_cell(m),
                ]
            })
            .collect();
        let headers = [
            "MODEL ID",
            "SIZE",
            "FIT",
            "DECODE/PREFILL",
            "CTX",
            "STATUS",
        ];
        let mut widths = headers.map(str::len);
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.len());
            }
        }
        out.push(format!(
            "{:<w0$}  {:>w1$}  {:<w2$}  {:<w3$}  {:>w4$}  {:<w5$}",
            headers[0],
            headers[1],
            headers[2],
            headers[3],
            headers[4],
            headers[5],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        ));
        out.push(format!(
            "{}  {}  {}  {}  {}  {}",
            "-".repeat(widths[0]),
            "-".repeat(widths[1]),
            "-".repeat(widths[2]),
            "-".repeat(widths[3]),
            "-".repeat(widths[4]),
            "-".repeat(widths[5]),
        ));
        for row in &rows {
            out.push(format!(
                "{:<w0$}  {:>w1$}  {:<w2$}  {:<w3$}  {:>w4$}  {:<w5$}",
                row[0],
                row[1],
                row[2],
                row[3],
                row[4],
                row[5],
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2],
                w3 = widths[3],
                w4 = widths[4],
                w5 = widths[5],
            ));
        }
    };

    if engine.is_vllm_or_sglang() {
        let heading = match engine {
            ColabServingEngine::Sglang => "SGLang Safetensors Models (GPU VRAM):",
            ColabServingEngine::SglangJax => "SGLang-JAX Safetensors Models (TPU HBM):",
            ColabServingEngine::VllmTpu => "vLLM-TPU Safetensors Models (TPU HBM):",
            ColabServingEngine::Vllm => "vLLM Safetensors Models (GPU VRAM):",
            ColabServingEngine::Auto
            | ColabServingEngine::LlamaServer
            | ColabServingEngine::Ollama => "vLLM / SGLang Safetensors Models:",
        };
        push_presets(&mut lines, heading, presets);
    } else if engine == ColabServingEngine::Ollama {
        lines.push(String::new());
        lines.push("Recommended Ollama Registry Models:".to_owned());
        lines.push(format!("  {COLAB_OLLAMA_GUIDANCE}"));
        if ollama_models.is_empty() {
            lines.push("  No matching curated Ollama models found; you can still start any Ollama registry tag directly with `--engine ollama --model <tag>`.".into());
        } else {
            let rows: Vec<[String; 5]> = ollama_models
                .iter()
                .map(|m| {
                    let fit_str = if m.running {
                        "RUNNING".to_owned()
                    } else if m.fits {
                        if accel.is_cpu() {
                            "CPU RAM".to_owned()
                        } else {
                            "GPU VRAM".to_owned()
                        }
                    } else {
                        "Too Large".to_owned()
                    };
                    [
                        m.tag.clone(),
                        m.display_name.clone(),
                        format!("{:.1} GB", m.size_gb),
                        format!("{:.0} GB", m.min_memory_gb),
                        fit_str,
                    ]
                })
                .collect();
            let headers = ["MODEL TAG", "NAME", "SIZE", "MIN MEM", "FIT"];
            let mut widths = headers.map(str::len);
            for row in &rows {
                for (i, cell) in row.iter().enumerate() {
                    widths[i] = widths[i].max(cell.len());
                }
            }
            lines.push(String::new());
            lines.push(format!(
                "{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {:<w4$}",
                headers[0],
                headers[1],
                headers[2],
                headers[3],
                headers[4],
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2],
                w3 = widths[3],
                w4 = widths[4],
            ));
            lines.push(format!(
                "{}  {}  {}  {}  {}",
                "-".repeat(widths[0]),
                "-".repeat(widths[1]),
                "-".repeat(widths[2]),
                "-".repeat(widths[3]),
                "-".repeat(widths[4]),
            ));
            for row in &rows {
                lines.push(format!(
                    "{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {:<w4$}",
                    row[0],
                    row[1],
                    row[2],
                    row[3],
                    row[4],
                    w0 = widths[0],
                    w1 = widths[1],
                    w2 = widths[2],
                    w3 = widths[3],
                    w4 = widths[4],
                ));
            }
        }
    } else if accel.is_tpu() {
        push_presets(
            &mut lines,
            "vLLM-TPU / SGLang-JAX Safetensors Models (Recommended for TPU HBM):",
            presets,
        );
        push_gguf(
            &mut lines,
            "Ranked Hugging Face GGUF Models (Host CPU Fallback on TPU VMs):",
        );
    } else {
        push_gguf(&mut lines, "Ranked Hugging Face GGUF Models (llama-server):");
        if !presets.is_empty() {
            push_presets(
                &mut lines,
                "vLLM / SGLang / TPU Safetensors Models:",
                presets,
            );
        }
    }
    lines.join("\n")
}

fn format_colab_sessions_human(
    sessions: &[ai_personas::colab_cli::cli_bridge::ColabSessionEntry],
    live: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
) -> String {
    let mut lines = vec!["Google Colab Sessions".to_owned()];
    if let Some(st) = live {
        lines.push(format!(
            "  Active Local Bridge: {} -> session '{}' ({} · {} · PID {})",
            st.endpoint_base,
            st.colab_session_name,
            st.accelerator.display_label(st.high_mem),
            st.bridge_kind.label(),
            st.bridge_pid
        ));
    }
    if sessions.is_empty() {
        lines.push("  No active Google Colab sessions found.".into());
        return lines.join("\n");
    }
    lines.push(String::new());
    let rows: Vec<[String; 7]> = sessions
        .iter()
        .map(|s| {
            let bridged = live.is_some_and(|st| {
                st.colab_session_name == s.name
                    || st.colab_endpoint_id.as_deref() == Some(s.endpoint.as_str())
            });
            let note = match (bridged, s.is_orphan) {
                (true, true) => "BRIDGED, ORPHAN",
                (true, false) => "BRIDGED",
                (false, true) => "ORPHAN (adoptable)",
                (false, false) => "-",
            };
            [
                s.name.clone(),
                s.hardware.clone(),
                s.variant.clone(),
                s.shape.clone(),
                s.status.clone().unwrap_or_else(|| "active".to_owned()),
                s.endpoint.clone(),
                note.to_owned(),
            ]
        })
        .collect();
    let headers = [
        "NAME",
        "HARDWARE",
        "VARIANT",
        "SHAPE",
        "STATUS",
        "ENDPOINT",
        "NOTE",
    ];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    lines.push(format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {:<w6$}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        headers[6],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
        w6 = widths[6],
    ));
    lines.push(format!(
        "{}  {}  {}  {}  {}  {}  {}",
        "-".repeat(widths[0]),
        "-".repeat(widths[1]),
        "-".repeat(widths[2]),
        "-".repeat(widths[3]),
        "-".repeat(widths[4]),
        "-".repeat(widths[5]),
        "-".repeat(widths[6]),
    ));
    for row in &rows {
        lines.push(format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {:<w6$}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            row[6],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
            w6 = widths[6],
        ));
    }
    if sessions.iter().any(|s| s.is_orphan) {
        lines.push(String::new());
        lines.push(
            "Note: Matching active Colab Web UI / orphan runtimes are automatically adopted on `ai-personas colab start` or Persona Studio Start."
                .into(),
        );
    }
    lines.join("\n")
}

fn format_colab_start_ready_human(
    state: &ai_personas::colab_cli::runtime::ManagedColabState,
) -> String {
    let mut lines = vec![
        "Google Colab LLM Ready".to_owned(),
        format!("  Model:       {}", state.model_id),
        format!("  Endpoint:    {}", state.endpoint_base),
        format!(
            "  Session:     {}{}",
            state.colab_session_name,
            state
                .colab_endpoint_id
                .as_deref()
                .map(|id| format!(" ({id})"))
                .unwrap_or_default()
        ),
        format!(
            "  Accelerator: {}{}",
            state.accelerator.display_label(state.high_mem),
            match (&state.remote_gpu_name, state.remote_vram_gb) {
                (Some(name), Some(vram)) => format!(" — {name} ({vram:.1} GB)"),
                (Some(name), None) => format!(" — {name}"),
                _ => String::new(),
            }
        ),
        format!("  Engine:      {}", state.engine.label()),
        format!(
            "  Bridge:      {} (127.0.0.1:{} -> remote:{}, PID {})",
            state.bridge_kind.label(),
            state.port,
            state.remote_port,
            state.bridge_pid
        ),
        format!(
            "  Context:     {} ({} slot{})",
            local_llm_ctx_label(state.ctx_size),
            state.parallel_slots,
            if state.parallel_slots == 1 { "" } else { "s" }
        ),
        format!(
            "  Auth:        {}",
            if state.auth_enabled {
                "enabled (loopback bridge key)"
            } else {
                "disabled"
            }
        ),
    ];
    if let Some(note) = state.fallback_note.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("  Fallback:    {note}"));
    }
    if let Some(email) = state.account_email.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("  Account:     {email}"));
    }
    match (state.cu_balance_snapshot, state.cu_rate_hourly) {
        (Some(bal), Some(rate)) => {
            lines.push(format!("  Compute:     {bal:.2} CU balance · {rate:.2} CU/hr"));
        }
        (Some(bal), None) => {
            lines.push(format!("  Compute:     {bal:.2} CU balance"));
        }
        (None, Some(rate)) => {
            lines.push(format!("  Compute:     ~{rate:.2} CU/hr"));
        }
        (None, None) => {}
    }
    lines.join("\n")
}

fn format_colab_status_human(
    status: &ai_personas::colab_cli::runtime::ColabServerStatus,
    auth: &ai_personas::colab_cli::cli_bridge::ColabAuthStatus,
) -> String {
    let mut lines = vec![
        format!("Endpoint: {}", status.endpoint_base),
        format!(
            "State:    {} ({})",
            if status.healthy {
                "RUNNING"
            } else {
                "NOT RUNNING"
            },
            if status.managed {
                "managed Colab bridge"
            } else if status.healthy {
                "external server"
            } else {
                "no active managed Colab bridge"
            }
        ),
        format!("Detail:   {}", status.detail),
    ];
    if let Some(active) = &status.active_model {
        lines.push(format!("Model:    {active}"));
    }
    if !status.served_models.is_empty() {
        lines.push(format!("Served:   {}", status.served_models.join(", ")));
    }
    if let Some(st) = &status.managed_state {
        lines.push(format!(
            "Session:  {} · {} · {}",
            st.colab_session_name,
            st.accelerator.display_label(st.high_mem),
            st.engine.label()
        ));
        lines.push(format!(
            "Bridge:   PID {} · {} · {} ctx · {} slot{} · auth={}",
            st.bridge_pid,
            st.bridge_kind.label(),
            local_llm_ctx_label(st.ctx_size),
            st.parallel_slots,
            if st.parallel_slots == 1 { "" } else { "s" },
            if st.auth_enabled { "on" } else { "off" }
        ));
        if let Some(name) = st.remote_gpu_name.as_deref().filter(|s| !s.is_empty()) {
            let vram = st
                .remote_vram_gb
                .map(|v| format!(" ({v:.1} GB)"))
                .unwrap_or_default();
            lines.push(format!("Hardware: {name}{vram}"));
        }
        if let Some(email) = st.account_email.as_deref().filter(|s| !s.is_empty()) {
            lines.push(format!("Account:  {email}"));
        }
        if st.cu_balance_snapshot.is_some() || st.cu_rate_hourly.is_some() {
            let bal = st
                .cu_balance_snapshot
                .map(|b| format!("{b:.2} CU"))
                .unwrap_or_else(|| "unknown".into());
            let rate = st
                .cu_rate_hourly
                .map(|r| format!("{r:.2} CU/hr"))
                .unwrap_or_else(|| "unknown".into());
            lines.push(format!("Compute:  balance {bal} · rate {rate}"));
        }
    }
    lines.push(format!("Auth:     {}", auth.summary()));
    lines.join("\n")
}

fn validate_colab_ollama_tag(tag: &str) -> std::result::Result<(), String> {
    if tag.is_empty() {
        return Err("Ollama model tag must not be empty.".into());
    }
    if tag.len() > 256 {
        return Err("Ollama model tag exceeds maximum length (256).".into());
    }
    if tag.bytes().any(|b| b < 0x20 || b == 0x7f)
        || tag.chars().any(char::is_whitespace)
        || tag.starts_with('-')
        || tag.contains("..")
        || tag.starts_with('/')
        || tag.ends_with('/')
        || tag.contains('\\')
        || tag.contains('?')
        || tag.contains('#')
    {
        return Err(format!("Invalid Ollama model tag '{tag}'."));
    }
    Ok(())
}

async fn await_until_signal() -> &'static str {
    loop {
        if let Some(sig) = ai_personas::process_control::signal() {
            return sig;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn race_with_signal<F, T>(fut: F, action: &str) -> CliResult<T>
where
    F: std::future::Future<Output = T>,
{
    if let Some(sig) = ai_personas::process_control::signal() {
        return Err(format!("Cancelled {action} ({sig})."));
    }
    tokio::select! {
        biased;
        sig = await_until_signal() => Err(format!("Cancelled {action} ({sig}).")),
        val = fut => {
            if let Some(sig) = ai_personas::process_control::signal() {
                return Err(format!("Cancelled {action} ({sig})."));
            }
            Ok(val)
        }
    }
}

async fn resolve_colab_start_model(
    accel: ai_personas::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
    engine: ai_personas::colab_cli::accelerators::ColabServingEngine,
    model: Option<&str>,
    hf_repo: Option<&str>,
    hf_file: Option<&str>,
) -> CliResult<(String, Option<String>, Option<String>)> {
    use ai_personas::{
        colab_cli::{
            self,
            accelerators::{
                default_t4_gguf_spec, merge_colab_presets, preset_from_hf_safetensors,
                rank_models_for_colab, ColabAccelerator, ColabServingEngine,
            },
        },
        local_llm,
    };
    let req_repo = hf_repo.map(str::trim).filter(|s| !s.is_empty());
    let req_file = hf_file.map(str::trim).filter(|s| !s.is_empty());
    if req_file.is_some() && req_repo.is_none() {
        return Err("Supply --hf-repo together with --hf-file.".into());
    }
    let explicit_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    if let (Some(repo), Some(file)) = (req_repo, req_file) {
        local_llm::validate_hf_repo(repo).map_err(|e| e.to_string())?;
        local_llm::catalog::validate_hf_file(file).map_err(|e| e.to_string())?;
        let spec = local_llm::curated_catalog()
            .into_iter()
            .find(|m| m.hf_repo == repo && m.hf_file == file)
            .filter(|c| explicit_model.is_none_or(|m| m.eq_ignore_ascii_case(&c.model_id)))
            .unwrap_or_else(|| {
                local_llm::LocalModelSpec::custom_hf(
                    explicit_model,
                    repo,
                    file,
                    "Custom Hugging Face GGUF",
                )
            });
        return Ok((spec.model_id, Some(spec.hf_repo), Some(spec.hf_file)));
    }
    if let Some(repo) = req_repo {
        if engine == ColabServingEngine::Ollama {
            validate_colab_ollama_tag(repo).map_err(|e| e.to_string())?;
            let id = explicit_model.unwrap_or(repo).to_owned();
            return Ok((id, Some(repo.to_owned()), None));
        }
        local_llm::validate_hf_repo(repo).map_err(|e| e.to_string())?;
        if engine != ColabServingEngine::LlamaServer && !accel.is_cpu() {
            if let Some(preset) = merge_colab_presets(&[])
                .into_iter()
                .find(|p| p.hf_repo.eq_ignore_ascii_case(repo))
            {
                let id = explicit_model
                    .map(ToOwned::to_owned)
                    .unwrap_or(preset.model_id);
                return Ok((id, Some(preset.hf_repo), preset.hf_file));
            }
        }
        let requested_quant =
            explicit_model.and_then(|m| local_llm::catalog::parse_hf_selector_quant(m).1);
        let mut gguf_checked = false;
        if !engine.is_vllm_or_sglang() {
            if let Some(curated) = local_llm::curated_catalog().into_iter().find(|m| {
                m.hf_repo.eq_ignore_ascii_case(repo)
                    && requested_quant.is_none_or(|q| local_llm_quant_matches(&m.quant, q))
            }) {
                let id = explicit_model
                    .filter(|m| !m.eq_ignore_ascii_case(repo))
                    .map(ToOwned::to_owned)
                    .unwrap_or(curated.model_id);
                return Ok((id, Some(curated.hf_repo), Some(curated.hf_file)));
            }
            let lower_repo = repo.to_ascii_lowercase();
            let wants_gguf = engine == ColabServingEngine::LlamaServer
                || accel.is_cpu()
                || requested_quant.is_some()
                || lower_repo.contains("gguf");
            if wants_gguf {
                gguf_checked = true;
                let found = race_with_signal(
                    local_llm::inspect_huggingface_repo(repo),
                    "inspecting Hugging Face repository",
                )
                .await?
                .map_err(|e| e.to_string())?;
                if !found.is_empty() {
                    let spec = local_llm::catalog::select_repo_quant(&found, requested_quant)
                        .ok_or_else(|| {
                            let available = found
                                .iter()
                                .map(|s| s.quant.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!(
                                "Quantization '{}' not found in Hugging Face repo '{repo}'. Available quants: {available}.",
                                requested_quant.unwrap_or("GGUF")
                            )
                        })?;
                    let id = explicit_model
                        .filter(|m| !m.eq_ignore_ascii_case(repo))
                        .map(ToOwned::to_owned)
                        .unwrap_or(spec.model_id);
                    return Ok((id, Some(spec.hf_repo), Some(spec.hf_file)));
                }
                if engine == ColabServingEngine::LlamaServer || accel.is_cpu() {
                    return Err(format!(
                        "No single-file GGUF found in Hugging Face repo '{repo}'."
                    ));
                }
            }
        }
        if !accel.is_cpu() && (engine.is_vllm_or_sglang() || engine == ColabServingEngine::Auto) {
            match race_with_signal(
                local_llm::inspect_huggingface_safetensors_repo(repo),
                "inspecting Hugging Face safetensors repository",
            )
            .await?
            {
                Ok(spec) => {
                    let preset = preset_from_hf_safetensors(&spec);
                    let id = explicit_model
                        .map(ToOwned::to_owned)
                        .unwrap_or(preset.model_id);
                    return Ok((id, Some(preset.hf_repo), preset.hf_file));
                }
                Err(st_err) => {
                    if engine == ColabServingEngine::Auto && !gguf_checked {
                        if let Ok(found) = race_with_signal(
                            local_llm::inspect_huggingface_repo(repo),
                            "inspecting Hugging Face repository",
                        )
                        .await?
                        {
                            if !found.is_empty() {
                                let spec =
                                    local_llm::catalog::select_repo_quant(&found, requested_quant)
                                        .ok_or_else(|| {
                                            let available = found
                                                .iter()
                                                .map(|s| s.quant.as_str())
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            format!(
                                                "Quantization '{}' not found in Hugging Face repo '{repo}'. Available quants: {available}.",
                                                requested_quant.unwrap_or("GGUF")
                                            )
                                        })?;
                                let id = explicit_model
                                    .filter(|m| !m.eq_ignore_ascii_case(repo))
                                    .map(ToOwned::to_owned)
                                    .unwrap_or(spec.model_id);
                                return Ok((id, Some(spec.hf_repo), Some(spec.hf_file)));
                            }
                        }
                    }
                    return Err(st_err);
                }
            }
        }
        let id = explicit_model.unwrap_or(repo).to_owned();
        return Ok((id, Some(repo.to_owned()), None));
    }
    if let Some(sel) = explicit_model {
        if engine == ColabServingEngine::Ollama
            || (engine == ColabServingEngine::Auto
                && req_repo.is_none()
                && req_file.is_none()
                && colab_cli::looks_like_ollama_tag(sel))
        {
            validate_colab_ollama_tag(sel).map_err(|e| e.to_string())?;
            return Ok((sel.to_owned(), None, None));
        }
        let prefer_preset = engine.auto_prefers_safetensors_preset(accel);
        let (repo_part, requested_quant) = local_llm::catalog::parse_hf_selector_quant(sel);
        let mut preset_match = merge_colab_presets(&[]).into_iter().find(|p| {
            p.model_id.eq_ignore_ascii_case(sel)
                || p.hf_repo.eq_ignore_ascii_case(sel)
                || (requested_quant.is_none() && p.hf_repo.eq_ignore_ascii_case(repo_part))
        });
        if prefer_preset {
            if let Some(preset) = preset_match.take() {
                return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
            }
        }
        if !engine.is_vllm_or_sglang() {
            let curated_match = local_llm::find_curated_model(sel).filter(|c| {
                !(requested_quant.is_some_and(|req| !local_llm_quant_matches(&c.quant, req))
                    && repo_part.contains('/'))
            });
            if let Some(curated) = curated_match {
                return Ok((curated.model_id, Some(curated.hf_repo), Some(curated.hf_file)));
            }
        }
        if engine != ColabServingEngine::LlamaServer && !accel.is_cpu() {
            if let Some(preset) = preset_match {
                return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
            }
        }
        if repo_part.contains('/') {
            let mut safetensors_err: Option<String> = None;
            if prefer_preset
                && requested_quant.is_none()
                && !colab_cli::looks_like_gguf_selector(sel)
            {
                local_llm::validate_hf_repo(repo_part).map_err(|e| e.to_string())?;
                match race_with_signal(
                    local_llm::inspect_huggingface_safetensors_repo(repo_part),
                    "inspecting Hugging Face safetensors repository",
                )
                .await?
                {
                    Ok(spec) => {
                        let preset = preset_from_hf_safetensors(&spec);
                        return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
                    }
                    Err(err) => {
                        if engine == ColabServingEngine::Auto {
                            safetensors_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
            if engine.is_vllm_or_sglang() {
                return Err(format!(
                    "Engine '{}' requires a Hugging Face safetensors repo without a GGUF ':QUANT' suffix (got '{sel}').",
                    engine.label()
                ));
            }
            let found = race_with_signal(
                local_llm::inspect_huggingface_repo(sel),
                "inspecting Hugging Face repository",
            )
            .await?
            .map_err(|e| e.to_string())?;
            if !found.is_empty() {
                let spec = local_llm::catalog::select_repo_quant(&found, requested_quant)
                    .ok_or_else(|| {
                        let available = found
                            .iter()
                            .map(|s| s.quant.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "Quantization '{}' not found in Hugging Face repo '{repo_part}'. Available quants: {available}.",
                            requested_quant.unwrap_or("GGUF")
                        )
                    })?;
                return Ok((spec.model_id, Some(spec.hf_repo), Some(spec.hf_file)));
            }
            if requested_quant.is_none()
                && ((engine == ColabServingEngine::Auto && !accel.is_cpu())
                    || engine.is_vllm_or_sglang())
            {
                if let Some(err) = safetensors_err {
                    return Err(format!(
                        "No single-file GGUF or safetensors weights found in Hugging Face repo '{repo_part}': {err}"
                    ));
                }
                local_llm::validate_hf_repo(repo_part).map_err(|e| e.to_string())?;
                let spec = race_with_signal(
                    local_llm::inspect_huggingface_safetensors_repo(repo_part),
                    "inspecting Hugging Face safetensors repository",
                )
                .await?
                .map_err(|e| e.to_string())?;
                let preset = preset_from_hf_safetensors(&spec);
                return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
            }
            return Err(format!(
                "No single-file GGUF found in Hugging Face repo '{repo_part}'."
            ));
        }
        return Err(format!(
            "Unknown Colab model '{sel}'. Run `ai-personas colab models` to list models, pass `auto`, or pass a Hugging Face owner/repo[:QUANT] or --hf-repo."
        ));
    }
    if engine == ColabServingEngine::Ollama {
        return Ok(("qwen2.5:7b".to_owned(), None, None));
    }
    if engine.auto_prefers_safetensors_preset(accel) {
        let chosen = colab_cli::default_preset_for_accelerator(accel, high_mem, engine)
            .ok_or_else(|| {
                format!(
                    "No curated vLLM/SGLang/TPU preset model is available for Google Colab {}.",
                    accel.display_label(high_mem)
                )
            })?;
        return Ok((chosen.model_id, Some(chosen.hf_repo), chosen.hf_file));
    }
    if accel == ColabAccelerator::T4 {
        if let Some(chosen) = default_t4_gguf_spec() {
            return Ok((chosen.model_id, Some(chosen.hf_repo), Some(chosen.hf_file)));
        }
    }
    let ranked = rank_models_for_colab(accel, high_mem, &[]);
    let chosen = ranked
        .iter()
        .find(|m| m.is_suggested_best)
        .or_else(|| ranked.iter().find(|m| m.estimate.fit.runnable()))
        .ok_or_else(|| {
            format!(
                "No runnable model fits Google Colab {}",
                accel.display_label(high_mem)
            )
        })?;
    Ok((
        chosen.spec.model_id.clone(),
        Some(chosen.spec.hf_repo.clone()),
        Some(chosen.spec.hf_file.clone()),
    ))
}


fn resolve_lease_token(cli_token: Option<String>) -> CliResult<String> {
    resolve_lease_token_from(cli_token, std::env::var("AI_PERSONAS_LEASE_TOKEN").ok())
}

fn resolve_lease_token_from(
    cli_token: Option<String>,
    env_token: Option<String>,
) -> CliResult<String> {
    cli_token
        .or(env_token)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "missing lease token: pass --lease-token or set AI_PERSONAS_LEASE_TOKEN".to_owned()
        })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut term) = sigterm {
                    term.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn cli_wants_json(cli: &Cli) -> bool {
    matches!(
        &cli.command,
        Command::LocalLlm { json: true, .. }
            | Command::Colab { json: true, .. }
            | Command::Fabric { json: true, .. }
    )
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args_os();
    let _ = args.next();
    if let (Some(arg), None) = (args.next(), args.next()) {
        let arg_os = arg.as_os_str();
        if arg_os == std::ffi::OsStr::new("--wasi-worker") {
            if let Err(error) = ai_personas::neural::commands::wasi_worker() {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
        if arg_os == std::ffi::OsStr::new("--compute-worker") {
            if let Err(error) = ai_personas::neural::workspace::compute_worker() {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
    }
    let cli = Cli::parse();
    let json_output = cli_wants_json(&cli);
    match run(cli).await {
        Ok(()) => {
            if let Some(code) = ai_personas::process_control::exit_code() {
                std::process::exit(code);
            }
        }
        Err(error) => {
            let live_secrets = ai_personas::secret_hygiene::collect_live_secrets(&[]);
            let redacted_error =
                ai_personas::secret_hygiene::redact_text(&error, &live_secrets).text;
            let payload = serde_json::json!({
                "status": "error",
                "error": redacted_error,
                "automatic_retry": false,
            });
            if json_output {
                println!("{payload}");
            } else {
                eprintln!("{payload}");
            }
            std::process::exit(ai_personas::process_control::exit_code().unwrap_or(1));
        }
    }
}
async fn run(cli: Cli) -> CliResult<()> {
    let needs_signals = match &cli.command {
        Command::LocalLlm {
            command: LocalLlmCommand::Start { .. },
            ..
        }
        | Command::Colab { .. } => true,
        Command::Neural { command, .. } => matches!(
            command.as_ref(),
            ai_personas::neural::cli::Command::Run { .. }
                | ai_personas::neural::cli::Command::Init { .. }
                | ai_personas::neural::cli::Command::ConnectCodex(_)
                | ai_personas::neural::cli::Command::ConnectLocalLlm { .. }
                | ai_personas::neural::cli::Command::ConnectColab { .. }
                | ai_personas::neural::cli::Command::InstallOpenscad { .. }
                | ai_personas::neural::cli::Command::RenderScad { .. }
                | ai_personas::neural::cli::Command::InstallCommand { .. }
                | ai_personas::neural::cli::Command::RunCommand { .. }
        ),
        _ => false,
    };
    let _signals = if needs_signals {
        Some(ai_personas::process_control::install().map_err(|e| e.to_string())?)
    } else {
        None
    };
    if let Command::LocalLlm { json, command } = cli.command {
        use ai_personas::local_llm;
        match command {
            LocalLlmCommand::Hardware => {
                let hw = local_llm::LocalHardwareProfile::detect();
                let llama_server_path =
                    local_llm::find_installed_llama_server().map(|(p, _)| p);
                let ranked = local_llm::rank_models_for_hardware(&hw, &[], None);
                let suggested = ranked.iter().find(|m| m.is_suggested_best).cloned();
                let bench_ref = suggested
                    .as_ref()
                    .or_else(|| ranked.iter().find(|m| !m.estimate.matched_profile.is_empty()))
                    .map(|m| &m.estimate);
                if json {
                    return emit(&serde_json::json!({
                        "hardware": hw,
                        "summary": hw.summary_line(),
                        "gpu_headline": hw.gpu_headline(),
                        "benchmark_profile": bench_ref.map(|e| serde_json::json!({
                            "matched_profile": e.matched_profile,
                            "source": e.benchmark_source,
                            "confidence": e.confidence,
                        })),
                        "llama_server_installed": llama_server_path,
                        "suggested_best": suggested,
                    }));
                }
                println!(
                    "{}",
                    format_local_llm_hardware_human(
                        &hw,
                        llama_server_path.as_ref(),
                        suggested.as_ref(),
                        bench_ref,
                    )
                );
                return Ok(());
            }
            LocalLlmCommand::Models {
                search,
                repo,
                trending,
                port,
                runnable_only,
            } => {
                let hw = local_llm::LocalHardwareProfile::detect();
                let status = local_llm::probe_server(&local_llm::default_endpoint_base(port)).await;
                let extra = if let Some(r) = repo {
                    local_llm::inspect_huggingface_repo(&r)
                        .await
                        .map_err(|e| e.to_string())?
                } else if let Some(q) = search {
                    local_llm::search_huggingface_gguf(&q, 8)
                        .await
                        .map_err(|e| e.to_string())?
                } else if trending {
                    local_llm::discover_trending_huggingface_gguf(12)
                        .await
                        .map_err(|e| e.to_string())?
                } else {
                    Vec::new()
                };
                let running_model = status.active_model.as_deref().filter(|_| status.healthy);
                let mut ranked = local_llm::rank_models_for_hardware(&hw, &extra, running_model);
                let (suggested, fastest, highest_quality) = local_llm_pick_callouts(&ranked);
                if runnable_only {
                    ranked.retain(|m| m.estimate.fit.runnable());
                }
                if json {
                    return emit(&serde_json::json!({
                        "hardware": {
                            "summary": hw.summary_line(),
                            "gpu_headline": hw.gpu_headline(),
                            "cpu_model": hw.cpu_model,
                            "physical_cores": hw.physical_cores,
                            "logical_cores": hw.logical_cores,
                            "has_avx2": hw.has_avx2,
                            "has_avx512": hw.has_avx512,
                            "has_neon": hw.has_neon,
                            "ram_total_gb": hw.ram_total_gb,
                            "ram_available_gb": hw.ram_available_gb,
                            "accelerator": hw.accelerator,
                            "has_gpu": hw.has_gpu(),
                            "gpus": hw.gpus,
                            "unexposed_host_gpus": hw.unexposed_host_gpus,
                            "gpu_access_hint": hw.gpu_access_hint,
                            "total_vram_gb": hw.total_vram_gb,
                            "gpu_bandwidth_gb_s": hw.gpu_bandwidth_gb_s,
                            "cpu_bandwidth_gb_s": hw.cpu_bandwidth_gb_s,
                            "capability_tier": hw.capability_tier,
                            "recommended_rig_label": hw.recommended_rig_label,
                            "runnable_models_note": hw.runnable_models_note,
                        },
                        "server": status,
                        "runnable_only": runnable_only,
                        "suggested_best": suggested,
                        "fastest": fastest,
                        "highest_quality": highest_quality,
                        "models": ranked,
                    }));
                }
                println!(
                    "{}",
                    format_local_llm_models_human(
                        &hw,
                        &status,
                        suggested.as_ref(),
                        fastest.as_ref(),
                        highest_quality.as_ref(),
                        &ranked,
                    )
                );
                return Ok(());
            }
            LocalLlmCommand::Start {
                model,
                hf_repo,
                hf_file,
                port,
            } => {
                let hw = local_llm::LocalHardwareProfile::detect();
                let req_repo = hf_repo.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let req_file = hf_file.as_deref().map(str::trim).filter(|s| !s.is_empty());
                if req_repo.is_some() != req_file.is_some() {
                    return Err("Supply both --hf-repo and --hf-file together.".into());
                }
                let spec = if let (Some(r), Some(f)) = (req_repo, req_file) {
                    let explicit_model = model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
                    local_llm::curated_catalog()
                        .into_iter()
                        .find(|m| m.hf_repo == r && m.hf_file == f)
                        .filter(|c| {
                            explicit_model
                                .is_none_or(|m| m.eq_ignore_ascii_case(&c.model_id))
                        })
                        .unwrap_or_else(|| {
                            local_llm::LocalModelSpec::custom_hf(
                                explicit_model,
                                r,
                                f,
                                "Custom Hugging Face GGUF",
                            )
                        })
                } else if let Some(sel) = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                {
                    let (repo_part, requested_quant) =
                        local_llm::catalog::parse_hf_selector_quant(sel);
                    let curated_match = local_llm::find_curated_model(sel).filter(|c| {
                        !(requested_quant
                            .is_some_and(|req| !local_llm_quant_matches(&c.quant, req))
                            && repo_part.contains('/'))
                    });
                    if let Some(curated) = curated_match {
                        curated
                    } else if repo_part.contains('/') {
                        let found = race_with_signal(
                            local_llm::inspect_huggingface_repo(sel),
                            "inspecting Hugging Face repository",
                        )
                        .await?
                        .map_err(|e| e.to_string())?;
                        if found.is_empty() {
                            return Err(format!(
                                "No single-file GGUF found in Hugging Face repo '{repo_part}'."
                            ));
                        }
                        local_llm::catalog::select_repo_quant(&found, requested_quant).ok_or_else(
                            || {
                                let available = found
                                    .iter()
                                    .map(|s| s.quant.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!(
                                    "Quantization '{}' not found in Hugging Face repo '{repo_part}'. Available quants: {available}.",
                                    requested_quant.unwrap_or("GGUF")
                                )
                            },
                        )?
                    } else {
                        return Err(format!(
                            "Unknown local model '{sel}'. Run `ai-personas local-llm models` to list available models or pass a Hugging Face owner/repo[:QUANT]."
                        ));
                    }
                } else {
                    let ranked = local_llm::rank_models_for_hardware(&hw, &[], None);
                    ranked
                        .iter()
                        .find(|m| m.is_suggested_best)
                        .or_else(|| ranked.iter().find(|m| m.estimate.fit.runnable()))
                        .map(|m| m.spec.clone())
                        .ok_or_else(|| {
                            "No runnable model fits this machine's hardware profile".to_owned()
                        })?
                };
                let (cancel, cancel_guard) = LocalLlmSignalCancelGuard::spawn();
                let state = local_llm::ensure_model_running(
                    &spec,
                    &hw,
                    port,
                    &|p| {
                        if json {
                            eprintln!(
                                "{}",
                                serde_json::json!({
                                    "event": "local_llm_progress",
                                    "phase": p.phase,
                                    "message": p.message,
                                    "downloaded_bytes": p.downloaded_bytes,
                                    "total_bytes": p.total_bytes,
                                    "speed_bytes_per_sec": p.speed_bytes_per_sec,
                                })
                            );
                        } else if let Some(pct) = p.pct() {
                            if p.speed_bytes_per_sec > 0.0 {
                                eprintln!(
                                    "[{}] {} ({:.1}%, {:.1} MB/s)",
                                    p.phase,
                                    p.message,
                                    pct * 100.0,
                                    p.speed_bytes_per_sec / (1024.0 * 1024.0)
                                );
                            } else {
                                eprintln!("[{}] {} ({:.1}%)", p.phase, p.message, pct * 100.0);
                            }
                        } else {
                            eprintln!("[{}] {}", p.phase, p.message);
                        }
                    },
                    Some(cancel),
                )
                .await;
                cancel_guard.finish().await;
                let state = state.map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({
                        "status": "running",
                        "hardware": hw,
                        "hardware_summary": hw.summary_line(),
                        "server": state,
                    }));
                }
                println!("{}", format_local_llm_start_ready_human(&hw, &state));
                return Ok(());
            }
            LocalLlmCommand::Status { port, endpoint } => {
                let target = match endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(ep) => local_llm::normalize_loopback_endpoint_base(ep)
                        .map_err(|e| e.to_string())?,
                    None => local_llm::default_endpoint_base(port),
                };
                let status = local_llm::probe_server(&target).await;
                if json {
                    return emit(&serde_json::json!({
                        "endpoint": target,
                        "server": status,
                    }));
                }
                println!("{}", format_local_llm_status_human(&status));
                return Ok(());
            }
            LocalLlmCommand::Stop => {
                let stopped = local_llm::stop_managed_server()
                    .map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({"stopped": stopped}));
                }
                if stopped {
                    println!("Stopped managed local LLM server.");
                } else {
                    println!("No managed local LLM server was running.");
                }
                return Ok(());
            }
        }
    }
    if let Command::ForgeVerify { shadow_db } = cli.command {
        let report = ai_personas::neural::evolution::forge_verify_shadow_db(&shadow_db)?;
        emit(&report)?;
        return Ok(());
    }
    if let Command::CanaryVerify {
        sqlite,
        require_awake,
    } = cli.command
    {
        let report =
            ai_personas::neural::evolution::canary_verify_shadow_db_async(&sqlite, require_awake)
                .await?;
        emit(&report)?;
        return Ok(());
    }
    if let Command::Fabric { json, command } = cli.command {
        let reg = ai_personas::fabric::FabricRegistry::open_default()?;
        match command {
            FabricCommand::Enroll {
                surface,
                label,
                account,
                endpoint,
                model,
                plan,
            } => {
                let kind = ai_personas::fabric::PoolSurfaceKind::from_slug(&surface).ok_or_else(
                    || format!("unknown fabric surface '{surface}'"),
                )?;
                let endpoint = match endpoint {
                    Some(raw) if kind == ai_personas::fabric::PoolSurfaceKind::RemoteEndpoint => {
                        Some(ai_personas::provider::capability_probe::normalize_remote_endpoint_base(&raw)?)
                    }
                    other => other,
                };
                let pool_id = ai_personas::fabric::QuotaPoolId::new(
                    kind.vendor_slug(),
                    kind.surface_slug(),
                    &account,
                );
                let pool = ai_personas::fabric::EnrolledPool {
                    pool_id: pool_id.clone(),
                    vendor: kind.vendor_slug().to_owned(),
                    surface: kind.surface_slug().to_owned(),
                    role: kind.constitutional_role(),
                    label: label.unwrap_or_else(|| format!("{} ({})", kind.vendor_slug(), kind.surface_slug())),
                    account_hint: account,
                    endpoint,
                    default_model: model,
                    plan_slug: plan,
                    monthly_list_usd: None,
                    included_units: None,
                    enabled: true,
                    updated_unix: ai_personas::fabric::now_unix_secs(),
                };
                reg.upsert_pool(&pool)?;
                if json {
                    emit(&pool)?;
                } else {
                    println!("Enrolled pool {} [{}] ({})", pool.pool_id, pool.role.as_str(), pool.label);
                }
            }
            FabricCommand::Status => {
                let db_path = reg.path.clone();
                let discovery = tokio::task::spawn_blocking(move || {
                    ai_personas::fabric::FabricRegistry::open(&db_path)
                        .ok()
                        .map(|r| ai_personas::fabric::discover_and_enroll_logged_in_subscriptions(&r))
                })
                .await
                .ok()
                .flatten();
                let pools = reg.list_pools()?;
                if json {
                    emit(&pools)?;
                } else {
                    if pools.is_empty() {
                        println!("No pools enrolled in {}.", reg.path.display());
                    } else {
                        for p in &pools {
                            println!(
                                "{}  [{}]  {}  enabled={}",
                                p.pool_id,
                                p.role.as_str(),
                                p.label,
                                p.enabled
                            );
                        }
                        if let Some(rec) = discovery
                            .as_ref()
                            .and_then(|d| d.recommended_direct_wire.as_ref())
                        {
                            println!(
                                "Recommended DirectWire: {} ({}) model={} — {}",
                                rec.label,
                                rec.access_mode,
                                rec.default_model.as_deref().unwrap_or("default"),
                                rec.reason
                            );
                        }
                    }
                    let now_u = ai_personas::fabric::now_unix_secs();
                    if let (
                        Ok((strategy, strategy_source)),
                        Ok((preset, preset_source)),
                        Ok(effective_preset),
                        Ok(detected_plan),
                        Ok(budget),
                    ) = (
                        reg.get_routing_strategy_with_source(),
                        reg.get_browser_budget_preset_with_source(),
                        reg.effective_browser_budget_preset(),
                        reg.get_detected_browser_plan(),
                        reg.browser_budget_snapshot(now_u),
                    ) {
                        let plan_label = detected_plan
                            .map(|p| p.as_str().to_owned())
                            .unwrap_or_else(|| "unknown".to_owned());
                        let breaker_note = match budget.breaker_until_unix {
                            Some(until) if until > now_u => {
                                format!(", breaker=OPEN({}s)", until.saturating_sub(now_u))
                            }
                            Some(_) => ", breaker=OPEN(manual_reset)".to_owned(),
                            None => String::new(),
                        };
                        println!(
                            "Routing strategy: {} (source={}) | Browser preset: {} (source={}, effective={}, plan={})",
                            strategy.as_str(),
                            strategy_source,
                            preset.as_str(),
                            preset_source,
                            effective_preset.as_str(),
                            plan_label,
                        );
                        println!(
                            "Browser budget: hourly {}/{}, daily {}/{}, spacing={}s{}",
                            budget.hourly_used,
                            budget.hourly_cap,
                            budget.daily_used,
                            budget.daily_cap,
                            budget.min_spacing_secs,
                            breaker_note,
                        );
                    }
                }
            }
            FabricCommand::Config {
                routing_strategy,
                browser_budget_preset,
                reset,
            } => {
                let parsed_strategy = match routing_strategy.as_deref() {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            return Err("--routing-strategy cannot be empty".into());
                        }
                        Some(
                            <ai_personas::fabric::RoutingStrategy as std::str::FromStr>::from_str(
                                trimmed,
                            )
                            .map_err(|e| format!("invalid --routing-strategy '{trimmed}': {e}"))?,
                        )
                    }
                    None => None,
                };
                let parsed_preset = match browser_budget_preset.as_deref() {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            return Err("--browser-budget-preset cannot be empty".into());
                        }
                        Some(
                            <ai_personas::fabric::BrowserBudgetPreset as std::str::FromStr>::from_str(
                                trimmed,
                            )
                            .map_err(|e| {
                                format!("invalid --browser-budget-preset '{trimmed}': {e}")
                            })?,
                        )
                    }
                    None => None,
                };

                let set_strategy = parsed_strategy.is_some();
                let set_preset = parsed_preset.is_some();
                let mut changed = false;
                if reset {
                    reg.clear_routing_strategy()?;
                    reg.clear_browser_budget_preset()?;
                    changed = true;
                } else {
                    if let Some(strategy) = parsed_strategy {
                        reg.set_routing_strategy(strategy)?;
                        changed = true;
                    }
                    if let Some(preset) = parsed_preset {
                        reg.set_browser_budget_preset(preset)?;
                        changed = true;
                    }
                }

                let (active_strategy, strategy_source) = reg.get_routing_strategy_with_source()?;
                let (active_preset, preset_source) = reg.get_browser_budget_preset_with_source()?;
                let effective_preset = reg.effective_browser_budget_preset()?;
                let detected_plan = reg
                    .get_detected_browser_plan()?
                    .map(|p| p.as_str().to_owned());
                let now_u = ai_personas::fabric::now_unix_secs();
                let browser_budget = reg.browser_budget_snapshot(now_u)?;
                let state_root_for_probe = cli.state_root.clone();
                let live_bridge = tokio::task::spawn_blocking(move || {
                    ai_personas::neural::mcp_gateway::probe_live_browser_bridge_status(
                        state_root_for_probe.as_deref(),
                    )
                })
                .await
                .ok()
                .flatten();
                let extension_version = live_bridge
                    .as_ref()
                    .and_then(|st| st.extension_version.clone());
                let extension_outdated = live_bridge.as_ref().is_some_and(
                    ai_personas::neural::mcp_gateway::BrowserBridgeStatus::is_extension_outdated,
                );

                let active_strategy_str = active_strategy.as_str().to_owned();
                let active_preset_str = active_preset.as_str().to_owned();
                let effective_preset_str = effective_preset.as_str().to_owned();

                let mut env_overrides = serde_json::Map::new();
                for var_name in [
                    "AI_PERSONAS_ROUTING_STRATEGY",
                    "AI_PERSONAS_BROWSER_BUDGET_PRESET",
                    "AI_PERSONAS_BROWSER_HOURLY_CAP",
                    "AI_PERSONAS_BROWSER_DAILY_CAP",
                    "AI_PERSONAS_BROWSER_COOLDOWN_SECS",
                ] {
                    if let Ok(val) = std::env::var(var_name) {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            env_overrides.insert(
                                var_name.to_owned(),
                                serde_json::Value::String(trimmed.to_owned()),
                            );
                        }
                    }
                }

                if json {
                    emit(&serde_json::json!({
                        "fabric_db": reg.path.to_string_lossy(),
                        "changed": changed,
                        "routing_strategy": active_strategy_str,
                        "routing_strategy_source": strategy_source,
                        "browser_budget_preset": active_preset_str,
                        "browser_budget_preset_source": preset_source,
                        "effective_browser_budget_preset": effective_preset_str,
                        "detected_plan": detected_plan,
                        "browser_budget": browser_budget,
                        "expected_extension_version": ai_personas::neural::mcp_gateway::EXPECTED_BROWSER_EXTENSION_VERSION,
                        "extension_version": extension_version,
                        "extension_outdated": extension_outdated,
                        "env_overrides": env_overrides,
                    }))?;
                } else {
                    if reset {
                        println!(
                            "Reset persisted routing_strategy and browser_budget_preset in {}.",
                            reg.path.display()
                        );
                    }
                    println!("Fabric DB: {}", reg.path.display());
                    println!(
                        "Routing strategy: {} (source: {})",
                        active_strategy_str, strategy_source
                    );
                    println!(
                        "Browser budget preset: {} (source: {}, effective: {}, detected_plan: {})",
                        active_preset_str,
                        preset_source,
                        effective_preset_str,
                        detected_plan.as_deref().unwrap_or("unknown"),
                    );
                    let breaker_summary = match (
                        browser_budget.breaker_until_unix,
                        browser_budget.breaker_reason.as_deref(),
                    ) {
                        (Some(until), Some(reason)) if until > now_u => format!(
                            ", breaker=OPEN({}s: {reason})",
                            until.saturating_sub(now_u)
                        ),
                        (Some(_), Some(reason)) => {
                            format!(", breaker=OPEN(manual_reset: {reason})")
                        }
                        (Some(until), None) if until > now_u => {
                            format!(", breaker=OPEN({}s)", until.saturating_sub(now_u))
                        }
                        (Some(_), None) => ", breaker=OPEN(manual_reset)".to_owned(),
                        (None, _) => String::new(),
                    };
                    let next_allowed_summary = match browser_budget.next_allowed_unix {
                        Some(ts) if ts > now_u => {
                            format!(", next_allowed_in={}s", ts.saturating_sub(now_u))
                        }
                        _ => String::new(),
                    };
                    println!(
                        "Browser budget: hourly {}/{}, daily {}/{}, min_spacing={}s{}{}",
                        browser_budget.hourly_used,
                        browser_budget.hourly_cap,
                        browser_budget.daily_used,
                        browser_budget.daily_cap,
                        browser_budget.min_spacing_secs,
                        next_allowed_summary,
                        breaker_summary,
                    );
                    if strategy_source.to_ascii_lowercase().contains("env") {
                        if set_strategy {
                            println!(
                                "Note: persisted routing_strategy to fabric.sqlite, but active value is shadowed by env ({strategy_source})."
                            );
                        } else {
                            println!(
                                "Note: routing_strategy is overridden by env ({strategy_source})."
                            );
                        }
                    }
                    if preset_source.to_ascii_lowercase().contains("env") {
                        if set_preset {
                            println!(
                                "Note: persisted browser_budget_preset to fabric.sqlite, but active value is shadowed by env ({preset_source})."
                            );
                        } else {
                            println!(
                                "Note: browser_budget_preset is overridden by env ({preset_source})."
                            );
                        }
                    }
                    if !env_overrides.is_empty() {
                        let pairs: Vec<String> = env_overrides
                            .iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| format!("{k}={s}")))
                            .collect();
                        if !pairs.is_empty() {
                            println!("Env overrides: {}", pairs.join(", "));
                        }
                    }
                    if let Some(note) = format_outdated_extension_cli_note(live_bridge.as_ref()) {
                        println!("{note}");
                    }
                }
            }
            FabricCommand::SyncManifests { dir } => {
                let count = reg.sync_declarative_manifests(dir.as_deref())?;
                if json {
                    emit(&serde_json::json!({ "synced_manifests": count, "pools": reg.list_pools()? }))?;
                } else {
                    println!("Synced {count} declarative provider manifest(s) into {}.", reg.path.display());
                }
            }
            FabricCommand::Probe { mcp_port } => {
                let colab = ai_personas::colab_cli::runtime::load_live_colab_state();
                let colab_auth_mode = colab
                    .as_ref()
                    .map(|st| st.auth_mode)
                    .unwrap_or(ai_personas::colab_cli::ColabAuthMode::OAuth2);
                let colab_bin = colab
                    .as_ref()
                    .map(|st| st.colab_binary.trim())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let colab_cu_probe = tokio::task::spawn_blocking(move || {
                    let bin_path = ai_personas::colab_cli::find_colab_binary(colab_bin.as_deref());
                    let bin_arg = bin_path
                        .as_deref()
                        .and_then(|p| p.to_str())
                        .or(colab_bin.as_deref());
                    let auth = ai_personas::colab_cli::probe_auth(bin_arg, colab_auth_mode);
                    if !auth.is_signed_in() {
                        return None;
                    }
                    let account = auth.email().unwrap_or("default").to_owned();
                    ai_personas::colab_cli::cli_bridge::probe_usage(bin_arg, colab_auth_mode)
                        .ok()
                        .map(|u| (account, u))
                })
                .await
                .ok()
                .flatten();
                let synced_colab_pool = colab_cu_probe.as_ref().and_then(|(account, usage)| {
                    let burn = (usage.consumption_rate_hourly > 0.0)
                        .then_some(usage.consumption_rate_hourly);
                    ai_personas::fabric::sync_colab_cu_to_fabric_registry_in(
                        &reg,
                        account,
                        usage.balance_compute_units,
                        burn,
                        true,
                        usage.probed_unix,
                    )
                    .ok()
                    .map(|id| id.to_string())
                });
                let acp_agents = ai_personas::protocol::acp::scan_installed_acp_agents();
                let tunnel = ai_personas::neural::tunnel_manager::detect_tunnel_backends();
                let keys: Vec<serde_json::Value> = [
                    ("GEMINI_API_KEY", "google"),
                    ("GOOGLE_API_KEY", "google"),
                    ("OPENAI_API_KEY", "openai"),
                    ("ANTHROPIC_API_KEY", "anthropic"),
                    ("OPENROUTER_API_KEY", "openrouter"),
                ]
                .into_iter()
                .map(|(env_var, vendor)| {
                    serde_json::json!({
                        "env_var": env_var,
                        "vendor": vendor,
                        "present": std::env::var(env_var).is_ok_and(|v| !v.trim().is_empty()),
                    })
                })
                .collect();
                let db_path = reg.path.clone();
                let discovery = tokio::task::spawn_blocking(move || {
                    ai_personas::fabric::FabricRegistry::open(&db_path)
                        .ok()
                        .map(|r| ai_personas::fabric::discover_and_enroll_logged_in_subscriptions(&r))
                })
                .await
                .ok()
                .flatten();
                let pairing = ai_personas::protocol::acp::build_loopback_mcp_config(mcp_port, "<lease-token>");
                let now_u = ai_personas::fabric::now_unix_secs();
                let (routing_strategy, routing_strategy_source) = reg
                    .get_routing_strategy_with_source()
                    .ok()
                    .map(|(s, src)| (Some(s.as_str().to_owned()), Some(src)))
                    .unwrap_or((None, None));
                let (browser_budget_preset, browser_budget_preset_source) = reg
                    .get_browser_budget_preset_with_source()
                    .ok()
                    .map(|(p, src)| (Some(p.as_str().to_owned()), Some(src)))
                    .unwrap_or((None, None));
                let detected_plan = reg
                    .get_detected_browser_plan()
                    .ok()
                    .flatten()
                    .map(|p| p.as_str().to_owned());
                let browser_budget = reg.browser_budget_snapshot(now_u).ok();
                let report = serde_json::json!({
                    "colab_active": colab.is_some(),
                    "colab_cu_pool_id": synced_colab_pool,
                    "colab_cu_usage": colab_cu_probe.as_ref().map(|(_, u)| u),
                    "acp_agents": acp_agents,
                    "detected_credit_keys": keys,
                    "tunnel": tunnel,
                    "mcp_gateway_url": format!("http://127.0.0.1:{mcp_port}/mcp"),
                    "mcp_pairing_config": pairing,
                    "recommended_direct_wire": discovery.as_ref().and_then(|d| d.recommended_direct_wire.as_ref()),
                    "model_catalog": discovery.as_ref().map(|d| &d.model_catalog),
                    "discovery": discovery,
                    "routing_strategy": routing_strategy,
                    "routing_strategy_source": routing_strategy_source,
                    "browser_budget_preset": browser_budget_preset,
                    "browser_budget_preset_source": browser_budget_preset_source,
                    "detected_plan": detected_plan,
                    "browser_budget": browser_budget,
                    "probed_unix": now_u,
                });
                if json {
                    emit(&report)?;
                } else {
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                }
            }
            FabricCommand::Handoff {
                surface,
                brief,
                task_id,
                actor,
                open_browser,
            } => {
                let target = ai_personas::neural::web_handoff::SurfaceTarget::from_surface_str(
                    &surface,
                )
                .ok_or_else(|| {
                    format!(
                        "unknown handoff surface '{surface}'. Supported surfaces: gemini_tasks, gemini_chat, gemini_notebook, gemini_agent, claude_web, chatgpt_web."
                    )
                })?;
                let seed = ai_personas::neural::web_handoff::AtomicTicketSeed::build(
                    &task_id, &actor, target, &brief,
                )?;
                let browser = if open_browser {
                    Some(ai_personas::neural::web_handoff::warm_or_launch_surface(target)?)
                } else {
                    None
                };
                let out = serde_json::json!({
                    "seed": seed,
                    "browser": browser,
                });
                if json {
                    emit(&out)?;
                } else {
                    println!("Atomic prompt:
{}

Target URL: {}", out["seed"]["prompt"].as_str().unwrap_or(""), target.url());
                }
            }
            FabricCommand::McpServe {
                port,
                workspace,
                public_base_url,
                allowed_host,
            } => {
                if !workspace.join("neural.sqlite").is_file() {
                    let _ = ai_personas::neural::store::Store::create(&workspace, |_| Ok(()))
                        .map_err(|e| e.to_string())?;
                }
                let env_public_url =
                    std::env::var(ai_personas::neural::tunnel_manager::ENV_PUBLIC_URL)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                let effective_public_url = public_base_url.or(env_public_url);
                let mut effective_allowed_hosts = allowed_host;
                if let Some(ref pub_url) = effective_public_url {
                    if let Some(h) = ai_personas::neural::tunnel_manager::extract_host(pub_url) {
                        if !effective_allowed_hosts
                            .iter()
                            .any(|x| x.eq_ignore_ascii_case(&h))
                        {
                            effective_allowed_hosts.push(h);
                        }
                    }
                }
                let handle = ai_personas::neural::mcp_gateway::spawn_mcp_gateway(
                    port,
                    ai_personas::neural::mcp_gateway::McpGatewayConfig {
                        workspace_root: workspace,
                        public_base_url: effective_public_url,
                        allowed_public_hosts: effective_allowed_hosts,
                        bootstrap_bearer_token: std::env::var("AI_PERSONAS_MCP_BOOTSTRAP_TOKEN")
                            .ok()
                            .filter(|s| !s.trim().is_empty()),
                    },
                )
                .await?;
                if json {
                    emit(&serde_json::json!({
                        "listening": handle.local_addr.to_string(),
                        "mcp_url": format!("http://127.0.0.1:{}/mcp", handle.port()),
                    }))?;
                } else {
                    println!("MCP 2026-07-28 gateway listening on http://127.0.0.1:{}/mcp", handle.port());
                }
                wait_for_shutdown_signal().await;
                handle.shutdown();
            }
            FabricCommand::Bootstrap {
                workspace,
                mcp_port,
                prewarm_browser,
            } => {
                let mut cfg = ai_personas::neural::bootstrap::AtomicBootstrapConfig::for_workspace(
                    &workspace, mcp_port,
                );
                cfg.prewarm_gemini_browser = prewarm_browser;
                let runtime = ai_personas::neural::bootstrap::PersonaBootstrapFsm::new(cfg)
                    .run()
                    .await?;
                if json {
                    emit(&runtime.report)?;
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&runtime.report).map_err(|e| e.to_string())?
                    );
                }
                runtime.gateway.shutdown();
            }
            FabricCommand::Tasks { workspace } => {
                if !workspace.join("neural.sqlite").is_file() {
                    return Err(format!(
                        "Workspace {} is not initialized (missing neural.sqlite)",
                        workspace.display()
                    ));
                }
                let db = ai_personas::neural::store::open_inspection(&workspace)
                    .map_err(|e| e.to_string())?;
                let workcell_view =
                    ai_personas::neural::workcell::list_tasks_and_consultations(&db, None)
                        .map_err(|e| e.to_string())?;
                let proposals =
                    ai_personas::neural::homeostasis::list_proposals(&db, None)?;
                let out = serde_json::json!({
                    "workspace": workspace,
                    "workcell": workcell_view,
                    "evolution_proposals": proposals,
                });
                if json {
                    emit(&out)?;
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
                    );
                }
            }
            FabricCommand::IngestEnvelope {
                workspace,
                lease_token,
                envelope_json,
            } => {
                if !workspace.join("neural.sqlite").is_file() {
                    return Err(format!(
                        "Workspace {} is not initialized (missing neural.sqlite)",
                        workspace.display()
                    ));
                }
                let lease_token = resolve_lease_token(lease_token)?;
                let mut store = ai_personas::neural::store::Store::open(&workspace)
                    .map_err(|e| e.to_string())?;
                let receipt = ai_personas::neural::web_handoff::ingest_inbound_envelope(
                    &mut store,
                    &envelope_json,
                    &lease_token,
                )
                .map_err(|e| e.to_string())?;
                if json {
                    emit(&receipt)?;
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?
                    );
                }
            }
        }
        return Ok(());
    }
    if let Command::Colab { json, command } = cli.command {
        use ai_personas::{
            colab_cli::{
                self,
                accelerators::{
                    merge_colab_presets, preset_from_hf_safetensors, rank_models_for_colab,
                    ColabAccelerator, ColabServingEngine,
                },
                cli_bridge,
                runtime::{
                    default_endpoint_base, ensure_colab_running, load_live_colab_state,
                    probe_colab_server, stop_colab_session_detailed, ColabProgress,
                    ColabStartRequest,
                },
            },
            local_llm,
        };
        match command {
            ColabCommand::Auth {
                auth_mode,
                colab_bin,
            } => {
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let bin_override = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let (auth, bin_path, ssh_available) = tokio::task::spawn_blocking(move || {
                    let auth = colab_cli::probe_auth_fresh(bin_override.as_deref(), auth_mode);
                    let bin_path = colab_cli::find_colab_binary(bin_override.as_deref());
                    let ssh_available = cli_bridge::has_openssh_client();
                    (auth, bin_path, ssh_available)
                })
                .await
                .map_err(|e| format!("colab auth probe failed: {e}"))?;
                if json {
                    return emit(&serde_json::json!({
                        "auth": auth,
                        "signed_in": auth.is_signed_in(),
                        "email": auth.email(),
                        "summary": auth.summary(),
                        "auth_mode": auth_mode,
                        "colab_binary": bin_path,
                        "openssh_available": ssh_available,
                    }));
                }
                println!(
                    "{}",
                    format_colab_auth_human(&auth, bin_path.as_deref(), ssh_available)
                );
                return Ok(());
            }
            ColabCommand::Login {
                auth_mode,
                colab_bin,
            } => {
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let bin_override = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let (status, bin_path, ssh_available) = tokio::task::spawn_blocking(move || {
                    let status = if json {
                        cli_bridge::login_interactive_to_stderr(bin_override.as_deref(), auth_mode)
                    } else {
                        cli_bridge::login_interactive(bin_override.as_deref(), auth_mode)
                    };
                    let bin_path = cli_bridge::find_colab_binary(bin_override.as_deref());
                    let ssh_available = cli_bridge::has_openssh_client();
                    (status, bin_path, ssh_available)
                })
                .await
                .map_err(|e| format!("colab login task failed: {e}"))?;
                let status = status.map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({
                        "auth": status,
                        "signed_in": status.is_signed_in(),
                        "email": status.email(),
                        "summary": status.summary(),
                        "auth_mode": auth_mode,
                        "colab_binary": bin_path,
                        "openssh_available": ssh_available,
                    }));
                }
                println!(
                    "{}",
                    format_colab_auth_human(&status, bin_path.as_deref(), ssh_available)
                );
                return Ok(());
            }
            ColabCommand::Logout {
                auth_mode,
                colab_bin,
            } => {
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let bin_override = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let active_state = colab_cli::load_colab_state();
                tokio::task::spawn_blocking(move || cli_bridge::logout(bin_override.as_deref()))
                    .await
                    .map_err(|e| format!("colab logout failed: {e}"))?
                    .map_err(|e| e.to_string())?;
                let mut warnings = Vec::new();
                if let Some(ref st) = active_state {
                    warnings.push(format!(
                        "Active Colab session '{}' ({} at {}) may still be running and consuming Compute Units. Run `ai-personas colab stop` to terminate it.",
                        st.colab_session_name,
                        st.accelerator.display_label(st.high_mem),
                        st.endpoint_base,
                    ));
                }
                if auth_mode == colab_cli::ColabAuthMode::Adc {
                    warnings.push(
                        "ADC credentials are managed by gcloud; run `gcloud auth application-default revoke` to revoke ADC tokens."
                            .to_owned(),
                    );
                }
                if json {
                    return emit(&serde_json::json!({
                        "signed_out": true,
                        "auth_mode": auth_mode,
                        "active_session": active_state,
                        "warnings": warnings,
                    }));
                }
                println!("Signed out of Google Colab and cleared cached credentials.");
                for warning in &warnings {
                    eprintln!("Warning: {warning}");
                }
                return Ok(());
            }
            ColabCommand::InstallCli => {
                let (installed, cli_version, ssh_available) =
                    tokio::task::spawn_blocking(|| {
                        let installed = cli_bridge::install_colab_cli_via_uv();
                        let version = installed
                            .as_ref()
                            .ok()
                            .and_then(|p| cli_bridge::probe_cli_version(p));
                        let ssh_available = cli_bridge::has_openssh_client();
                        (installed, version, ssh_available)
                    })
                    .await
                    .map_err(|e| format!("colab install task failed: {e}"))?;
                let installed_path = installed.map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({
                        "installed": true,
                        "colab_binary": installed_path,
                        "cli_version": cli_version,
                        "openssh_available": ssh_available,
                    }));
                }
                println!("Google Colab CLI Installed");
                println!("  Binary:    {}", installed_path.display());
                println!(
                    "  Version:   {}",
                    cli_version.as_deref().unwrap_or("unknown")
                );
                println!(
                    "  OpenSSH:   {}",
                    if ssh_available {
                        "available (SSH tunnel supported)"
                    } else {
                        "not found (will use kernel HTTP proxy)"
                    }
                );
                println!("  Next step: ai-personas colab login");
                return Ok(());
            }
            ColabCommand::Usage {
                auth_mode,
                colab_bin,
            } => {
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let bin_override = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let (auth_email, usage_res) = tokio::task::spawn_blocking(move || {
                    let email = cli_bridge::probe_auth(bin_override.as_deref(), auth_mode)
                        .email()
                        .map(ToOwned::to_owned);
                    let usage = cli_bridge::probe_usage(bin_override.as_deref(), auth_mode);
                    (email, usage)
                })
                .await
                .map_err(|e| format!("colab usage probe failed: {e}"))?;
                let usage = usage_res.map_err(|e| e.to_string())?;
                let burn_rate = (usage.consumption_rate_hourly > 0.0)
                    .then_some(usage.consumption_rate_hourly);
                let account_handle = auth_email.as_deref().unwrap_or("default");
                let _ = ai_personas::fabric::sync_colab_cu_to_fabric_registry(
                    account_handle,
                    usage.balance_compute_units,
                    burn_rate,
                    true,
                );
                let estimated_hours_remaining = if usage.consumption_rate_hourly > 0.0 {
                    Some(usage.balance_compute_units / usage.consumption_rate_hourly)
                } else {
                    None
                };
                if json {
                    return emit(&serde_json::json!({
                        "auth_mode": auth_mode,
                        "usage": usage,
                        "estimated_hours_remaining": estimated_hours_remaining,
                    }));
                }
                println!("{}", format_colab_usage_human(&usage));
                return Ok(());
            }
            ColabCommand::Hardware { gpu, tpu, high_mem } => {
                let selected = parse_colab_accelerator(gpu.as_deref(), tpu.as_deref())?;
                let effective_high_mem = high_mem && selected.supports_high_mem();
                let mut warnings = Vec::new();
                if high_mem && !selected.supports_high_mem() {
                    let msg = format!(
                        "--high-mem is only supported on CPU, T4, and A100; showing standard {}.",
                        selected.colab_name()
                    );
                    if !json {
                        eprintln!("Note: {msg}");
                    }
                    warnings.push(msg);
                }
                let hw = selected.synthetic_hardware_profile(effective_high_mem);
                let ranked = rank_models_for_colab(selected, effective_high_mem, &[]);
                let suggested = ranked.iter().find(|m| m.is_suggested_best).cloned();
                let tpu_preset = if selected.is_tpu() {
                    colab_cli::default_preset_for_accelerator(
                        selected,
                        effective_high_mem,
                        colab_cli::ColabServingEngine::VllmTpu,
                    )
                } else if selected.is_gpu() {
                    colab_cli::default_preset_for_accelerator(
                        selected,
                        effective_high_mem,
                        colab_cli::ColabServingEngine::Vllm,
                    )
                } else {
                    None
                };
                let (bin_path, cli_version, ssh_available) = tokio::task::spawn_blocking(|| {
                    let bin_path = cli_bridge::find_colab_binary(None);
                    let cli_version = bin_path
                        .as_deref()
                        .and_then(cli_bridge::probe_cli_version);
                    let ssh_available = cli_bridge::has_openssh_client();
                    (bin_path, cli_version, ssh_available)
                })
                .await
                .map_err(|e| format!("colab environment check failed: {e}"))?;
                if json {
                    let mut catalog_entries = Vec::new();
                    for accel in ColabAccelerator::ALL {
                        let variants: &[bool] = if accel.supports_high_mem() {
                            &[false, true]
                        } else {
                            &[false]
                        };
                        for &hm in variants {
                            catalog_entries.push(serde_json::json!({
                                "accelerator": accel,
                                "colab_name": accel.colab_name(),
                                "variant": accel.variant_str(),
                                "high_mem": hm,
                                "supports_high_mem": accel.supports_high_mem(),
                                "display_label": accel.display_label(hm),
                                "short_label": accel.short_label(hm),
                                "accelerator_memory_gb": accel.accelerator_memory_gb(hm),
                                "system_ram_gb": accel.system_ram_gb(hm),
                                "ref_cu_per_hour": accel.ref_cu_per_hour(hm),
                                "capability_tier": accel.capability_tier(hm),
                                "cli_flags": colab_cli_flags_label(accel, hm),
                            }));
                        }
                    }
                    return emit(&serde_json::json!({
                        "requested_high_mem": high_mem,
                        "warnings": warnings,
                        "selected": {
                            "accelerator": selected,
                            "colab_name": selected.colab_name(),
                            "variant": selected.variant_str(),
                            "requested_high_mem": high_mem,
                            "high_mem": effective_high_mem,
                            "supports_high_mem": selected.supports_high_mem(),
                            "display_label": selected.display_label(effective_high_mem),
                            "short_label": selected.short_label(effective_high_mem),
                            "accelerator_memory_gb": selected.accelerator_memory_gb(effective_high_mem),
                            "system_ram_gb": selected.system_ram_gb(effective_high_mem),
                            "ref_cu_per_hour": selected.ref_cu_per_hour(effective_high_mem),
                            "capability_tier": selected.capability_tier(effective_high_mem),
                            "synthetic_profile": hw,
                            "suggested_best": suggested,
                            "suggested_tpu_vllm": tpu_preset,
                        },
                        "accelerators": catalog_entries,
                        "colab_binary": bin_path,
                        "cli_version": cli_version,
                        "openssh_available": ssh_available,
                    }));
                }
                println!(
                    "{}",
                    format_colab_hardware_human(
                        selected,
                        effective_high_mem,
                        &hw,
                        suggested.as_ref(),
                        tpu_preset.as_ref(),
                        bin_path.as_deref(),
                        cli_version.as_deref(),
                        ssh_available,
                    )
                );
                return Ok(());
            }
            ColabCommand::Models {
                gpu,
                tpu,
                high_mem,
                engine,
                search,
                repo,
                trending,
                runnable_only,
            } => {
                let accel = parse_colab_accelerator(gpu.as_deref(), tpu.as_deref())?;
                let effective_high_mem = high_mem && accel.supports_high_mem();
                let mut warnings = Vec::new();
                if high_mem && !accel.supports_high_mem() {
                    let msg = format!(
                        "--high-mem is only supported on CPU, T4, and A100; showing standard {}.",
                        accel.colab_name()
                    );
                    if !json {
                        eprintln!("Note: {msg}");
                    }
                    warnings.push(msg);
                }
                let engine = parse_colab_engine(engine.as_deref())?;
                if !engine.supports_accelerator(accel) {
                    return Err(format!(
                        "Serving engine '{}' does not support Google Colab {}.",
                        engine.label(),
                        accel.display_label(effective_high_mem)
                    ));
                }
                let search_trimmed = search
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let repo_trimmed = repo
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let want_ollama = engine == ColabServingEngine::Ollama;
                let want_gguf = !engine.is_vllm_or_sglang() && !want_ollama;
                let want_safetensors_catalog =
                    engine == ColabServingEngine::Auto || engine.is_vllm_or_sglang();
                let want_safetensors_live = !accel.is_cpu() && want_safetensors_catalog;

                let (extra_gguf, extra_presets) = if want_ollama {
                    (Vec::new(), Vec::new())
                } else if let Some(r) = repo_trimmed {
                    let (gguf_res, st_res) = tokio::join!(
                        async {
                            if want_gguf {
                                Some(local_llm::inspect_huggingface_repo(r).await)
                            } else {
                                None
                            }
                        },
                        async {
                            if want_safetensors_live {
                                Some(local_llm::inspect_huggingface_safetensors_repo(r).await)
                            } else {
                                None
                            }
                        },
                    );
                    let gguf_vec = match &gguf_res {
                        Some(Ok(v)) => v.clone(),
                        _ => Vec::new(),
                    };
                    let st_vec = match &st_res {
                        Some(Ok(spec)) => vec![preset_from_hf_safetensors(spec)],
                        _ => Vec::new(),
                    };
                    if gguf_vec.is_empty() && st_vec.is_empty() {
                        let err_msg = if engine.is_vllm_or_sglang() || accel.is_tpu() {
                            match (st_res, gguf_res) {
                                (Some(Err(e)), _) => e,
                                (_, Some(Err(e))) => e,
                                _ => format!(
                                    "No GGUF or safetensors models found in Hugging Face repo '{r}'."
                                ),
                            }
                        } else {
                            match (gguf_res, st_res) {
                                (Some(Err(e)), _) => e,
                                (_, Some(Err(e))) => e,
                                _ => format!(
                                    "No GGUF or safetensors models found in Hugging Face repo '{r}'."
                                ),
                            }
                        };
                        return Err(err_msg);
                    }
                    (gguf_vec, st_vec)
                } else if let Some(q) = search_trimmed {
                    let (gguf_res, st_res) = tokio::join!(
                        async {
                            if want_gguf {
                                Some(local_llm::search_huggingface_gguf(q, 8).await)
                            } else {
                                None
                            }
                        },
                        async {
                            if want_safetensors_live {
                                Some(local_llm::search_huggingface_safetensors(q, 12).await)
                            } else {
                                None
                            }
                        },
                    );
                    match (gguf_res, st_res) {
                        (Some(Ok(g)), Some(Ok(s))) => {
                            (g, s.iter().map(preset_from_hf_safetensors).collect())
                        }
                        (Some(Ok(g)), _) => (g, Vec::new()),
                        (_, Some(Ok(s))) => {
                            (Vec::new(), s.iter().map(preset_from_hf_safetensors).collect())
                        }
                        (Some(Err(e)), _) | (_, Some(Err(e))) => {
                            return Err(e);
                        }
                        (None, None) => (Vec::new(), Vec::new()),
                    }
                } else if trending {
                    let (gguf_res, st_res) = tokio::join!(
                        async {
                            if want_gguf {
                                Some(local_llm::discover_trending_huggingface_gguf(12).await)
                            } else {
                                None
                            }
                        },
                        async {
                            if want_safetensors_live {
                                Some(
                                    local_llm::discover_trending_huggingface_safetensors(18).await,
                                )
                            } else {
                                None
                            }
                        },
                    );
                    match (gguf_res, st_res) {
                        (Some(Ok(g)), Some(Ok(s))) => {
                            (g, s.iter().map(preset_from_hf_safetensors).collect())
                        }
                        (Some(Ok(g)), _) => (g, Vec::new()),
                        (_, Some(Ok(s))) => {
                            (Vec::new(), s.iter().map(preset_from_hf_safetensors).collect())
                        }
                        (Some(Err(e)), _) | (_, Some(Err(e))) => {
                            return Err(e);
                        }
                        (None, None) => (Vec::new(), Vec::new()),
                    }
                } else {
                    (Vec::new(), Vec::new())
                };

                let live = load_live_colab_state();
                let mut ranked = if want_gguf {
                    let mut list = rank_models_for_colab(accel, effective_high_mem, &extra_gguf);
                    if let Some(r) = repo_trimmed {
                        let (repo_part, _) = local_llm::catalog::parse_hf_selector_quant(r);
                        list.retain(|m| m.spec.hf_repo.eq_ignore_ascii_case(repo_part));
                    }
                    if let Some(st) = live.as_ref().filter(|st| {
                        st.status == "running"
                            && st.accelerator == accel
                            && st.high_mem == effective_high_mem
                    }) {
                        for m in &mut list {
                            if m.spec.model_id.eq_ignore_ascii_case(&st.model_id) {
                                m.running = true;
                            }
                        }
                    }
                    list
                } else {
                    Vec::new()
                };
                let (suggested, fastest, highest_quality) = local_llm_pick_callouts(&ranked);
                if runnable_only {
                    ranked.retain(|m| m.estimate.fit.runnable());
                }
                let presets = if want_safetensors_catalog {
                    let discovered_repos: std::collections::BTreeSet<String> = extra_presets
                        .iter()
                        .map(|p| p.hf_repo.to_ascii_lowercase())
                        .collect();
                    let mut list = merge_colab_presets(&extra_presets);
                    if let Some(r) = repo_trimmed {
                        let (repo_part, _) = local_llm::catalog::parse_hf_selector_quant(r);
                        list.retain(|p| {
                            p.hf_repo.eq_ignore_ascii_case(repo_part)
                                || p.model_id.eq_ignore_ascii_case(repo_part)
                        });
                    } else if let Some(q) = search_trimmed {
                        let q_tokens: Vec<String> = q
                            .split_whitespace()
                            .map(str::to_ascii_lowercase)
                            .collect();
                        list.retain(|p| {
                            discovered_repos.contains(&p.hf_repo.to_ascii_lowercase()) || {
                                let hay = format!(
                                    "{} {} {} {} {}",
                                    p.model_id, p.display_name, p.hf_repo, p.quant, p.notes
                                )
                                .to_ascii_lowercase();
                                q_tokens.iter().all(|tok| hay.contains(tok))
                            }
                        });
                    }
                    if runnable_only {
                        list.retain(|p| colab_preset_fits(p, accel, effective_high_mem));
                    }
                    list
                } else {
                    Vec::new()
                };
                let ollama_models = if want_ollama {
                    curated_colab_ollama_models(
                        accel,
                        effective_high_mem,
                        live.as_ref(),
                        search_trimmed.or(repo_trimmed),
                        runnable_only,
                    )
                } else {
                    Vec::new()
                };
                if json {
                    return emit(&serde_json::json!({
                        "accelerator": accel,
                        "colab_name": accel.colab_name(),
                        "variant": accel.variant_str(),
                        "requested_high_mem": high_mem,
                        "high_mem": effective_high_mem,
                        "warnings": warnings,
                        "engine": engine,
                        "display_label": accel.display_label(effective_high_mem),
                        "accelerator_memory_gb": accel.accelerator_memory_gb(effective_high_mem),
                        "system_ram_gb": accel.system_ram_gb(effective_high_mem),
                        "ref_cu_per_hour": accel.ref_cu_per_hour(effective_high_mem),
                        "runnable_only": runnable_only,
                        "active_bridge": live,
                        "suggested_best": suggested,
                        "fastest": fastest,
                        "highest_quality": highest_quality,
                        "models": ranked,
                        "tpu_vllm_models": presets,
                        "ollama_models": ollama_models,
                        "ollama_guidance": want_ollama.then_some(COLAB_OLLAMA_GUIDANCE),
                    }));
                }
                println!(
                    "{}",
                    format_colab_models_human(
                        accel,
                        effective_high_mem,
                        engine,
                        live.as_ref(),
                        suggested.as_ref(),
                        fastest.as_ref(),
                        highest_quality.as_ref(),
                        &ranked,
                        &presets,
                        &ollama_models,
                    )
                );
                return Ok(());
            }
            ColabCommand::Sessions {
                auth_mode,
                colab_bin,
            } => {
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let bin_override = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let config_path = colab_cli::sessions_config_path();
                let cfg_clone = config_path.clone();
                let sessions = tokio::task::spawn_blocking(move || {
                    cli_bridge::list_sessions(
                        bin_override.as_deref(),
                        auth_mode,
                        cfg_clone.as_deref(),
                    )
                })
                .await
                .map_err(|e| format!("colab sessions list failed: {e}"))?
                .map_err(|e| e.to_string())?;
                let live = load_live_colab_state();
                if json {
                    return emit(&serde_json::json!({
                        "auth_mode": auth_mode,
                        "sessions_config_path": config_path,
                        "sessions": sessions,
                        "active_bridge": live,
                    }));
                }
                println!("{}", format_colab_sessions_human(&sessions, live.as_ref()));
                return Ok(());
            }
            ColabCommand::Start {
                model,
                gpu,
                tpu,
                high_mem,
                engine,
                auth_mode,
                session,
                colab_bin,
                hf_repo,
                hf_file,
                port,
                allow_low_tier_fallback,
            } => {
                let accel = parse_colab_accelerator(gpu.as_deref(), tpu.as_deref())?;
                let effective_high_mem = high_mem && accel.supports_high_mem();
                let mut warnings = Vec::new();
                if high_mem && !accel.supports_high_mem() {
                    let msg = format!(
                        "--high-mem is not applicable to {}; using standard shape.",
                        accel.colab_name()
                    );
                    if !json {
                        eprintln!("Note: {msg}");
                    }
                    warnings.push(msg);
                }
                let engine = parse_colab_engine(engine.as_deref())?;
                if !engine.supports_accelerator(accel) {
                    return Err(format!(
                        "Serving engine '{}' does not support Google Colab {}.",
                        engine.label(),
                        accel.display_label(effective_high_mem)
                    ));
                }
                let auth_mode = parse_colab_auth_mode(auth_mode.as_deref())?;
                let session_name = session
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(colab_cli::DEFAULT_COLAB_SESSION_NAME)
                    .to_owned();
                cli_bridge::validate_session_name(&session_name)
                    .map_err(|e| e.to_string())?;
                let colab_binary = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let (resolved_model_id, resolved_hf_repo, resolved_hf_file) =
                    resolve_colab_start_model(
                        accel,
                        effective_high_mem,
                        engine,
                        model.as_deref(),
                        hf_repo.as_deref(),
                        hf_file.as_deref(),
                    )
                    .await?;
                if let Some(sig) = ai_personas::process_control::signal() {
                    return Err(format!("Cancelled starting Google Colab ({sig})."));
                }
                let req = ColabStartRequest {
                    model_id: resolved_model_id,
                    hf_repo: resolved_hf_repo,
                    hf_file: resolved_hf_file,
                    accelerator: accel,
                    high_mem: effective_high_mem,
                    engine,
                    auth_mode,
                    session_name,
                    colab_binary,
                    port,
                    auto_stop_on_exit: false,
                    allow_low_tier_fallback,
                    allow_fallback_model_reselect: true,
                };
                let (cancel, cancel_guard) = LocalLlmSignalCancelGuard::spawn();
                let state = ensure_colab_running(
                    &req,
                    move |p: ColabProgress| {
                        if json {
                            let pct_2dp = p.pct.map(|v| ((v as f64) * 100.0).round() / 100.0);
                            eprintln!(
                                "{}",
                                serde_json::json!({
                                    "event": "colab_progress",
                                    "stage": p.stage,
                                    "message": p.message,
                                    "pct": pct_2dp,
                                    "detail": p.detail,
                                })
                            );
                        } else if let Some(pct) = p.pct {
                            let display_pct = if pct <= 1.0 { pct * 100.0 } else { pct };
                            if let Some(detail) = p.detail.as_deref().filter(|s| !s.is_empty()) {
                                eprintln!(
                                    "[{}] {} ({:.0}%) — {}",
                                    p.stage, p.message, display_pct, detail
                                );
                            } else {
                                eprintln!("[{}] {} ({:.0}%)", p.stage, p.message, display_pct);
                            }
                        } else if let Some(detail) = p.detail.as_deref().filter(|s| !s.is_empty())
                        {
                            eprintln!("[{}] {} — {}", p.stage, p.message, detail);
                        } else {
                            eprintln!("[{}] {}", p.stage, p.message);
                        }
                    },
                    cancel,
                )
                .await;
                cancel_guard.finish().await;
                let state = state.map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({
                        "status": "running",
                        "requested_high_mem": high_mem,
                        "high_mem": effective_high_mem,
                        "warnings": warnings,
                        "server": state,
                    }));
                }
                println!("{}", format_colab_start_ready_human(&state));
                return Ok(());
            }
            ColabCommand::Status {
                port,
                endpoint,
                auth_mode,
                colab_bin,
            } => {
                let explicit_auth_mode = match auth_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(parse_colab_auth_mode(Some(raw))?),
                    None => None,
                };
                let explicit_bin = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let endpoint = match endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(ep) => colab_cli::normalize_colab_endpoint_base(ep)
                        .map_err(|e| e.to_string())?,
                    None => default_endpoint_base(port),
                };
                let status = probe_colab_server(&endpoint).await;
                let effective_auth_mode = explicit_auth_mode
                    .or_else(|| status.managed_state.as_ref().map(|st| st.auth_mode))
                    .unwrap_or(colab_cli::ColabAuthMode::OAuth2);
                let effective_bin = explicit_bin.or_else(|| {
                    status
                        .managed_state
                        .as_ref()
                        .map(|st| st.colab_binary.trim())
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });
                let (auth, cu_usage) = tokio::task::spawn_blocking(move || {
                    let bin_path = colab_cli::find_colab_binary(effective_bin.as_deref());
                    let bin_arg = bin_path
                        .as_deref()
                        .and_then(|p| p.to_str())
                        .or(effective_bin.as_deref());
                    let auth = colab_cli::probe_auth(bin_arg, effective_auth_mode);
                    let usage = if auth.is_signed_in() {
                        colab_cli::cli_bridge::probe_usage(bin_arg, effective_auth_mode).ok()
                    } else {
                        None
                    };
                    (auth, usage)
                })
                .await
                .map_err(|e| format!("colab auth probe failed: {e}"))?;
                if let Some(ref usage) = cu_usage {
                    let account = auth.email().unwrap_or("default");
                    let burn_rate = (usage.consumption_rate_hourly > 0.0)
                        .then_some(usage.consumption_rate_hourly);
                    let _ = ai_personas::fabric::sync_colab_cu_to_fabric_registry(
                        account,
                        usage.balance_compute_units,
                        burn_rate,
                        true,
                    );
                }
                if json {
                    return emit(&serde_json::json!({
                        "endpoint": endpoint,
                        "server": status,
                        "auth": auth,
                        "usage": cu_usage,
                    }));
                }
                println!("{}", format_colab_status_human(&status, &auth));
                return Ok(());
            }
            ColabCommand::Stop { keep_vm } => {
                let stop_remote_vm = !keep_vm;
                let outcome = tokio::task::spawn_blocking(move || {
                    stop_colab_session_detailed(stop_remote_vm)
                })
                .await
                .map_err(|e| format!("colab stop task failed: {e}"))?
                .map_err(|e| e.to_string())?;
                if json {
                    return emit(&serde_json::json!({
                        "stopped": outcome.stopped,
                        "remote_vm_stopped": outcome.remote_vm_stopped,
                        "message": outcome.message,
                    }));
                }
                println!("{}", outcome.message);
                return Ok(());
            }
        }
    }
    if let Command::Neural { command, request_id } = cli.command {
        let root = cli.state_root.as_deref().ok_or_else(|| argument("--state-root"))?;
        let result = ai_personas::neural::cli::execute_with_request(
            root,
            cli.operator.as_deref().unwrap_or("user"),
            *command,
            request_id.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        return emit(&result);
    }
    match &cli.command {
        Command::Manifest => {
            let value = if let Some(root) = cli.state_root.as_deref() {
                if root.join("neural.sqlite").is_file() {
                    let resolved = ai_personas::platform::canonicalize(root)
                        .unwrap_or_else(|_| root.to_path_buf());
                    let db = ai_personas::neural::store::open_inspection(resolved.as_path())
                        .map_err(|e| e.to_string())?;
                    ai_personas::neural::manifest::build(Some(&db), Some(resolved.as_path()))
                        .map_err(|e| e.to_string())?
                } else {
                    let resolved = ai_personas::platform::canonicalize(root).ok();
                    ai_personas::neural::manifest::build(None, resolved.as_deref().or(Some(root)))
                        .map_err(|e| e.to_string())?
                }
            } else {
                ai_personas::neural::manifest::build(None, None)
                    .map_err(|e| e.to_string())?
            };
            emit(&value)
        }
        Command::Character { package, appraisal, compare } => {
            use ai_personas::persona_model::{Appraisal, FeatureContract, ModelPackage};
            let contract = FeatureContract::standard();
            let Some(package) = package else {
                let digest = contract.digest().map_err(|e| e.to_string())?;
                return emit(&serde_json::json!({"contract":contract, "digest":digest}));
            };
            let model = read_character_package(package)?;
            let appraisal: Appraisal = appraisal.as_deref()
                .map(read_json_file).transpose()?.unwrap_or_default();
            let inspect = |model: &ModelPackage| -> CliResult<_> {
                let evaluation = model.evaluate(&contract, &appraisal).map_err(|e| e.to_string())?;
                let numerical = model.numerical_digest(&contract).map_err(|e| e.to_string())?;
                let connections=model.appraisal_connections(&contract).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({"owner":model.persona, "package":evaluation.model,"appraisal_connections":connections,
                    "numerical":numerical, "evaluation":evaluation}))
            };
            let inspected = inspect(&model)?;
            if let Some(path) = compare {
                let other = read_character_package(path)?;
                if other.persona != model.persona {
                    return Err("Comparison requires the same persona owner".into());
                }
                let comparison = inspect(&other)?;
                let outputs = &inspected["evaluation"]["outputs"];
                let changed_outputs: Vec<_> = contract.outputs.iter().map(|axis| &axis.id)
                    .filter(|id| outputs[*id]["value"] != comparison["evaluation"]["outputs"][*id]["value"])
                    .collect();
                return emit(&serde_json::json!({"base":inspected, "comparison":comparison,
                    "numerical_change":inspected["numerical"] != comparison["numerical"],
                    "changed_outputs_on_this_appraisal":changed_outputs}));
            }
            emit(&inspected)
        }
        Command::LocalLlm { .. } | Command::Colab { .. } | Command::Fabric { .. } | Command::ForgeVerify { .. } | Command::CanaryVerify { .. } | Command::Neural { .. } => unreachable!(),
    }
}

fn format_outdated_extension_cli_note(
    status: Option<&ai_personas::neural::mcp_gateway::BrowserBridgeStatus>,
) -> Option<String> {
    let st = status?;
    if !st.is_extension_outdated() {
        return None;
    }
    let raw_ver = st
        .extension_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let ver = raw_ver
        .strip_prefix('v')
        .or_else(|| raw_ver.strip_prefix('V'))
        .unwrap_or(raw_ver);
    let expected = ai_personas::neural::mcp_gateway::EXPECTED_BROWSER_EXTENSION_VERSION;
    Some(format!(
        "Note: Chrome extension v{ver} is outdated (expected v{expected}) — reload unpacked AI-Personas Gemini ACP Bridge in chrome://extensions to clear stale MV3 Service Worker cache."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_personas::neural::mcp_gateway::{
        BrowserBridgeStatus, EXPECTED_BROWSER_EXTENSION_VERSION,
    };

    #[test]
    fn format_outdated_extension_cli_note_handles_none_disconnected_current_newer_and_outdated() {
        assert_eq!(format_outdated_extension_cli_note(None), None);

        let disconnected = BrowserBridgeStatus {
            connected: false,
            extension_version: Some("0.2.2".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert_eq!(format_outdated_extension_cli_note(Some(&disconnected)), None);

        let current = BrowserBridgeStatus {
            connected: true,
            extension_version: Some("0.2.5".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert_eq!(format_outdated_extension_cli_note(Some(&current)), None);

        let newer = BrowserBridgeStatus {
            connected: true,
            extension_version: Some("0.10.0".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert_eq!(format_outdated_extension_cli_note(Some(&newer)), None);

        let outdated = BrowserBridgeStatus {
            connected: true,
            extension_version: Some("0.2.2".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        let note = format_outdated_extension_cli_note(Some(&outdated))
            .expect("outdated connected extension must emit CLI note");
        assert_eq!(
            note,
            format!(
                "Note: Chrome extension v0.2.2 is outdated (expected v{EXPECTED_BROWSER_EXTENSION_VERSION}) — reload unpacked AI-Personas Gemini ACP Bridge in chrome://extensions to clear stale MV3 Service Worker cache."
            )
        );
    }

    #[test]
    fn cli_command_debug_assert() {
        use clap::CommandFactory;
        std::thread::Builder::new()
            .name("cli-debug-assert-test".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                Cli::command().debug_assert();
            })
            .expect("spawn cli debug_assert thread")
            .join()
            .expect("cli debug_assert succeeded");
    }

    #[test]
    fn cli_ingest_envelope_allows_omitting_lease_token_and_enforces_flag_conflicts() {
        // Run with an 8 MiB stack matching the main OS thread (Rust's default 2 MiB test
        // worker stack is tight for clap's unoptimized debug-mode derive of `Command`).
        std::thread::Builder::new()
            .name("cli-parse-test".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let parsed = Cli::try_parse_from([
                    "ai-personas",
                    "fabric",
                    "ingest-envelope",
                    "--workspace",
                    "/tmp/example-workspace",
                    "--envelope-json",
                    "{}",
                ])
                .expect("ingest-envelope should parse without --lease-token");
                match parsed.command {
                    Command::Fabric {
                        command:
                            FabricCommand::IngestEnvelope {
                                lease_token,
                                envelope_json,
                                ..
                            },
                        ..
                    } => {
                        assert_eq!(lease_token, None);
                        assert_eq!(envelope_json, "{}");
                    }
                    _ => panic!("unexpected parsed command"),
                }

                assert!(Cli::try_parse_from([
                    "ai-personas",
                    "local-llm",
                    "models",
                    "--search",
                    "qwen",
                    "--repo",
                    "owner/repo",
                ])
                .is_err());
            })
            .expect("spawn cli parse test thread")
            .join()
            .expect("cli parse test thread succeeded");
    }

    #[test]
    fn resolve_lease_token_from_prefers_cli_and_falls_back_to_env() {
        assert_eq!(
            resolve_lease_token_from(
                Some("  ap_lease_cli_123456  ".into()),
                Some("ap_lease_env_999999".into())
            )
            .expect("cli token"),
            "ap_lease_cli_123456"
        );
        assert_eq!(
            resolve_lease_token_from(None, Some("  ap_lease_env_999999  ".into()))
                .expect("env fallback"),
            "ap_lease_env_999999"
        );
        assert!(resolve_lease_token_from(None, None).is_err());
        assert!(resolve_lease_token_from(Some("   ".into()), None).is_err());
    }

    #[test]
    fn read_character_package_supports_vault_entries_and_rejects_future_schemas() {
        use ai_personas::neural::vault::{VaultEntry, VAULT_ENTRY_SCHEMA};
        use ai_personas::persona_model::{FeatureContract, ModelPackage, Parameter, Tensor};

        let dir = tempfile::tempdir().expect("tempdir");
        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: "ada".to_owned(),
            contract: contract.digest().expect("contract digest"),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.4,
            }],
            intent: "vault test package".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let raw_path = dir.path().join("raw.json");
        std::fs::write(
            &raw_path,
            serde_json::to_vec_pretty(&pkg).expect("serialize raw pkg"),
        )
        .expect("write raw");
        assert_eq!(read_character_package(&raw_path).expect("read raw"), pkg);

        let seed = "Architect focused on deterministic invariants.".to_owned();
        let entry = VaultEntry {
            schema: VAULT_ENTRY_SCHEMA.to_owned(),
            persona_id: "ada".to_owned(),
            label: "Ada".to_owned(),
            seed_sha256: ai_personas::store::sha256_bytes(seed.as_bytes()),
            seed,
            seed_author: "operator".to_owned(),
            epoch: 2,
            workspace_epoch: 2,
            wrapper_digest: pkg.digest().expect("wrapper digest"),
            numerical_digest: pkg.numerical_digest(&contract).expect("numerical digest"),
            ancestor_numerical_digests: Vec::new(),
            package: pkg.clone(),
            updated_unix: 1_700_000_000,
            source_workspace: "/tmp/ws".to_owned(),
            last_transition: "activation".to_owned(),
            last_reason: Some("calibrated".to_owned()),
        };
        let vault_path = dir.path().join("ada.json");
        std::fs::write(
            &vault_path,
            serde_json::to_vec_pretty(&entry).expect("serialize vault"),
        )
        .expect("write vault");
        assert_eq!(
            read_character_package(&vault_path).expect("read vault"),
            pkg
        );

        let future_path = dir.path().join("future.json");
        std::fs::write(
            &future_path,
            br#"{"schema":"ai-personas-vault-entry/v2","persona_id":"ada"}"#,
        )
        .expect("write future");
        let err = read_character_package(&future_path)
            .expect_err("future vault entry schema must be rejected");
        assert!(
            err.contains("Unsupported vault entry schema"),
            "unexpected error: {err}"
        );
    }
}
