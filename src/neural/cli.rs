use super::{
    context, failure, id, input_files::InputFiles, now, operations,
    protocol::*,
    runner::{self, AuthRoute, Config},
    store::{self, Store},
    Result,
};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

fn workspace_command_paused(store: &Store) -> bool {
    crate::process_control::signal().is_some()
        || super::controls::current(&store.db, "global")
            .map(|state| state.is_some_and(|control| control["state"] != "running"))
            .unwrap_or(true)
}

#[derive(Subcommand, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ZipInspection {
    /// Find the chosen member’s uncompressed bytes at any original path in the other ZIP.
    Locate {
        #[arg(value_enum)]
        side: super::issued_zip::Side,
        /// Full original member path in that archive, case-sensitive.
        path: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 12)]
        page_size: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedOriginArg {
    Fresh,
    ImportedProse,
    ImportedCompass,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// Create an isolated runtime and attributed general-purpose identities; no inference.
    Init {
        #[arg(long)]
        seeds: PathBuf,
        #[arg(long)]
        working_directory: PathBuf,
        #[arg(long, conflicts_with_all = ["codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        provider_config: Option<PathBuf>,
        /// Private plain-text OpenAI key file or a saved Studio provider-credentials.json.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        platform_key_file: Option<PathBuf>,
        /// Private plain-text OpenRouter key file or a saved Studio provider-credentials.json.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        openrouter_key_file: Option<PathBuf>,
        /// Private plain-text Anthropic key file or a saved Studio provider-credentials.json.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        anthropic_key_file: Option<PathBuf>,
        /// Private plain-text Google Gemini key file or a saved Studio provider-credentials.json.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        gemini_key_file: Option<PathBuf>,
        /// Remote OpenAI-compatible inference endpoint base URL (https:// or loopback ssh -L tunnel).
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","local_llm","colab","acp","acp_agent"])]
        remote_endpoint: Option<String>,
        /// Optional private plain-text API key file for `--remote-endpoint`.
        #[arg(long, requires = "remote_endpoint", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","local_llm","colab","acp","acp_agent"])]
        remote_key_file: Option<PathBuf>,
        /// Use a local Hugging Face / llama.cpp OpenAI-compatible LLM server on loopback.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","colab","acp","acp_agent"])]
        local_llm: bool,
        /// Loopback endpoint base URL for Local LLM (defaults to http://127.0.0.1:18080/v1).
        #[arg(long, requires = "local_llm", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","colab","acp","acp_agent"])]
        local_llm_endpoint: Option<String>,
        /// Hugging Face GGUF repository ID for automatic pull & managed llama-server launch.
        #[arg(long, requires_all = ["local_llm", "local_llm_hf_file"], conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","colab","acp","acp_agent"])]
        local_llm_hf_repo: Option<String>,
        /// Exact `.gguf` file path inside `--local-llm-hf-repo`.
        #[arg(long, requires_all = ["local_llm", "local_llm_hf_repo"], conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","colab","acp","acp_agent"])]
        local_llm_hf_file: Option<String>,
        /// Automatically install llama-server (GPU or CPU), pull the chosen/best HF model, and start it during init.
        #[arg(long, requires = "local_llm", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","colab","acp","acp_agent"])]
        local_llm_auto_setup: bool,
        /// Use a Google Colab CLI GPU/TPU/CPU LLM server bridged onto loopback.
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab: bool,
        /// Loopback endpoint base URL for Google Colab CLI bridge (defaults to http://127.0.0.1:18081/v1).
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_endpoint: Option<String>,
        /// Target Google Colab GPU accelerator (t4, l4, g4, a100, h100, or cpu).
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab_tpu","acp","acp_agent"])]
        colab_gpu: Option<String>,
        /// Target Google Colab TPU accelerator (v5e1, v6e1).
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_tpu: Option<String>,
        /// Request high-memory Google Colab VM variant where supported (cpu, t4, a100).
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_high_mem: bool,
        /// Remote Google Colab serving engine: auto (default), llama_server, vllm, sglang, vllm_tpu, sglang_jax, or ollama.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_engine: Option<String>,
        /// Google Colab CLI authentication mode: oauth2 (default) or adc.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_auth: Option<String>,
        /// Named Google Colab CLI session (default: ai-personas).
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_session: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_bin: Option<String>,
        /// Optional Hugging Face repository ID (`owner/repo`) for Colab remote launch.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_hf_repo: Option<String>,
        /// Optional exact `.gguf` file path inside `--colab-hf-repo`.
        #[arg(long, requires_all = ["colab", "colab_hf_repo"], conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_hf_file: Option<String>,
        /// Automatically provision the Colab VM, start the remote LLM server, and open the bridge during init.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_auto_setup: bool,
        /// Keep the Google Colab VM running when this app exits instead of auto-stopping it.
        #[arg(long, requires = "colab", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"])]
        colab_no_auto_stop: bool,
        /// Disable silent fallback from high-end Colab GPUs/TPUs to T4 or CPU when capacity is unavailable (default: true; pass `--colab-strict-accelerator=false` to allow fallback).
        #[arg(
            long,
            value_name = "BOOL",
            action = clap::ArgAction::Set,
            num_args = 0..=1,
            default_value_t = true,
            default_missing_value = "true",
            requires = "colab",
            conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","acp","acp_agent"]
        )]
        colab_strict_accelerator: bool,
        /// Use an installed stdio ACP CLI agent harness (e.g. opencode, antigravity, gemini_cli, claude, codex).
        #[arg(long, conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab"])]
        acp: bool,
        /// Target stdio ACP CLI agent ID (auto, opencode, antigravity, gemini_cli, claude, codex).
        #[arg(long, value_name = "AGENT", conflicts_with_all = ["provider_config","codex_executable","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab"])]
        acp_agent: Option<String>,
        /// Codex account connection for authentication only.
        #[arg(long, conflicts_with_all = ["provider_config","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        codex_executable: Option<PathBuf>,
        #[arg(long, requires = "codex_executable", conflicts_with_all = ["provider_config","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        host_home: Option<PathBuf>,
        #[arg(long, requires = "codex_executable", conflicts_with_all = ["provider_config","platform_key_file","openrouter_key_file","anthropic_key_file","gemini_key_file","remote_endpoint","local_llm","colab","acp","acp_agent"])]
        codex_home: Option<PathBuf>,
        #[arg(long, conflicts_with = "provider_config")]
        model: Option<String>,
        #[arg(long, conflicts_with = "provider_config")]
        effort: Option<String>,
        /// Reuse saved character compass models from the Studio persona vault for matching fresh seeds.
        #[arg(long)]
        reuse_vault: bool,
        /// Enable multi-surface elastic pool routing across registered provider pools.
        #[arg(long)]
        elastic_pools: bool,
        /// Optional machine-wide multi-surface routing strategy persisted in fabric.sqlite after init (max_subscription_value|balanced_elastic|strict_zero_retention).
        #[arg(long, value_name = "STRATEGY")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        routing_strategy: Option<String>,
        /// Optional machine-wide browser budget preset persisted in fabric.sqlite after init (conservative|balanced_pro|power_ultra|auto).
        #[arg(long, value_name = "PRESET")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_budget_preset: Option<String>,
    },
    /// Record the exact need and explicit invitees. Personas choose whether to accept.
    Request {
        need: String,
        /// Start a new brief about this exact issued delivery revision.
        #[arg(long, value_name = "DELIVERY")]
        #[serde(skip_serializing_if = "Option::is_none")]
        from_edition: Option<String>,
        #[arg(long, required = true, value_delimiter = ',')]
        invite: Vec<String>,
        #[command(flatten)]
        #[serde(flatten, skip_serializing_if = "InputFiles::is_empty")]
        files: InputFiles,
    },
    /// Invite personas to an open social conversation without assigning work (Evening Tea).
    #[command(visible_alias = "tea")]
    Social {
        #[arg(long, default_value = "")]
        topic: String,
        #[arg(long, required = true, value_delimiter = ',')]
        invite: Vec<String>,
        #[command(flatten)]
        #[serde(flatten, skip_serializing_if = "InputFiles::is_empty")]
        files: InputFiles,
    },
    /// Create a fresh identity with an attributed seed and an existing inference configuration.
    AddPersona {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        label: String,
        #[arg(long)]
        seed: String,
        #[arg(long)]
        provider_from: String,
    },
    /// Seed a persona with an explicit origin (fresh, imported-prose, or imported-compass).
    Seed {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        label: String,
        #[arg(long, default_value = "")]
        seed: String,
        /// Attributed author of the seed or imported compass (defaults to --operator).
        #[arg(long)]
        seed_author: Option<String>,
        /// Persona origin: fresh (default), imported-prose, or imported-compass.
        #[arg(long, value_enum)]
        origin: Option<SeedOriginArg>,
        /// Optional provenance source label for imported-prose or imported-compass.
        #[arg(long)]
        origin_source: Option<String>,
        /// Path to an exported canonical ModelPackage JSON file (required for imported-compass).
        #[arg(long)]
        compass_package: Option<PathBuf>,
        /// Copy provider connection settings from an existing persona ID (defaults to first non-retired persona).
        #[arg(long)]
        provider_from: Option<String>,
        /// Optional provider JSON config file (mutually exclusive with --provider-from).
        #[arg(long, conflicts_with = "provider_from")]
        provider_config: Option<PathBuf>,
        /// Optional reasoning model override on the selected provider connection.
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning effort override on the selected provider connection.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Import a prose profile as a new persona (origin: ImportedProse; bio retires to origin archive at Epoch 1).
    ImportProse {
        #[arg(long)]
        id: Option<String>,
        /// Display name for the imported persona.
        #[arg(long)]
        name: String,
        /// Inline prose bio/profile text (mutually exclusive with --prose-file).
        #[arg(long, required_unless_present = "prose_file", conflicts_with = "prose_file")]
        prose: Option<String>,
        /// UTF-8 file containing the prose bio/profile (mutually exclusive with --prose).
        #[arg(long, required_unless_present = "prose", conflicts_with = "prose")]
        prose_file: Option<PathBuf>,
        /// Attributed author of the imported prose (defaults to --operator).
        #[arg(long)]
        seed_author: Option<String>,
        /// Provenance label describing where the prose came from (defaults to file path or "inline_prose").
        #[arg(long)]
        source: Option<String>,
        /// Copy provider connection settings from an existing persona ID (defaults to first non-retired persona).
        #[arg(long)]
        provider_from: Option<String>,
        /// Optional provider JSON config file (mutually exclusive with --provider-from).
        #[arg(long, conflicts_with = "provider_from")]
        provider_config: Option<PathBuf>,
        /// Optional reasoning model override on the selected provider connection.
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning effort override on the selected provider connection.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Import an exported ModelPackage JSON file as an active Epoch 1 persona (origin: ImportedCompass).
    ImportCompass {
        /// Optional target persona ID (defaults to the package's `persona` field).
        #[arg(long)]
        id: Option<String>,
        /// Display name for the imported persona (defaults to persona ID if omitted).
        #[arg(long)]
        name: Option<String>,
        /// Path to the exported canonical ModelPackage JSON file.
        #[arg(long)]
        package: PathBuf,
        /// Optional historical provenance summary stored in the retired seed archive field.
        #[arg(long)]
        seed: Option<String>,
        /// Attributed author/custodian of the imported compass (defaults to --operator).
        #[arg(long)]
        seed_author: Option<String>,
        /// Provenance label describing the source workspace or export path (defaults to package path).
        #[arg(long)]
        source: Option<String>,
        /// Copy provider connection settings from an existing persona ID (defaults to first non-retired persona).
        #[arg(long)]
        provider_from: Option<String>,
        /// Optional provider JSON config file (mutually exclusive with --provider-from).
        #[arg(long, conflicts_with = "provider_from")]
        provider_config: Option<PathBuf>,
        /// Optional reasoning model override on the selected provider connection.
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning effort override on the selected provider connection.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Explicitly reconcile a Lane C uncertain outbox effect or interrupted invocation with verbatim evidence.
    ReconcileUncertain {
        /// Exact interrupted invocation ID currently in state='uncertain'.
        #[arg(long, required_unless_present = "outbox", conflicts_with = "outbox")]
        invocation: Option<String>,
        /// Exact outbox effect ID currently in state='uncertain'.
        #[arg(long, required_unless_present = "invocation", conflicts_with = "invocation")]
        outbox: Option<String>,
        /// Verified Lane C outcome: confirmed_completed, confirmed_not_applied, confirmed_failed, or still_uncertain.
        #[arg(long)]
        outcome: String,
        /// Verbatim destination-check evidence or retained receipt supporting this reconciliation.
        #[arg(long)]
        evidence: String,
    },
    /// Invite another existing persona to an already open task or conversation.
    Invite {
        work: String,
        persona: String,
        reason: String,
    },
    /// Permanently retire a persona once all active participations, unfinished outcomes, and effects are settled.
    RetirePersona {
        persona: String,
        #[arg(long)]
        reason: String,
        /// Optional exact persona revision handle (persona:<id>@<rev>) inspected before retiring.
        #[arg(long)]
        expected: Option<String>,
    },
    /// Select a different reasoning model or effort on this persona's existing connection.
    Configure {
        persona: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// Optional exact persona revision inspected before editing.
        #[arg(long)]
        expected: Option<String>,
        reason: String,
    },
    /// Use an existing Codex ChatGPT login for future calls in this saved workspace.
    /// Keeps each persona's selected model and effort. Finish the current run first.
    ConnectCodex(AuthRoute),
    /// Use a private OpenAI API key file for future calls in this saved workspace.
    /// Keeps the personas' models and efforts. Finish the current run first.
    ConnectPlatform {
        /// Private text key or Studio provider-credentials.json, outside the shared project.
        #[arg(long)]
        platform_key_file: PathBuf,
    },
    /// Use a private OpenRouter API key file for future calls in this saved workspace.
    /// Keeps the personas' models and efforts. Finish the current run first.
    #[command(visible_alias = "connect-openrouter")]
    ConnectOpenRouter {
        /// Private text key or Studio provider-credentials.json, outside the shared project.
        #[arg(long)]
        openrouter_key_file: PathBuf,
    },
    /// Use a private Anthropic API key file for future calls in this saved workspace.
    /// Finish the current run first.
    #[command(name = "connect-anthropic")]
    ConnectAnthropic {
        /// Private text key or Studio provider-credentials.json, outside the shared project.
        #[arg(long)]
        anthropic_key_file: PathBuf,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
    },
    /// Use a private Google Gemini API key file for future calls in this saved workspace.
    /// Finish the current run first.
    #[command(name = "connect-gemini")]
    ConnectGemini {
        /// Private text key or Studio provider-credentials.json, outside the shared project.
        #[arg(long)]
        gemini_key_file: PathBuf,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
    },
    /// Connect this saved workspace to a remote OpenAI-compatible inference endpoint (https:// or loopback ssh -L tunnel).
    /// Finish the current run first.
    #[command(name = "connect-remote")]
    ConnectRemote {
        /// Remote endpoint base URL (https:// or loopback http:// via ssh -L).
        #[arg(long)]
        endpoint: String,
        /// Optional private API key file outside the shared working directory.
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
    },
    /// Connect this saved workspace to a local Hugging Face / llama.cpp LLM server on loopback.
    ConnectLocalLlm {
        /// Loopback endpoint base URL (defaults to http://127.0.0.1:18080/v1).
        #[arg(long)]
        endpoint: Option<String>,
        /// Local model ID (updates all personas to this model when provided).
        #[arg(long)]
        model: Option<String>,
        /// Optional Hugging Face repository ID for managed pull & auto-start.
        #[arg(long, requires = "hf_file")]
        hf_repo: Option<String>,
        /// Optional exact `.gguf` file within `--hf-repo`.
        #[arg(long, requires = "hf_repo")]
        hf_file: Option<String>,
        /// Automatically pull and start the selected (or best hardware-matched) local model first.
        #[arg(long)]
        auto_start: bool,
    },
    /// Connect this saved workspace to a Google Colab CLI GPU/TPU/CPU LLM server bridged on loopback.
    ConnectColab {
        /// Loopback endpoint base URL (defaults to http://127.0.0.1:18081/v1).
        #[arg(long)]
        endpoint: Option<String>,
        /// Model ID (updates all personas to this model when provided).
        #[arg(long)]
        model: Option<String>,
        /// Target Google Colab GPU accelerator (t4, l4, g4, a100, h100, or cpu).
        #[arg(long, conflicts_with = "tpu")]
        gpu: Option<String>,
        /// Target Google Colab TPU accelerator (v5e1, v6e1).
        #[arg(long)]
        tpu: Option<String>,
        /// Request high-memory Google Colab VM variant where supported (cpu, t4, a100).
        #[arg(long)]
        high_mem: bool,
        /// Remote Google Colab serving engine: auto (default), llama_server, vllm, sglang, vllm_tpu, sglang_jax, or ollama.
        #[arg(long)]
        engine: Option<String>,
        /// Google Colab CLI authentication mode: oauth2 (default) or adc.
        #[arg(long)]
        auth_mode: Option<String>,
        /// Named Google Colab CLI session (default: ai-personas).
        #[arg(long)]
        session: Option<String>,
        /// Optional explicit path to the `colab` CLI binary.
        #[arg(long)]
        colab_bin: Option<String>,
        /// Optional Hugging Face repository ID (`owner/repo`) for managed Colab launch & auto-start.
        #[arg(long)]
        hf_repo: Option<String>,
        /// Optional exact `.gguf` file within `--hf-repo`.
        #[arg(long, requires = "hf_repo")]
        hf_file: Option<String>,
        /// Automatically provision the Colab VM, start the remote server, and open the loopback bridge first.
        #[arg(long)]
        auto_start: bool,
        /// Automatically stop the remote Colab VM when the app exits (`true` or `false`).
        #[arg(long)]
        auto_stop_on_exit: Option<bool>,
        /// Disable silent fallback from high-end Colab GPUs/TPUs to T4 or CPU when capacity is unavailable (default: true; pass `--strict-accelerator=false` to allow fallback).
        #[arg(
            long,
            value_name = "BOOL",
            action = clap::ArgAction::Set,
            num_args = 0..=1,
            default_value_t = true,
            default_missing_value = "true"
        )]
        strict_accelerator: bool,
    },
    /// Connect this saved workspace to an installed stdio ACP CLI agent harness (e.g. opencode, antigravity, gemini_cli, claude, codex).
    #[command(name = "connect-acp")]
    ConnectAcp {
        /// Target stdio ACP CLI agent ID (auto, opencode, antigravity, gemini_cli, claude, codex).
        #[arg(long)]
        agent: Option<String>,
        /// Optional model identifier to pass to the ACP harness.
        #[arg(long)]
        model: Option<String>,
    },
    /// Apply a saved provider DirectSettings JSON file (e.g. from `personas-provider`) to this workspace.
    /// Finish the current run first.
    ConnectProviderConfig {
        /// Provider DirectSettings JSON file (no secrets).
        #[arg(long)]
        provider_config: PathBuf,
    },
    /// Continue eligible decisions and accepted effects. Never resumes an explicit stop.
    Run {
        #[arg(long)]
        watch: bool,
        /// Schedule only this activity.
        #[arg(long)]
        work:Option<String>,
        /// Schedule only this persona, optionally within the selected activity.
        #[arg(long)]
        persona:Option<String>,
        /// Follow this activity and the activities its participants originate, recursively.
        #[arg(long, conflicts_with_all = ["work", "persona"])]
        from_activity: Option<String>,
    },
    /// Inspect a selected activity, its requested activities and their participants.
    ActivityTree { work: String },
    /// Trace a decision request to its attempts and adopted choice, or inspect receipt of peer and human correspondence.
    MessageReceipt { event: i64 },
    /// Inspect a refused response, its frozen input and the subsequent decisions in this participation.
    RejectedDecision { event: i64 },
    /// Compare the attachments immediately before and at one field-packet publication.
    PacketChanges { event: i64 },
    /// Read a physical request's original issue, human updates and explicitly addressed requester responses.
    RequestCorrespondence {
        reference: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 10)]
        page_size: usize,
    },
    /// Inspect exact file revisions, their edits, prior contents and authenticated contributors.
    FileHistory {
        reference: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 10)]
        page_size: usize,
    },
    /// List issued packages that contain the exact selected file revision.
    FileDeliveries {
        reference: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 10)]
        page_size: usize,
    },
    /// Recover your previously committed operator result without reopening any local files.
    OperatorReceipt { #[arg(value_name = "REQUEST_ID")] key: String },
    /// Observe the live executor and the exact activities it schedules, including while idle.
    RunnerStatus,
    /// Let an exact runner finish its admitted work and release the workspace.
    FinishRun { session: String },
    /// Inspect earlier activities' exact assets in accepted inputs, executions and issued packages.
    ActivitySources {
        work: String,
        #[arg(long)]
        persona: Option<String>,
        #[command(flatten)]
        #[serde(flatten)]
        query: super::activity_sources::Query,
    },
    /// Inspect the opening brief, setup observation and events not linked to a persona decision.
    IntakeHistory {
        work: String,
        #[command(flatten)]
        #[serde(flatten)]
        page: super::intake::Page,
    },
    /// List the outside steps already requested in one activity, without contacting anyone.
    OutsideSteps {
        work: String,
        #[command(flatten)]
        #[serde(flatten)]
        query: super::human_requests::Lookup,
    },
    /// Respond to an exact request for human action. Only a reported completion closes it as completed.
    HumanRespond {
        request: String,
        #[arg(value_enum)]
        response: super::human_requests::Response,
        #[arg(long, default_value = "")]
        note: String,
        #[command(flatten)]
        #[serde(flatten)]
        files: InputFiles,
        #[command(flatten)]
        #[serde(flatten)]
        field_report: super::human_requests::ReturnForm,
    },
    /// Compare file bytes inside two selected ZIPs from exact issued editions, by member path.
    CompareIssuedZips {
        baseline_edition: String, baseline_file: String, edition: String, file: String,
        /// Explicit enclosing folder in the baseline ZIP (ending in '/'); all regular files must be inside.
        #[arg(long,default_value="")] baseline_root:String,
        /// Explicit enclosing folder in the selected ZIP (ending in '/'); default uses original member paths.
        #[arg(long,default_value="")] selected_root:String,
        #[command(subcommand)]
        inspection: Option<ZipInspection>,
    },
    /// Save the exact files of one delivery or human request as a portable ZIP.
    ExportPackage {
        reference: String,
        destination: PathBuf,
        /// Save only if this is still the current human request at the reviewed digest.
        #[arg(long, value_name = "SHA256")]
        current_request_digest: Option<String>,
        /// Explicitly allow exporting files even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Save exactly the files on an issuer's numbered dispatch slip (one file unchanged, otherwise ZIP).
    ExportDispatch {
        delivery: String,
        number: usize,
        destination: PathBuf,
        /// Save a printable Dispatch.html and this recipient's exact files together in a ZIP.
        #[arg(long)]
        packet: bool,
        /// Explicitly allow exporting files even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Save a printable issued delivery or human request and its files together.
    ExportHandoff {
        reference: String,
        destination: PathBuf,
        /// A single sendable ZIP or a new folder with the same contents.
        #[arg(long, value_enum, default_value = "folder")]
        format: super::human_requests::HandoffFormat,
        /// Save only if this is still the current human request at the reviewed digest.
        #[arg(long, value_name = "SHA256")]
        current_request_digest: Option<String>,
        /// Explicitly allow exporting files even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Read human feedback and directly addressed replies for one issued delivery.
    DeliveryFeedback {
        delivery: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    Status,
    /// Install a retained WASI command or a published Python or ngspice release.
    InstallCommand {
        #[command(flatten)]
        package: super::commands::Install,
        /// Install exact bytes from an operator-selected local program file.
        #[arg(long,conflicts_with="source")]
        from_file: Option<PathBuf>,
    },
    /// Run an installed command over named project bytes. Retain streams, outputs and an operator receipt.
    RunCommand {
        installation: String,
        /// JSON array of literal argument strings, after argv[0].
        #[arg(long,default_value="[]")]
        arguments: String,
        /// JSON object mapping relative file names to exact library references.
        #[arg(long,default_value="{}")]
        files: String,
        #[arg(long="output")]
        outputs: Vec<String>,
        #[arg(long)]
        stdin: Option<String>,
    },
    /// Find installed commands and recorded executions across activities.
    CommandHistory(super::commands::History),
    /// Install the pinned OpenSCAD compiler into this workspace.
    InstallOpenscad {
        /// Exact asset or object containing the released compiler for offline installation.
        #[arg(long)]
        source: Option<String>,
    },
    /// Render a retained OpenSCAD project to a measured STL mesh and retain the operator receipt.
    RenderScad {
        reference: String,
        #[arg(long="companion")]
        companions: Vec<String>,
        /// JSON object of OpenSCAD variable overrides.
        #[arg(long,default_value="{}")]
        parameters: String,
    },
    /// Measure a retained STL, standalone or at an exact path inside a ZIP.
    InspectStl { reference:String, #[arg(long)] #[serde(skip_serializing_if="Option::is_none")] member:Option<String>,
        #[arg(long)] #[serde(skip_serializing_if="Option::is_none")] edition:Option<String> },
    /// Measure a line of surface crossings and spacings on an exact retained STL.
    MeshProfile {#[arg(long)] work:Option<String>,#[command(flatten)] profile:super::geometry::profile::Profile},
    /// Find recorded renders of an exact source or mesh across activities.
    GeometryHistory {
        reference:String,
        #[arg(long,default_value_t=0)]
        offset:usize,
        #[arg(long,default_value_t=20)]
        page_size:usize,
    },
    /// Search shared catalogue metadata and optionally retained earlier revisions.
    Catalog(super::discovery::Catalog),
    /// Browse the folders and files chosen by shared library authors, without loading their contents.
    LibraryFolder(super::discovery::FolderQuery),
    /// Browse regular file names and declared sizes inside one exact registered ZIP.
    ZipMembers(super::issued_zip::Members),
    /// Read a selected text member of a registered ZIP without unpacking the project.
    ReadZipText(super::issued_zip::MemberText),
    /// Locate byte ranges in an exact retained UTF-8 asset or object without printing its body.
    Find(super::discovery::FindText),
    /// Read an exact immutable resource or object.
    Read {
        reference: String,
        #[arg(long)]
        start: Option<usize>,
        #[arg(long)]
        end: Option<usize>,
    },
    /// Publish an operator observation on an exact shared asset revision in an activity.
    AssetFeedback {
        work: String,
        #[command(flatten)]
        feedback: super::asset_feedback::Feedback,
    },
    /// Read the reports and replies published on this exact shared asset revision.
    AssetFeedbackHistory(super::asset_feedback::History),
    /// Publish a criterion and finding on the exact delivery or proposed files.
    PackageReview {work:String,#[command(flatten)] review:super::package_review::Review,#[command(flatten)] #[serde(skip_serializing_if="InputFiles::is_empty")] files:InputFiles},
    /// Save one file supplied by a reviewer, not a member of the issued package.
    ExportReviewFile {
        #[command(flatten)]
        file: super::package_review::EvidenceFile,
        destination: PathBuf,
        /// Explicitly allow exporting even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Find later published findings on this exact edition and later packages that explicitly cite it.
    AfterIssue(super::package_review::after_issue::Query),
    /// Compare retained findings with exact files and their brief.
    PackageReviews {#[arg(long)] work:Option<String>,#[command(flatten)] query:super::package_review::Lookup},
    /// Inspect an observer's named counterparts and relationship-note addresses.
    Relationships { observer:String, #[command(flatten)] page:super::relationships::Page },
    /// Read an observer's encounter index and relationship revisions with a named counterpart.
    RelationshipHistory { observer:String, #[command(flatten)] counterpart:super::relationships::Contact,
        #[command(flatten)] page:super::relationships::Page, #[arg(long,default_value_t=0)] revision_offset:usize },
    /// Trace a single exact relationship revision through its author’s accepted decisions.
    RelationshipUse { reference:String },
    /// Inspect the frozen inputs available for a matched replay. No provider call.
    ReplayInput {
        /// The experience:call-ID@1 of an accepted ordinary decision.
        decision: String,
        /// Exact resource bodies to reuse from that specific input.
        #[arg(long="resource")]
        resources:Vec<String>,
        /// Preview an explicitly hypothetical reappraisal from this JSON file. Does not run inference.
        #[arg(long)]
        reappraisal: Option<PathBuf>,
        /// Show the recorded contextual response and the same active character's baseline; no samples run.
        #[arg(long, conflicts_with = "reappraisal")]
        own_baseline: bool,
    },
    /// Compare each persona's adopted character generations on one hypothetical input, offline.
    CharacterAtlas {
        /// Include this identity (repeatable). By default include the whole workspace, in ID order.
        #[arg(long = "persona")]
        personas: Vec<String>,
        /// Known appraisal axis, e.g. uncertainty=0.75 (repeatable). All other axes stay unknown.
        #[arg(long = "input", value_name = "AXIS=VALUE")]
        inputs: Vec<String>,
        /// Instead use the actual numerical inputs from this exact accepted decision.
        #[arg(long, conflicts_with = "inputs")]
        from_decision: Option<String>,
    },
    /// Trace the supplied weights, appraisal and optional alternate for a recorded choice, offline.
    CharacterPaths(super::character_paths::Query),
    /// Inspect numerical differences on actual decisions for an exact character switch or proposed revision.
    RevisionUses(super::revision_uses::Query),
    /// Trace persona-originated activities, returned answers, exact deliveries and requester feedback.
    RequestHistory { work:String, #[command(flatten)] #[serde(flatten)] query:super::activity_requests::Query },
    /// Trace earlier receiving runs on an identical file set or one staged file revision.
    PriorFileChecks { #[arg(long)] persona:Option<String>, #[command(flatten)] #[serde(flatten)] query:super::activity_sources::PriorChecks },
    /// Search the requests and amendments actually supplied to this persona in accepted decisions.
    ReceivedBriefs { persona:String, #[command(flatten)] #[serde(flatten)] query:super::briefs::Query },
    /// Find pictures supplied to this persona's accepted decisions, in recorded input order.
    VisualHistory { persona:String, #[command(flatten)] #[serde(flatten)] query:super::visual_history::Query },
    /// Find exact lifetime records visible to a persona, optionally filtering by work, author and kind.
    ExperienceSearch {
        persona: String,
        #[command(flatten)]
        #[serde(flatten)]
        search: super::tools::ExperienceQuery,
    },
    /// Inspect one event as this persona considered it and their choice then, without inference.
    RecallChoice { persona: String, decision: String, event: String },
    /// Check a completed comparison against its original provider calls, offline.
    VerifyAssessment { reference:String },
    /// Trace supplied reminders, full records, explicit applications and revisions through accepted decisions.
    QuestionHistory { reference: String },
    /// Inspect the currently selected appraisal and incoming exchanges after its last selection.
    AppraisalContext { work:String, persona:String },
    /// Controls: global/work:<id>/persona:<id> cancel active calls; admission drains them.
    Control {
        scope: String,
        #[arg(value_parser=["running","paused","canceled"])]
        state: String,
        reason: String,
    },
    /// Request another decision on an exact wait or stop. Does not change the persona's judgment.
    Resume {
        work: String,
        persona: String,
        reason: String,
        /// Exact participation reference inspected in Studio or neural status.
        #[arg(long)]
        expected: String,
    },
    /// Preview everyone waiting or stopped in this activity and the fingerprint of their exact choices.
    ResumePlan { work: String },
    /// Request a decision from each person in a reviewed resume plan. Does not start a runner or lift a hold.
    ResumeAll {
        work: String,
        reason: String,
        /// Fingerprint returned by resume-plan for this activity.
        #[arg(long)]
        expected: String,
    },
    /// Deliver user input to an existing participation; stopping remains explicit.
    Message {
        work: String,
        persona: String,
        #[arg(default_value = "")]
        text: String,
        #[command(flatten)]
        #[serde(flatten, skip_serializing_if = "InputFiles::is_empty")]
        files: InputFiles,
        /// Respond to this exact message from the recipient in this activity.
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        /// Attribute the message and attached files to this recipient's exact issued delivery.
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery: Option<String>,
    },
    /// Append an attributed change to the exact current brief, preserving the original need.
    Amend {
        /// Brief you inspected in this workspace (work:ID@REV), not a mutable activity ID.
        brief: String,
        text: String,
        /// Also require this brief record's SHA-256 (reference.digest in status).
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        expect_digest: Option<String>,
        #[command(flatten)]
        #[serde(flatten, skip_serializing_if = "InputFiles::is_empty")]
        files: InputFiles,
    },
    /// End this activity, preserve outstanding duties and record who ended it.
    Dissolve {
        work: String,
        reason: String,
        #[arg(long)]
        expected: Option<String>,
    },
    /// Reopen an ended activity so participants can receive fresh invitations.
    Reopen {
        work: String,
        reason: String,
        #[arg(long)]
        expected: Option<String>,
    },
    /// Record this operator’s decision on an issued edition against an exact brief.
    Accept {
        delivery: String,
        /// Work revision whose terms you are reviewing against (work:ID@REV).
        #[arg(long)]
        brief: String,
        /// Confirm the current work revision when deliberately reviewing against an earlier brief.
        #[arg(long)]
        current_brief: Option<String>,
        #[arg(long)]
        reject: bool,
        reason: String,
    },
    /// Export delivered asset bytes and a provenance manifest into a new directory.
    Export {
        directory: PathBuf,
        #[arg(long)]
        work: Option<String>,
        /// Explicitly allow exporting files even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Emit the canonical Ten Studio Box Labels deployment manifest (inspecting the workspace read-only if present).
    Manifest,
    /// List immutable character compass adoption records (optionally filtered by persona).
    Adoptions {
        #[arg(long)]
        persona: Option<String>,
    },
    /// Evaluate the deterministic Six-Rung Proof Staircase for an adoption, model switch, or candidate.
    ProofStaircase {
        #[arg(long)]
        persona: Option<String>,
        #[command(flatten)]
        #[serde(flatten)]
        query: super::revision_uses::staircase::Query,
    },
    /// Provider bindings, prompt sizes, use, activation history and dispatch counts.
    Audit,
    /// Measure every recorded invocation, verified resource input and local search in one activity.
    Usage { work: String },
    /// Choose your own human role on a task; no change to persona duties or run state.
    TaskRole {
        work: String,
        #[arg(value_enum)]
        role: super::task_roles::Role,
        note: String,
        /// Current exact work edition.
        #[arg(long)]
        brief: String,
        /// Your current role edition (including a previous departure), if any.
        #[arg(long)]
        base: Option<String>,
    },
    /// Inspect accepted persona inputs containing this exact human task-role declaration.
    TaskRoleReceipts {
        reference: String,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 10)]
        page_size: usize,
    },
    /// Inspect posted invitations and the participant's own published response and revisions.
    ParticipationTerms { work: String, persona: String },
    /// Current membership, unowned duties, acceptances and effects awaiting resolution.
    Responsibilities { work: String },
    /// Browse proposed agreement editions or read the signed responses to one edition.
    Agreements { work: String, #[command(flatten)] query: super::agreements::Lookup },
    /// Propose complete terms under an exact activity brief as the named operator.
    ProposeAgreement { work: String, #[command(flatten)] proposal: super::agreements::Proposal },
    /// Record or change the named operator's own position on an agreement edition.
    AgreementPosition { work: String, #[command(flatten)] response: super::agreements::Response },
    /// Find a persona’s current and earlier file contributions, including renamed and retired work.
    AuthoredFiles {
        person: String,
        #[arg(long, default_value = "")]
        query: String,
        #[arg(long, default_value = "all")]
        view: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 20)]
        page_size: usize,
    },
    /// Measure storage under this workspace and optional explicitly named archive files.
    Footprint {
        #[arg(long = "archive")]
        archives: Vec<PathBuf>,
    },
    /// Save a consistent private snapshot of all numerical workspace records.
    Backup {
        archive: PathBuf,
        /// Explicitly allow saving the backup archive even if export-border secret scanning reports potential secrets.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Restore a numerical archive into a new workspace without starting work.
    Restore {
        archive: PathBuf,
        #[arg(long)]
        sha256: Option<String>,
        /// Use this existing project folder for future work. Historical paths and files are not rewritten.
        #[arg(long)]
        working_directory: Option<PathBuf>,
    },
    /// Irreversibly erase local workspace state files (local-only; never claims remote clawback).
    EraseWorkspace {
        /// Explicit confirmation required to delete local workspace database and runtime artifacts.
        #[arg(long)]
        confirm: bool,
        /// Required operator rationale recorded in the returned erasure receipt.
        #[arg(long)]
        reason: String,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SeedOriginField {
    Kind(String),
    Structured(PersonaOrigin),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seeds {
    personas: Vec<Seed>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    seed: String,
    #[serde(default)]
    seed_author: Option<String>,
    #[serde(default)]
    origin: Option<SeedOriginField>,
    #[serde(default)]
    origin_source: Option<String>,
    #[serde(default)]
    compass_package: Option<PathBuf>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}
const MAX_CLI_INPUT_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn read_bounded_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
            return Err(failure(format!(
                "Choose a regular file for {label}: {}",
                path.display()
            )));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(failure(format!(
            "Choose a regular file for {label}: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(failure(format!(
            "{label} '{}' exceeds maximum allowed size ({} > {} bytes)",
            path.display(),
            meta.len(),
            max_bytes
        )));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(failure(format!(
            "{label} '{}' exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }
    Ok(bytes)
}

fn parse_unique_json_arg<T: serde::de::DeserializeOwned>(raw: &str, flag: &str) -> Result<T> {
    let value = crate::files::parse_json_unique(raw.as_bytes())
        .map_err(|e| failure(format!("{flag} JSON: {e}")))?;
    Ok(serde_json::from_value(value)?)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = read_bounded_file(path, MAX_CLI_INPUT_FILE_BYTES, "JSON input file")?;
    let value = crate::files::parse_json_unique(&bytes)
        .map_err(|e| failure(format!("JSON: {e}")))?;
    Ok(serde_json::from_value(value)?)
}
fn required<T>(value: Option<T>, flag: &str) -> Result<T> {
    value.ok_or_else(|| failure(format!("{flag} is required for this provider configuration")))
}

fn looks_like_hf_repo_selector(sel: &str) -> bool {
    let (repo, _) = crate::local_llm::catalog::parse_hf_selector_quant(sel);
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(name) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && !owner.is_empty()
        && !name.is_empty()
        && !owner.chars().any(char::is_whitespace)
        && !name.chars().any(char::is_whitespace)
}

fn quant_matches(actual: &str, requested: &str) -> bool {
    actual.eq_ignore_ascii_case(requested)
        || actual.to_ascii_uppercase().replace('-', "_")
            == requested.to_ascii_uppercase().replace('-', "_")
}

fn find_curated_matching_quant(sel: &str) -> Option<crate::local_llm::LocalModelSpec> {
    let (repo_part, requested_quant) = crate::local_llm::catalog::parse_hf_selector_quant(sel);
    let curated = crate::local_llm::find_curated_model(sel)?;
    let quant_conflict = requested_quant
        .is_some_and(|req| !quant_matches(&curated.quant, req))
        && repo_part.contains('/');
    if quant_conflict {
        None
    } else {
        Some(curated)
    }
}

fn resolve_explicit_hf_pair(
    model: Option<&str>,
    repo: &str,
    file: &str,
) -> crate::local_llm::LocalModelSpec {
    let explicit_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    if let Some(curated) = crate::local_llm::curated_catalog()
        .into_iter()
        .find(|m| m.hf_repo == repo && m.hf_file == file)
    {
        if explicit_model.is_none_or(|m| m.eq_ignore_ascii_case(&curated.model_id)) {
            return curated;
        }
    }
    crate::local_llm::LocalModelSpec::custom_hf(
        explicit_model,
        repo,
        file,
        "Custom Hugging Face GGUF",
    )
}

async fn resolve_local_model_spec(
    hw: &crate::local_llm::LocalHardwareProfile,
    model: Option<&str>,
    hf_repo: Option<&str>,
    hf_file: Option<&str>,
) -> Result<crate::local_llm::LocalModelSpec> {
    let repo = hf_repo.map(str::trim).filter(|s| !s.is_empty());
    let file = hf_file.map(str::trim).filter(|s| !s.is_empty());
    if repo.is_some() != file.is_some() {
        return Err(failure(
            "Supply both the Hugging Face repository and `.gguf` file together.",
        ));
    }
    if let (Some(repo), Some(file)) = (repo, file) {
        return Ok(resolve_explicit_hf_pair(model, repo, file));
    }
    if let Some(sel) = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        if let Some(curated) = find_curated_matching_quant(sel) {
            return Ok(curated);
        }
        if looks_like_hf_repo_selector(sel) {
            let (repo_part, requested_quant) =
                crate::local_llm::catalog::parse_hf_selector_quant(sel);
            let found = crate::local_llm::inspect_huggingface_repo(sel)
                .await
                .map_err(failure)?;
            if found.is_empty() {
                return Err(failure(format!(
                    "No single-file GGUF found in Hugging Face repo '{repo_part}'."
                )));
            }
            return crate::local_llm::catalog::select_repo_quant(&found, requested_quant)
                .ok_or_else(|| {
                    let available = found
                        .iter()
                        .map(|s| s.quant.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    failure(format!(
                        "Quantization '{}' not found in Hugging Face repo '{repo_part}'. Available quants: {available}.",
                        requested_quant.unwrap_or("GGUF")
                    ))
                });
        }
        return Err(failure(format!(
            "Unknown Local LLM model '{sel}'. Run `ai-personas local-llm models` to list curated models, pass `auto`, or pass a Hugging Face `owner/repo[:QUANT]` or `--hf-repo`/`--local-llm-hf-repo` + `--hf-file`/`--local-llm-hf-file`."
        )));
    }
    let ranked = crate::local_llm::rank_models_for_hardware(hw, &[], None);
    ranked
        .iter()
        .find(|m| m.is_suggested_best)
        .or_else(|| ranked.iter().find(|m| m.estimate.fit.runnable()))
        .map(|m| m.spec.clone())
        .ok_or_else(|| failure("No runnable local LLM model fits this system's detected memory"))
}

fn validate_and_normalize_local_cfg(
    mut cfg: crate::local_llm::WorkspaceLocalLlmConfig,
) -> Result<crate::local_llm::WorkspaceLocalLlmConfig> {
    cfg.normalize();
    cfg.endpoint_base =
        crate::local_llm::normalize_loopback_endpoint_base(&cfg.endpoint_base).map_err(failure)?;
    cfg.hf_repo = cfg
        .hf_repo
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    cfg.hf_file = cfg
        .hf_file
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if cfg.hf_repo.is_some() != cfg.hf_file.is_some() {
        return Err(failure(
            "Supply both the Hugging Face repository and `.gguf` file together.",
        ));
    }
    Ok(cfg)
}

fn endpoint_port(endpoint_base: &str) -> u16 {
    url::Url::parse(endpoint_base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::local_llm::DEFAULT_LOCAL_LLM_PORT)
}

fn colab_endpoint_port(endpoint_base: &str) -> u16 {
    url::Url::parse(endpoint_base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::colab_cli::DEFAULT_COLAB_CLI_PORT)
}

fn parse_colab_accelerator(
    gpu: Option<&str>,
    tpu: Option<&str>,
) -> Result<crate::colab_cli::accelerators::ColabAccelerator> {
    use crate::colab_cli::accelerators::ColabAccelerator;
    let gpu = gpu.map(str::trim).filter(|s| !s.is_empty());
    let tpu = tpu.map(str::trim).filter(|s| !s.is_empty());
    if gpu.is_some() && tpu.is_some() {
        return Err(failure(
            "Cannot specify both GPU and TPU accelerators at the same time. Pass either --gpu/--colab-gpu or --tpu/--colab-tpu.",
        ));
    }
    if let Some(raw) = tpu {
        let accel = ColabAccelerator::parse(raw).ok_or_else(|| {
            failure(format!(
                "Unknown Colab TPU '{raw}'. Supported TPUs: v5e1, v6e1."
            ))
        })?;
        if !accel.is_tpu() {
            return Err(failure(format!(
                "'{raw}' is not a Google Colab TPU accelerator. Use --gpu/--colab-gpu for GPUs/CPU or pass v5e1 / v6e1 for TPU."
            )));
        }
        return Ok(accel);
    }
    if let Some(raw) = gpu {
        let accel = ColabAccelerator::parse(raw).ok_or_else(|| {
            failure(format!(
                "Unknown Colab GPU '{raw}'. Supported GPUs: t4, l4, g4, a100, h100 (or cpu)."
            ))
        })?;
        if accel.is_tpu() {
            return Err(failure(format!(
                "'{raw}' is a Google Colab TPU accelerator. Pass it via --tpu/--colab-tpu instead of --gpu/--colab-gpu."
            )));
        }
        return Ok(accel);
    }
    Ok(ColabAccelerator::T4)
}

fn parse_colab_engine(
    raw: Option<&str>,
) -> Result<crate::colab_cli::accelerators::ColabServingEngine> {
    use crate::colab_cli::accelerators::ColabServingEngine;
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(ColabServingEngine::Auto),
        Some(v) => ColabServingEngine::parse(v).ok_or_else(|| {
            failure(format!(
                "Unknown Colab serving engine '{v}'. Supported engines: auto, llama_server, vllm, sglang, vllm_tpu, sglang_jax, ollama."
            ))
        }),
    }
}

fn parse_colab_auth_mode(
    raw: Option<&str>,
) -> Result<crate::colab_cli::accelerators::ColabAuthMode> {
    use crate::colab_cli::accelerators::ColabAuthMode;
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(ColabAuthMode::OAuth2),
        Some(v) => ColabAuthMode::parse(v).ok_or_else(|| {
            failure(format!(
                "Unknown Colab auth mode '{v}'. Supported modes: oauth2, adc."
            ))
        }),
    }
}

fn validate_ollama_model_tag(tag: &str) -> std::result::Result<(), String> {
    super::connection::validate_ollama_model_tag(tag)
}

fn same_accelerator_class(
    a: crate::colab_cli::accelerators::ColabAccelerator,
    b: crate::colab_cli::accelerators::ColabAccelerator,
) -> bool {
    (a.is_gpu() && b.is_gpu()) || (a.is_tpu() && b.is_tpu()) || (a.is_cpu() && b.is_cpu())
}

fn live_colab_state_compatible(
    state: &crate::colab_cli::runtime::ManagedColabState,
    accel_explicit: bool,
    accelerator: crate::colab_cli::accelerators::ColabAccelerator,
    high_mem_explicit: bool,
    effective_high_mem: bool,
    engine_explicit: bool,
    engine: crate::colab_cli::accelerators::ColabServingEngine,
) -> bool {
    use crate::colab_cli::accelerators::ColabServingEngine;
    if accel_explicit && state.accelerator != accelerator {
        return false;
    }
    if high_mem_explicit && state.high_mem != effective_high_mem {
        return false;
    }
    if engine_explicit && engine != ColabServingEngine::Auto && state.engine != engine {
        return false;
    }
    true
}

fn prior_colab_model_compatible(
    prev: &crate::colab_cli::WorkspaceColabConfig,
    current_model: &str,
    target_accel: crate::colab_cli::accelerators::ColabAccelerator,
    target_engine: crate::colab_cli::accelerators::ColabServingEngine,
) -> bool {
    use crate::colab_cli::accelerators::{merge_colab_presets, ColabServingEngine};
    if !same_accelerator_class(prev.accelerator, target_accel) {
        return false;
    }
    let prev_is_ollama = prev.engine == ColabServingEngine::Ollama;
    let target_is_ollama = target_engine == ColabServingEngine::Ollama;
    if prev_is_ollama != target_is_ollama {
        return false;
    }
    let lower_model = current_model.trim().to_ascii_lowercase();
    let current_is_ollama = lower_model.starts_with("ollama:")
        || (prev.hf_repo.is_none()
            && prev.hf_file.is_none()
            && crate::colab_cli::looks_like_ollama_tag(current_model));
    if current_is_ollama
        && !matches!(
            target_engine,
            ColabServingEngine::Ollama | ColabServingEngine::Auto
        )
    {
        return false;
    }
    let prev_is_gguf = prev
        .hf_file
        .as_deref()
        .is_some_and(|f| !f.trim().is_empty())
        || prev
            .hf_repo
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains("gguf"))
        || lower_model.starts_with("hf/")
        || lower_model.ends_with(".gguf")
        || lower_model.contains("-gguf")
        || lower_model.contains("_gguf");
    if target_engine.is_vllm_or_sglang() && prev_is_gguf {
        return false;
    }
    if target_engine == ColabServingEngine::LlamaServer {
        if prev.engine.is_vllm_or_sglang() && !prev_is_gguf {
            return false;
        }
        if prev.hf_file.is_none()
            && prev.hf_repo.as_deref().is_some_and(|repo| {
                merge_colab_presets(&[])
                    .iter()
                    .any(|p| p.hf_repo.eq_ignore_ascii_case(repo) && p.hf_file.is_none())
            })
        {
            return false;
        }
    }
    if !target_is_ollama {
        if let Some(repo) = prev
            .hf_repo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if crate::local_llm::validate_hf_repo(repo).is_err() {
                return false;
            }
        }
    }
    true
}

async fn await_until_signal() -> &'static str {
    loop {
        if let Some(sig) = crate::process_control::signal() {
            return sig;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn race_with_signal<F, T>(fut: F, action: &str) -> Result<T>
where
    F: std::future::Future<Output = T>,
{
    if let Some(sig) = crate::process_control::signal() {
        return Err(failure(format!("Cancelled {action} ({sig}).")));
    }
    tokio::select! {
        biased;
        sig = await_until_signal() => Err(failure(format!("Cancelled {action} ({sig})."))),
        val = fut => {
            if let Some(sig) = crate::process_control::signal() {
                return Err(failure(format!("Cancelled {action} ({sig}).")));
            }
            Ok(val)
        }
    }
}

fn validate_and_normalize_colab_cfg(
    mut cfg: crate::colab_cli::WorkspaceColabConfig,
) -> Result<crate::colab_cli::WorkspaceColabConfig> {
    cfg.normalize();
    cfg.endpoint_base =
        crate::colab_cli::normalize_colab_endpoint_base(&cfg.endpoint_base).map_err(failure)?;
    cfg.session_name = cfg
        .session_name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(name) = cfg.session_name.as_deref() {
        crate::colab_cli::cli_bridge::validate_session_name(name).map_err(failure)?;
    }
    cfg.colab_binary = cfg
        .colab_binary
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    cfg.hf_repo = cfg
        .hf_repo
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    cfg.hf_file = cfg
        .hf_file
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if cfg.hf_file.is_some() && cfg.hf_repo.is_none() {
        return Err(failure(
            "Supply the Hugging Face repository together with the `.gguf` file.",
        ));
    }
    if let Some(repo) = cfg.hf_repo.as_deref() {
        if cfg.engine == crate::colab_cli::accelerators::ColabServingEngine::Ollama
            || (cfg.engine == crate::colab_cli::accelerators::ColabServingEngine::Auto
                && cfg.hf_file.is_none()
                && crate::colab_cli::looks_like_ollama_tag(repo))
        {
            validate_ollama_model_tag(repo).map_err(failure)?;
        } else {
            crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
        }
    }
    if let Some(file) = cfg.hf_file.as_deref() {
        crate::local_llm::catalog::validate_hf_file(file).map_err(failure)?;
    }
    if !cfg.engine.supports_accelerator(cfg.accelerator) {
        return Err(failure(format!(
            "Serving engine '{}' does not support Google Colab {}.",
            cfg.engine.label(),
            cfg.accelerator.display_label(cfg.high_mem)
        )));
    }
    Ok(cfg)
}

#[allow(clippy::too_many_arguments)]
async fn resolve_colab_model_choice(
    accelerator: crate::colab_cli::accelerators::ColabAccelerator,
    high_mem: bool,
    engine: crate::colab_cli::accelerators::ColabServingEngine,
    model: Option<&str>,
    hf_repo: Option<&str>,
    hf_file: Option<&str>,
    endpoint_base: Option<&str>,
    require_launchable: bool,
) -> Result<(String, Option<String>, Option<String>)> {
    use crate::colab_cli::accelerators::{
        default_t4_gguf_spec, merge_colab_presets, preset_from_hf_safetensors,
        rank_models_for_colab, ColabAccelerator, ColabServingEngine,
    };
    let req_repo = hf_repo.map(str::trim).filter(|s| !s.is_empty());
    let req_file = hf_file.map(str::trim).filter(|s| !s.is_empty());
    if req_file.is_some() && req_repo.is_none() {
        return Err(failure(
            "Supply the Hugging Face repository together with the `.gguf` file.",
        ));
    }
    let explicit_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    if let (Some(repo), Some(file)) = (req_repo, req_file) {
        crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
        crate::local_llm::catalog::validate_hf_file(file).map_err(failure)?;
        let spec = resolve_explicit_hf_pair(explicit_model, repo, file);
        return Ok((spec.model_id, Some(spec.hf_repo), Some(spec.hf_file)));
    }
    if let Some(repo) = req_repo {
        if engine == ColabServingEngine::Ollama
            || (engine == ColabServingEngine::Auto
                && crate::colab_cli::looks_like_ollama_tag(repo))
        {
            validate_ollama_model_tag(repo).map_err(failure)?;
            let id = explicit_model.unwrap_or(repo).to_owned();
            return Ok((id, Some(repo.to_owned()), None));
        }
        crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
        if engine != ColabServingEngine::LlamaServer && !accelerator.is_cpu() {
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
        let requested_quant = explicit_model
            .and_then(|m| crate::local_llm::catalog::parse_hf_selector_quant(m).1);
        let mut gguf_checked = false;
        if !engine.is_vllm_or_sglang() {
            if let Some(curated) = crate::local_llm::curated_catalog().into_iter().find(|m| {
                m.hf_repo.eq_ignore_ascii_case(repo)
                    && requested_quant.is_none_or(|q| quant_matches(&m.quant, q))
            }) {
                let id = explicit_model
                    .filter(|m| !m.eq_ignore_ascii_case(repo))
                    .map(ToOwned::to_owned)
                    .unwrap_or(curated.model_id);
                return Ok((id, Some(curated.hf_repo), Some(curated.hf_file)));
            }
            if require_launchable {
                let lower_repo = repo.to_ascii_lowercase();
                let wants_gguf = engine == ColabServingEngine::LlamaServer
                    || accelerator.is_cpu()
                    || requested_quant.is_some()
                    || lower_repo.contains("gguf");
                if wants_gguf {
                    gguf_checked = true;
                    let found = race_with_signal(
                        crate::local_llm::inspect_huggingface_repo(repo),
                        "inspecting Hugging Face repository",
                    )
                    .await?
                    .map_err(failure)?;
                    if !found.is_empty() {
                        let spec = crate::local_llm::catalog::select_repo_quant(
                            &found,
                            requested_quant,
                        )
                        .ok_or_else(|| {
                            let available = found
                                .iter()
                                .map(|s| s.quant.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            failure(format!(
                                "Quantization '{}' not found in Hugging Face repo '{repo}'. Available quants: {available}.",
                                requested_quant.unwrap_or("GGUF")
                            ))
                        })?;
                        let id = explicit_model
                            .filter(|m| !m.eq_ignore_ascii_case(repo))
                            .map(ToOwned::to_owned)
                            .unwrap_or(spec.model_id);
                        return Ok((id, Some(spec.hf_repo), Some(spec.hf_file)));
                    }
                    if engine == ColabServingEngine::LlamaServer || accelerator.is_cpu() {
                        return Err(failure(format!(
                            "No single-file GGUF found in Hugging Face repo '{repo}'."
                        )));
                    }
                }
            }
        }
        if require_launchable
            && !accelerator.is_cpu()
            && (engine.is_vllm_or_sglang() || engine == ColabServingEngine::Auto)
        {
            match race_with_signal(
                crate::local_llm::inspect_huggingface_safetensors_repo(repo),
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
                            crate::local_llm::inspect_huggingface_repo(repo),
                            "inspecting Hugging Face repository",
                        )
                        .await?
                        {
                            if !found.is_empty() {
                                let spec = crate::local_llm::catalog::select_repo_quant(
                                    &found,
                                    requested_quant,
                                )
                                .ok_or_else(|| {
                                    let available = found
                                        .iter()
                                        .map(|s| s.quant.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    failure(format!(
                                        "Quantization '{}' not found in Hugging Face repo '{repo}'. Available quants: {available}.",
                                        requested_quant.unwrap_or("GGUF")
                                    ))
                                })?;
                                let id = explicit_model
                                    .filter(|m| !m.eq_ignore_ascii_case(repo))
                                    .map(ToOwned::to_owned)
                                    .unwrap_or(spec.model_id);
                                return Ok((id, Some(spec.hf_repo), Some(spec.hf_file)));
                            }
                        }
                    }
                    return Err(failure(st_err));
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
                && crate::colab_cli::looks_like_ollama_tag(sel))
        {
            validate_ollama_model_tag(sel).map_err(failure)?;
            return Ok((sel.to_owned(), None, None));
        }
        let prefer_preset = engine.auto_prefers_safetensors_preset(accelerator);
        let (sel_repo_part, sel_requested_quant) =
            crate::local_llm::catalog::parse_hf_selector_quant(sel);
        let mut preset_match = merge_colab_presets(&[]).into_iter().find(|p| {
            p.model_id.eq_ignore_ascii_case(sel)
                || p.hf_repo.eq_ignore_ascii_case(sel)
                || (sel_requested_quant.is_none() && p.hf_repo.eq_ignore_ascii_case(sel_repo_part))
        });
        if prefer_preset {
            if let Some(preset) = preset_match.take() {
                return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
            }
        }
        if !engine.is_vllm_or_sglang() {
            if let Some(curated) = find_curated_matching_quant(sel) {
                return Ok((
                    curated.model_id,
                    Some(curated.hf_repo),
                    Some(curated.hf_file),
                ));
            }
        }
        if engine != ColabServingEngine::LlamaServer && !accelerator.is_cpu() {
            if let Some(preset) = preset_match {
                return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
            }
        }
        if let Some(ep) = endpoint_base {
            if let Some(state) = crate::colab_cli::runtime::load_live_colab_state().filter(|s| {
                crate::colab_cli::runtime::endpoint_matches_managed(s, ep)
                    && s.model_id.eq_ignore_ascii_case(sel)
                    && s.engine != ColabServingEngine::Ollama
                    && (engine == ColabServingEngine::Auto || s.engine == engine)
                    && (!engine.is_vllm_or_sglang()
                        || s
                            .hf_file
                            .as_deref()
                            .is_none_or(|f| !f.trim().to_ascii_lowercase().ends_with(".gguf")))
            }) {
                let repo = (!state.hf_repo.trim().is_empty()).then_some(state.hf_repo);
                let file = state.hf_file.filter(|f| !f.trim().is_empty());
                return Ok((state.model_id, repo, file));
            }
        }
        if looks_like_hf_repo_selector(sel) {
            let (repo_part, requested_quant) = (sel_repo_part, sel_requested_quant);
            let mut safetensors_err: Option<String> = None;
            if prefer_preset
                && requested_quant.is_none()
                && !crate::colab_cli::looks_like_gguf_selector(sel)
                && (require_launchable || crate::local_llm::validate_hf_repo(repo_part).is_ok())
            {
                crate::local_llm::validate_hf_repo(repo_part).map_err(failure)?;
                if require_launchable {
                    match race_with_signal(
                        crate::local_llm::inspect_huggingface_safetensors_repo(repo_part),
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
                                return Err(failure(err));
                            }
                        }
                    }
                } else {
                    return Ok((repo_part.to_owned(), Some(repo_part.to_owned()), None));
                }
            }
            if require_launchable {
                if engine.is_vllm_or_sglang() {
                    return Err(failure(format!(
                        "Engine '{}' requires a Hugging Face safetensors repo without a GGUF ':QUANT' suffix (got '{sel}').",
                        engine.label()
                    )));
                }
                let found = race_with_signal(
                    crate::local_llm::inspect_huggingface_repo(sel),
                    "inspecting Hugging Face repository",
                )
                .await?
                .map_err(failure)?;
                if !found.is_empty() {
                    let spec = crate::local_llm::catalog::select_repo_quant(&found, requested_quant)
                        .ok_or_else(|| {
                            let available = found
                                .iter()
                                .map(|s| s.quant.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            failure(format!(
                                "Quantization '{}' not found in Hugging Face repo '{repo_part}'. Available quants: {available}.",
                                requested_quant.unwrap_or("GGUF")
                            ))
                        })?;
                    return Ok((spec.model_id, Some(spec.hf_repo), Some(spec.hf_file)));
                }
                if requested_quant.is_none()
                    && ((engine == ColabServingEngine::Auto && !accelerator.is_cpu())
                        || engine.is_vllm_or_sglang())
                {
                    if let Some(err) = safetensors_err {
                        return Err(failure(format!(
                            "No single-file GGUF or safetensors weights found in Hugging Face repo '{repo_part}': {err}"
                        )));
                    }
                    crate::local_llm::validate_hf_repo(repo_part).map_err(failure)?;
                    let spec = race_with_signal(
                        crate::local_llm::inspect_huggingface_safetensors_repo(repo_part),
                        "inspecting Hugging Face safetensors repository",
                    )
                    .await?
                    .map_err(failure)?;
                    let preset = preset_from_hf_safetensors(&spec);
                    return Ok((preset.model_id, Some(preset.hf_repo), preset.hf_file));
                }
                return Err(failure(format!(
                    "No single-file GGUF found in Hugging Face repo '{repo_part}'."
                )));
            }
        }
        if !require_launchable {
            return Ok((sel.to_owned(), None, None));
        }
        return Err(failure(format!(
            "Unknown Colab model '{sel}'. Run `ai-personas colab models` to list curated models, pass `auto`, or pass a Hugging Face `owner/repo[:QUANT]` or `--hf-repo`/`--colab-hf-repo`."
        )));
    }
    if engine == ColabServingEngine::Ollama {
        return Ok(("qwen2.5:7b".to_owned(), None, None));
    }
    if engine.auto_prefers_safetensors_preset(accelerator) {
        let chosen =
            crate::colab_cli::default_preset_for_accelerator(accelerator, high_mem, engine)
                .ok_or_else(|| {
                    failure(format!(
                        "No curated vLLM/SGLang/TPU preset model is available for Google Colab {}",
                        accelerator.display_label(high_mem)
                    ))
                })?;
        return Ok((chosen.model_id, Some(chosen.hf_repo), chosen.hf_file));
    }
    if accelerator == ColabAccelerator::T4 {
        if let Some(chosen) = default_t4_gguf_spec() {
            return Ok((chosen.model_id, Some(chosen.hf_repo), Some(chosen.hf_file)));
        }
    }
    let ranked = rank_models_for_colab(accelerator, high_mem, &[]);
    let chosen = ranked
        .iter()
        .find(|m| m.is_suggested_best)
        .or_else(|| ranked.iter().find(|m| m.estimate.fit.runnable()))
        .ok_or_else(|| {
            failure(format!(
                "No runnable model fits Google Colab {}",
                accelerator.display_label(high_mem)
            ))
        })?;
    Ok((
        chosen.spec.model_id.clone(),
        Some(chosen.spec.hf_repo.clone()),
        Some(chosen.spec.hf_file.clone()),
    ))
}

struct SignalCancelGuard {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl SignalCancelGuard {
    fn spawn() -> (std::sync::Arc<std::sync::atomic::AtomicBool>, Self) {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            crate::process_control::signal().is_some(),
        ));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_watch = cancel.clone();
        let done_watch = done.clone();
        let handle = tokio::spawn(async move {
            while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
                if crate::process_control::signal().is_some() {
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

impl Drop for SignalCancelGuard {
    fn drop(&mut self) {
        self.done
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn validate_persona_id(persona_id: &str) -> Result<()> {
    super::vault::validate_persona_id(persona_id)
}

fn first_non_retired_persona(db: &rusqlite::Connection) -> Result<Persona> {
    for rec in store::list(db, "persona")? {
        let persona: Persona = serde_json::from_value(rec.body)?;
        if persona.lifecycle != "retired" {
            return Ok(persona);
        }
    }
    Err(failure("This workspace has no non-retired personas"))
}

struct VaultImportMetadata {
    label: String,
    seed: String,
    seed_author: String,
    epoch: u64,
    persona_id: String,
}

struct LoadedCompass {
    package: crate::persona_model::ModelPackage,
    target_id: String,
    original_owner: String,
    original_wrapper_digest: String,
    original_predecessor: Option<String>,
    numerical_digest: String,
    owner_rebound: bool,
    vault_metadata: Option<VaultImportMetadata>,
}

fn resolve_compass_package_path(raw: &Path, seeds_path: Option<&Path>) -> PathBuf {
    if raw.is_absolute() {
        return raw.to_path_buf();
    }
    if let Some(candidate) = seeds_path.and_then(Path::parent).map(|dir| dir.join(raw)) {
        if candidate.exists() {
            return candidate;
        }
    }
    raw.to_path_buf()
}

fn validate_compass_package(
    mut package: crate::persona_model::ModelPackage,
    target_id: Option<&str>,
) -> Result<LoadedCompass> {
    let contract = crate::persona_model::FeatureContract::standard();
    package.validate(&contract).map_err(failure)?;
    package.canonicalize();
    let original_owner = package.persona.clone();
    let original_wrapper_digest = package.digest().map_err(failure)?;
    let original_predecessor = package.predecessor.clone();
    let numerical_digest = package.numerical_digest(&contract).map_err(failure)?;

    let resolved_id = target_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&original_owner)
        .to_owned();
    validate_persona_id(&resolved_id)?;
    let owner_rebound = package.persona != resolved_id;
    if owner_rebound {
        package.persona = resolved_id.clone();
    }
    // An imported compass begins its lineage in this workspace at Epoch 1;
    // any prior external predecessor is recorded on the import provenance event
    // rather than leaving a dangling hash inside this workspace's object store.
    package.predecessor = None;
    package.validate(&contract).map_err(failure)?;
    package.canonicalize();
    let verified_numerical = package.numerical_digest(&contract).map_err(failure)?;
    if verified_numerical != numerical_digest {
        return Err(failure(
            "Imported compass numerical weight digest changed unexpectedly during validation",
        ));
    }
    Ok(LoadedCompass {
        package,
        target_id: resolved_id,
        original_owner,
        original_wrapper_digest,
        original_predecessor,
        numerical_digest,
        owner_rebound,
        vault_metadata: None,
    })
}

fn load_and_validate_compass(path: &Path, target_id: Option<&str>) -> Result<LoadedCompass> {
    let bytes = read_bounded_file(path, MAX_CLI_INPUT_FILE_BYTES, "compass package file")?;
    let value = crate::files::parse_json_unique(&bytes)
        .map_err(|e| failure(format!("JSON: {e}")))?;
    let (package, vault_metadata) = if super::vault::is_vault_entry_value(&value) {
        let entry = super::vault::parse_and_validate_entry(&value, None).map_err(failure)?;
        let meta = VaultImportMetadata {
            label: entry.label,
            seed: entry.seed,
            seed_author: entry.seed_author,
            epoch: entry.epoch,
            persona_id: entry.persona_id,
        };
        (entry.package, Some(meta))
    } else {
        (serde_json::from_value(value)?, None)
    };
    let mut loaded = validate_compass_package(package, target_id)?;
    loaded.vault_metadata = vault_metadata;
    Ok(loaded)
}

enum PreparedOrigin {
    FreshSeed,
    ImportedProse {
        source: String,
    },
    ImportedCompass {
        source: String,
        loaded: Box<LoadedCompass>,
    },
}

struct PreparedSeed {
    id: String,
    label: String,
    seed: String,
    seed_author: String,
    origin: PreparedOrigin,
    reused_from_vault: bool,
    vault_epoch: Option<u64>,
    model: Option<String>,
    effort: Option<String>,
}

fn prepare_seed(
    seed: Seed,
    default_author: &str,
    seeds_path: Option<&Path>,
    reuse_vault: bool,
) -> Result<PreparedSeed> {
    validate_persona_id(&seed.id)?;
    let explicit_label = seed.label.trim().to_owned();
    let explicit_seed_author = seed
        .seed_author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let explicit_source = seed
        .origin_source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    enum RequestedOrigin {
        Fresh,
        Prose(Option<String>),
        Compass {
            source: Option<String>,
            expected_digest: Option<String>,
        },
    }

    let requested = match seed.origin {
        None => {
            if seed.compass_package.is_some() {
                RequestedOrigin::Compass {
                    source: explicit_source.clone(),
                    expected_digest: None,
                }
            } else {
                RequestedOrigin::Fresh
            }
        }
        Some(SeedOriginField::Kind(raw)) => {
            let norm = raw.trim().to_ascii_lowercase().replace('-', "_");
            match norm.as_str() {
                "" | "fresh" | "fresh_seed" => RequestedOrigin::Fresh,
                "prose" | "imported_prose" => RequestedOrigin::Prose(explicit_source.clone()),
                "compass" | "imported_compass" => RequestedOrigin::Compass {
                    source: explicit_source.clone(),
                    expected_digest: None,
                },
                _ => {
                    return Err(failure(format!(
                        "Unknown persona origin '{raw}'. Expected fresh_seed, imported_prose, or imported_compass."
                    )));
                }
            }
        }
        Some(SeedOriginField::Structured(PersonaOrigin::FreshSeed)) => RequestedOrigin::Fresh,
        Some(SeedOriginField::Structured(PersonaOrigin::ImportedProse { source })) => {
            let src = Some(source)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| explicit_source.clone());
            RequestedOrigin::Prose(src)
        }
        Some(SeedOriginField::Structured(PersonaOrigin::ImportedCompass {
            package_digest,
            source,
        })) => {
            let src = Some(source)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| explicit_source.clone());
            let expected = Some(package_digest)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            RequestedOrigin::Compass {
                source: src,
                expected_digest: expected,
            }
        }
    };

    match requested {
        RequestedOrigin::Fresh => {
            if seed.compass_package.is_some() {
                return Err(failure(
                    "Do not supply compass_package when origin is fresh_seed; use imported_compass",
                ));
            }
            if reuse_vault {
                if let Some(entry) = super::vault::load_entry(&seed.id)? {
                    if !seed.seed.trim().is_empty() && !entry.seed.is_empty() {
                        let supplied_seed_sha256 =
                            crate::store::sha256_bytes(seed.seed.as_bytes());
                        if supplied_seed_sha256 != entry.seed_sha256 {
                            return Err(failure(format!(
                                "Refusing to reuse vault entry '{}' (E{}) because the supplied seed text does not match the vault entry's seed_sha256; omit seed text to inherit the vault persona, supply the matching seed, or omit --reuse-vault",
                                entry.persona_id, entry.epoch
                            )));
                        }
                    }
                    let loaded = validate_compass_package(entry.package, Some(&seed.id))?;
                    let source = format!("persona-vault:{}@E{}", entry.persona_id, entry.epoch);
                    let label = if !explicit_label.is_empty() {
                        explicit_label
                    } else if !entry.label.trim().is_empty() {
                        entry.label.trim().to_owned()
                    } else {
                        return Err(failure("Supply a nonblank persona display name"));
                    };
                    let seed_author = explicit_seed_author
                        .or_else(|| {
                            let author = entry.seed_author.trim();
                            (!author.is_empty()).then(|| author.to_owned())
                        })
                        .unwrap_or_else(|| default_author.to_owned());
                    let seed_text = if seed.seed.trim().is_empty() {
                        if !entry.seed.trim().is_empty() {
                            entry.seed
                        } else {
                            let short: String = loaded.numerical_digest.chars().take(12).collect();
                            format!(
                                "Imported compass package (weights {short}) from {source} (original owner: {})",
                                loaded.original_owner
                            )
                        }
                    } else {
                        seed.seed
                    };
                    return Ok(PreparedSeed {
                        id: seed.id,
                        label,
                        seed: seed_text,
                        seed_author,
                        origin: PreparedOrigin::ImportedCompass {
                            source,
                            loaded: Box::new(loaded),
                        },
                        reused_from_vault: true,
                        vault_epoch: Some(entry.epoch),
                        model: seed.model,
                        effort: seed.effort,
                    });
                }
            }
            if explicit_label.is_empty() {
                return Err(failure("Supply a nonblank persona display name"));
            }
            if seed.seed.trim().is_empty() {
                return Err(failure(
                    "Supply a display name and an initial character seed",
                ));
            }
            Ok(PreparedSeed {
                id: seed.id,
                label: explicit_label,
                seed: seed.seed,
                seed_author: explicit_seed_author.unwrap_or_else(|| default_author.to_owned()),
                origin: PreparedOrigin::FreshSeed,
                reused_from_vault: false,
                vault_epoch: None,
                model: seed.model,
                effort: seed.effort,
            })
        }
        RequestedOrigin::Prose(source) => {
            if seed.compass_package.is_some() {
                return Err(failure(
                    "Do not supply compass_package when origin is imported_prose; use imported_compass",
                ));
            }
            if explicit_label.is_empty() {
                return Err(failure("Supply a nonblank persona display name"));
            }
            if seed.seed.trim().is_empty() {
                return Err(failure(
                    "Imported prose persona requires nonblank prose text",
                ));
            }
            Ok(PreparedSeed {
                id: seed.id,
                label: explicit_label,
                seed: seed.seed,
                seed_author: explicit_seed_author.unwrap_or_else(|| default_author.to_owned()),
                origin: PreparedOrigin::ImportedProse {
                    source: source.unwrap_or_else(|| "imported_prose".to_owned()),
                },
                reused_from_vault: false,
                vault_epoch: None,
                model: seed.model,
                effort: seed.effort,
            })
        }
        RequestedOrigin::Compass {
            source,
            expected_digest,
        } => {
            let raw_path = seed.compass_package.ok_or_else(|| {
                failure("imported_compass origin requires compass_package pointing to a canonical ModelPackage JSON file")
            })?;
            let resolved_path = resolve_compass_package_path(&raw_path, seeds_path);
            let loaded = load_and_validate_compass(&resolved_path, Some(&seed.id))?;
            let target_wrapper_digest = loaded.package.digest().map_err(failure)?;
            if let Some(expected) = expected_digest.as_deref() {
                if expected != loaded.original_wrapper_digest && expected != target_wrapper_digest {
                    return Err(failure(
                        "Imported compass package digest does not match expected origin.package_digest",
                    ));
                }
            }
            let vault_meta = loaded.vault_metadata.as_ref();
            let label = if !explicit_label.is_empty() {
                explicit_label
            } else if let Some(vault_label) = vault_meta
                .map(|m| m.label.trim())
                .filter(|s| !s.is_empty())
            {
                vault_label.to_owned()
            } else {
                return Err(failure("Supply a nonblank persona display name"));
            };
            let seed_author = explicit_seed_author
                .or_else(|| {
                    vault_meta
                        .map(|m| m.seed_author.trim())
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| default_author.to_owned());
            let src = source.unwrap_or_else(|| {
                if let Some(m) = vault_meta {
                    format!("persona-vault:{}@E{}", m.persona_id, m.epoch)
                } else {
                    resolved_path.display().to_string()
                }
            });
            let seed_text = if seed.seed.trim().is_empty() {
                if let Some(vault_seed) = vault_meta
                    .map(|m| m.seed.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    vault_seed.to_owned()
                } else {
                    let short: String = loaded.numerical_digest.chars().take(12).collect();
                    format!(
                        "Imported compass package (weights {short}) from {src} (original owner: {})",
                        loaded.original_owner
                    )
                }
            } else {
                seed.seed
            };
            let vault_epoch = vault_meta.map(|m| m.epoch);
            Ok(PreparedSeed {
                id: seed.id,
                label,
                seed: seed_text,
                seed_author,
                origin: PreparedOrigin::ImportedCompass {
                    source: src,
                    loaded: Box::new(loaded),
                },
                reused_from_vault: false,
                vault_epoch,
                model: seed.model,
                effort: seed.effort,
            })
        }
    }
}

fn write_prepared_seed(
    db: &rusqlite::Connection,
    prepared: PreparedSeed,
    operator: &str,
    provider: &crate::provider::DirectSettings,
) -> Result<Value> {
    if store::head(db, "persona", &prepared.id)?.is_some() {
        return Err(failure(format!("Persona '{}' already exists", prepared.id)));
    }
    match prepared.origin {
        PreparedOrigin::FreshSeed => {
            let persona = Persona {
                id: prepared.id,
                label: prepared.label,
                seed: prepared.seed,
                seed_author: prepared.seed_author,
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "pending".into(),
                provider: provider.clone(),
            };
            let reference = store::write(db, "persona", &persona.id, 0, &persona, None)?;
            Ok(json!({
                "persona": reference.id,
                "reference": reference.handle(),
                "origin": persona.origin,
                "seed_author": persona.seed_author,
                "lifecycle": persona.lifecycle,
                "epoch": persona.epoch,
                "model": provider.model,
                "effort": provider.effort,
                "invited": false,
                "inference_performed": false,
            }))
        }
        PreparedOrigin::ImportedProse { source } => {
            let persona = Persona {
                id: prepared.id,
                label: prepared.label,
                seed: prepared.seed,
                seed_author: prepared.seed_author,
                origin: PersonaOrigin::ImportedProse {
                    source: source.clone(),
                },
                model: None,
                epoch: 0,
                lifecycle: "pending".into(),
                provider: provider.clone(),
            };
            let reference = store::write(db, "persona", &persona.id, 0, &persona, None)?;
            let import_event = store::event(
                db,
                "",
                operator,
                &persona.id,
                "import",
                &json!({
                    "imported": true,
                    "origin": "imported_prose",
                    "source": source,
                    "persona": persona.id,
                    "persona_reference": reference.handle(),
                    "seed_author": persona.seed_author,
                    "bio_retires_to_origin_archive_at_epoch_1": true,
                    "ghost_second_system_prompt": false,
                    "fresh_live_proof_required": true,
                    "backfilled_comparisons": false,
                }),
                None,
            )?;
            Ok(json!({
                "persona": reference.id,
                "reference": reference.handle(),
                "origin": persona.origin,
                "seed_author": persona.seed_author,
                "lifecycle": persona.lifecycle,
                "epoch": persona.epoch,
                "model": provider.model,
                "effort": provider.effort,
                "import_event": format!("experience:event-{import_event}@1"),
                "bio_retires_to_origin_archive_at_epoch_1": true,
                "ghost_second_system_prompt": false,
                "fresh_live_proof_required": true,
                "invited": false,
                "inference_performed": false,
            }))
        }
        PreparedOrigin::ImportedCompass { source, loaded } => {
            let digest = store::put(db, &loaded.package)?;
            if digest != loaded.package.digest().map_err(failure)? {
                return Err(failure("canonical model digest mismatch"));
            }
            let persona = Persona {
                id: prepared.id,
                label: prepared.label,
                seed: prepared.seed,
                seed_author: prepared.seed_author,
                origin: PersonaOrigin::ImportedCompass {
                    package_digest: digest.clone(),
                    source: source.clone(),
                },
                model: Some(digest.clone()),
                epoch: 1,
                lifecycle: "active".into(),
                provider: provider.clone(),
            };
            let reference = store::write(db, "persona", &persona.id, 0, &persona, None)?;
            let mut import_body = json!({
                "imported": true,
                "origin": "imported_compass",
                "source": source,
                "persona": persona.id,
                "persona_reference": reference.handle(),
                "seed_author": persona.seed_author,
                "original_owner": loaded.original_owner,
                "owner_rebound": loaded.owner_rebound,
                "original_wrapper_digest": loaded.original_wrapper_digest,
                "original_predecessor": loaded.original_predecessor,
                "wrapper_digest": digest,
                "numerical_digest": loaded.numerical_digest,
                "model_object": format!("object:{digest}"),
                "epoch": 1,
                "fresh_live_proof_required": true,
                "backfilled_comparisons": false,
            });
            if let Some(vault_epoch) = prepared.vault_epoch {
                import_body["vault_epoch"] = json!(vault_epoch);
            }
            let import_event = store::event(
                db,
                "",
                operator,
                &persona.id,
                "import",
                &import_body,
                None,
            )?;
            let import_event_handle = format!("experience:event-{import_event}@1");
            let adoption_record = super::adoption::AdoptionRecord {
                owner: persona.id.clone(),
                epoch: 1,
                transition: super::adoption::AdoptionTransition::InitialActivation,
                status: super::adoption::AdoptionStatus::ActiveUnderObservation,
                decision: import_event_handle.clone(),
                model_changed_event: import_event_handle.clone(),
                work: String::new(),
                identity: reference.handle(),
                wrapper_digest: digest.clone(),
                numerical_digest: loaded.numerical_digest.clone(),
                prior_wrapper_digest: None,
                prior_numerical_digest: None,
                numerical_change: None,
                candidate: None,
                development: None,
                assessment: None,
                reason: format!("Imported compass package from {source}"),
                inspected_evidence: vec![import_event_handle.clone()],
                follow_up_plan: None,
                restored_from_epoch: None,
                invalidated_contextual_evaluations: Vec::new(),
                status_updated_by: None,
                status_reason: None,
                status_evidence: Vec::new(),
                superseded_by_adoption: None,
                created_unix: now(),
            };
            let adoption_ref = super::adoption::record_switch(
                db,
                "",
                &adoption_record,
            )?;
            let mut out = json!({
                "persona": reference.id,
                "reference": reference.handle(),
                "origin": persona.origin,
                "label": persona.label,
                "seed_author": persona.seed_author,
                "lifecycle": persona.lifecycle,
                "epoch": persona.epoch,
                "wrapper_digest": digest,
                "numerical_digest": loaded.numerical_digest,
                "original_owner": loaded.original_owner,
                "owner_rebound": loaded.owner_rebound,
                "original_wrapper_digest": loaded.original_wrapper_digest,
                "model_object": format!("object:{digest}"),
                "model": provider.model,
                "effort": provider.effort,
                "import_event": import_event_handle,
                "adoption": adoption_ref.handle(),
                "fresh_live_proof_required": true,
                "backfilled_comparisons": false,
                "invited": false,
                "inference_performed": false,
            });
            if let Some(vault_epoch) = prepared.vault_epoch {
                out["vault_epoch"] = json!(vault_epoch);
            }
            Ok(out)
        }
    }
}

fn resolve_persona_provider(
    db: &rusqlite::Connection,
    provider_from: Option<&str>,
    provider_config: Option<&Path>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<crate::provider::DirectSettings> {
    let base = if let Some(path) = provider_config {
        let cfg: crate::provider::DirectSettings = read_json(path)?;
        cfg.validate()?;
        cfg
    } else if let Some(from_id) = provider_from.map(str::trim).filter(|s| !s.is_empty()) {
        let source: Persona = serde_json::from_value(store::required(db, "persona", from_id)?.body)?;
        source.provider
    } else {
        first_non_retired_persona(db)?.provider
    };
    let req_model = model.map(str::trim).filter(|s| !s.is_empty());
    let req_effort = effort.map(str::trim).filter(|s| !s.is_empty());
    let selected = match (req_model, req_effort) {
        (None, None) => base,
        (m, e) => base.selection(m.unwrap_or(&base.model), e.unwrap_or(&base.effort))?,
    };
    selected.validate()?;
    Ok(selected)
}

fn reconcile_uncertain(
    db: &rusqlite::Connection,
    operator: &str,
    invocation: Option<String>,
    outbox: Option<String>,
    outcome: &str,
    evidence: &str,
) -> Result<Value> {
    use rusqlite::OptionalExtension;

    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Err(failure(
            "Supply verbatim destination-check --evidence supporting this Lane C reconciliation",
        ));
    }
    let normalized_outcome = match outcome.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "confirmed_completed" | "completed" => "confirmed_completed",
        "confirmed_not_applied" | "not_applied" | "unattempted" => "confirmed_not_applied",
        "confirmed_failed" | "failed" => "confirmed_failed",
        "still_uncertain" | "uncertain" => "still_uncertain",
        other => {
            return Err(failure(format!(
                "Unknown Lane C reconciliation outcome '{other}'. Expected confirmed_completed, confirmed_not_applied, confirmed_failed, or still_uncertain."
            )));
        }
    };
    let inv_id = invocation
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let outbox_id = outbox
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    type OutboxReconcileRow = (String, i64, String, String, String, String, Option<String>);
    type InvocationReconcileRow = (String, String, String, Option<String>, Option<String>);

    match (inv_id, outbox_id) {
        (Some(_), Some(_)) => Err(failure("Specify either --invocation or --outbox, not both")),
        (None, None) => Err(failure(
            "Specify either --invocation or --outbox to reconcile a Lane C uncertain entry",
        )),
        (None, Some(effect_id)) => {
            let row: Option<OutboxReconcileRow> = db
                .query_row(
                    "SELECT invocation, ordinal, work, actor, operation, state, result FROM outbox WHERE id=?1",
                    [effect_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((call_id, ordinal, work, actor, op_digest, state, prior_result)) = row else {
                return Err(failure(format!("Unknown outbox effect '{effect_id}'")));
            };
            if state != "uncertain" {
                return Err(failure(format!(
                    "Outbox effect '{effect_id}' is in state '{state}', not 'uncertain'"
                )));
            }
            let op_tool = store::object::<Operation>(db, &op_digest)
                .ok()
                .map(|op| op.tool);
            let new_state = match normalized_outcome {
                "confirmed_completed" => "reconciled_completed",
                "confirmed_not_applied" => "reconciled_not_applied",
                "confirmed_failed" => "reconciled_failed",
                "still_uncertain" => "uncertain",
                _ => unreachable!(),
            };
            let reconciled_at = now();
            let record_body = json!({
                "lane": "lane_c",
                "target_kind": "outbox",
                "outbox": effect_id,
                "invocation": call_id,
                "ordinal": ordinal,
                "work": work,
                "actor": actor,
                "operation": format!("object:{op_digest}"),
                "tool": op_tool,
                "operator": operator,
                "prior_state": state,
                "new_state": new_state,
                "prior_result": prior_result.map(|d| format!("object:{d}")),
                "outcome": normalized_outcome,
                "evidence": evidence,
                "reconciled_at_unix": reconciled_at,
                "row_deleted": false,
                "automatic_retry": false,
                "stopped_participations_resumed": false,
                "controls_lifted": false,
            });
            let record_ref = store::write(
                db,
                "lane_c_reconciliation",
                &id("reconcile")?,
                0,
                &record_body,
                None,
            )?;
            if new_state != "uncertain" {
                let result_digest = store::put(db, &record_body)?;
                let changed = db.execute(
                    "UPDATE outbox SET state=?2, result=COALESCE(result, ?3) WHERE id=?1 AND state='uncertain'",
                    rusqlite::params![effect_id, new_state, result_digest],
                )?;
                if changed != 1 {
                    return Err(failure(format!(
                        "Outbox effect '{effect_id}' changed concurrently during reconciliation"
                    )));
                }
                store::clear_outbox_claims_for(db, effect_id)?;
            }
            let mut event_payload = record_body;
            event_payload["record"] = json!(record_ref.handle());
            let event_seq = store::event(
                db,
                &work,
                operator,
                &actor,
                "uncertain_reconciled",
                &event_payload,
                Some(&call_id),
            )?;
            event_payload["event"] = json!(format!("experience:event-{event_seq}@1"));
            Ok(event_payload)
        }
        (Some(call_id), None) => {
            let row: Option<InvocationReconcileRow> = db
                .query_row(
                    "SELECT work, actor, state, response, receipt FROM invocations WHERE id=?1",
                    [call_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((work, actor, state, response, receipt)) = row else {
                return Err(failure(format!("Unknown invocation '{call_id}'")));
            };
            if state != "uncertain" {
                return Err(failure(format!(
                    "Invocation '{call_id}' is in state '{state}', not 'uncertain'"
                )));
            }
            // Transition reconciled uncertain invocations to `interrupted` (compatible with
            // accounting/receipt verification without fabricating an accepted decision or
            // deleting the invocation row). Keep `uncertain` when disposition is `still_uncertain`.
            let new_state = if normalized_outcome == "still_uncertain" {
                "uncertain"
            } else {
                "interrupted"
            };
            let reconciled_at = now();
            let record_body = json!({
                "lane": "lane_c",
                "target_kind": "invocation",
                "invocation": call_id,
                "work": work,
                "actor": actor,
                "operator": operator,
                "prior_state": state,
                "new_state": new_state,
                "prior_response": response.map(|d| format!("object:{d}")),
                "prior_receipt": receipt.map(|d| format!("object:{d}")),
                "outcome": normalized_outcome,
                "evidence": evidence,
                "reconciled_at_unix": reconciled_at,
                "row_deleted": false,
                "decision_fabricated": false,
                "remote_charges_assumed_zero": false,
                "automatic_retry": false,
                "stopped_participations_resumed": false,
                "controls_lifted": false,
            });
            let record_ref = store::write(
                db,
                "lane_c_reconciliation",
                &id("reconcile")?,
                0,
                &record_body,
                None,
            )?;
            if new_state != "uncertain" {
                let changed = db.execute(
                    "UPDATE invocations SET state=?2, updated=?3 WHERE id=?1 AND state='uncertain'",
                    rusqlite::params![call_id, new_state, reconciled_at],
                )?;
                if changed != 1 {
                    return Err(failure(format!(
                        "Invocation '{call_id}' changed concurrently during reconciliation"
                    )));
                }
            }
            let mut event_payload = record_body;
            event_payload["record"] = json!(record_ref.handle());
            let event_seq = store::event(
                db,
                &work,
                operator,
                &actor,
                "uncertain_reconciled",
                &event_payload,
                Some(call_id),
            )?;
            event_payload["event"] = json!(format!("experience:event-{event_seq}@1"));
            Ok(event_payload)
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionModelOverride {
    pub personas: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub reason: String,
}

pub async fn execute(root: &Path, operator: &str, command: Command) -> Result<Value> {
    execute_with_request(root, operator, command, None).await
}

fn merge_connect_overrides(
    model: Option<String>,
    effort: Option<String>,
    overrides: Option<&ConnectionModelOverride>,
    default_reason: &str,
) -> Option<ConnectionModelOverride> {
    let cmd_model = model
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let cmd_effort = effort
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match overrides {
        Some(ov) => Some(ConnectionModelOverride {
            personas: ov.personas.clone(),
            model: ov.model.clone().or(cmd_model),
            effort: ov.effort.clone().or(cmd_effort),
            reason: ov.reason.clone(),
        }),
        None if cmd_model.is_some() || cmd_effort.is_some() => Some(ConnectionModelOverride {
            personas: Vec::new(),
            model: cmd_model,
            effort: cmd_effort,
            reason: default_reason.to_owned(),
        }),
        None => None,
    }
}

pub async fn execute_connection_with_overrides(
    root: &Path,
    operator: &str,
    command: Command,
    request_key: Option<&str>,
    overrides: Option<&ConnectionModelOverride>,
) -> Result<Value> {
    if operator.trim().is_empty() {
        return Err(failure("An operator name is required for attribution"));
    }
    match command {
        Command::ConnectCodex(route) => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::Codex(route),
                overrides,
            )
            .await
        }
        Command::ConnectPlatform { platform_key_file } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::PlatformKeyFile(platform_key_file),
                overrides,
            )
            .await
        }
        Command::ConnectOpenRouter {
            openrouter_key_file,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::OpenRouterKeyFile(openrouter_key_file),
                overrides,
            )
            .await
        }
        Command::ConnectAnthropic {
            anthropic_key_file,
            model,
            effort,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            let effective = merge_connect_overrides(model, effort, overrides, "connect-anthropic");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::AnthropicKeyFile(anthropic_key_file),
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectGemini {
            gemini_key_file,
            model,
            effort,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            let effective = merge_connect_overrides(model, effort, overrides, "connect-gemini");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::GeminiKeyFile(gemini_key_file),
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectRemote {
            endpoint,
            key_file,
            model,
            effort,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            let route_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let effective = merge_connect_overrides(model, effort, overrides, "connect-remote");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::RemoteEndpoint {
                    config: runner::WorkspaceRemoteEndpointConfig {
                        endpoint_base: endpoint,
                        key_file,
                        api_key_env: None,
                        custom_headers: Default::default(),
                    },
                    model: route_model,
                },
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectLocalLlm {
            endpoint,
            model,
            hf_repo,
            hf_file,
            auto_start,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            connect_local_llm(
                root,
                operator,
                endpoint,
                model,
                hf_repo,
                hf_file,
                auto_start,
                overrides,
            )
            .await
        }
        Command::ConnectColab {
            endpoint,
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
            auto_start,
            auto_stop_on_exit,
            strict_accelerator,
        } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            connect_colab(
                root,
                operator,
                endpoint,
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
                auto_start,
                auto_stop_on_exit,
                strict_accelerator,
                overrides,
            )
            .await
        }
        Command::ConnectAcp { agent, model } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            super::connection::connect_acp(root, operator, agent, model, overrides).await
        }
        Command::ConnectProviderConfig { provider_config } => {
            if request_key.is_some() {
                return Err(failure(
                    "--request-id applies to operator actions, workspace init, and portable command runs",
                ));
            }
            let settings: crate::provider::DirectSettings = read_json(&provider_config)?;
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::ProviderConfig(Box::new(settings)),
                overrides,
            )
            .await
        }
        other => execute_with_request(root, operator, other, request_key).await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_local_llm(
    root: &Path,
    operator: &str,
    endpoint: Option<String>,
    model: Option<String>,
    hf_repo: Option<String>,
    hf_file: Option<String>,
    auto_start: bool,
    overrides: Option<&ConnectionModelOverride>,
) -> Result<Value> {
    // Validate workspace ownership, reconcile any interrupted orphan invocations from
    // a prior crashed/stopped run under `RunnerLock`, and inspect existing config
    // BEFORE performing any model downloads or llama-server restarts.
    // Drop `store` before awaiting `ensure_model_running`, while keeping `lock`
    // (`RunnerLock`) alive so no concurrent runner can enter a TOCTOU gap.
    let (store_root, lock, existing_cfg, first_persona) = {
        let mut store = Store::open(root)?;
        let lock = runner::RunnerLock::acquire(&store.root)?;
        runner::recover_orphans(&mut store, &lock)?;
        let existing_cfg: Config =
            serde_json::from_value(store::required(&store.db, "config", "runtime")?.body)?;
        let first_persona = first_non_retired_persona(&store.db)?;
        (store.root.clone(), lock, existing_cfg, first_persona)
    };
    let prior_local = existing_cfg.local_llm.as_ref();
    let req_endpoint = endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut endpoint_base = crate::local_llm::normalize_loopback_endpoint_base(
        req_endpoint
            .or_else(|| prior_local.map(|p| p.endpoint_base.as_str()))
            .unwrap_or("http://127.0.0.1:18080/v1"),
    )
    .map_err(failure)?;
    let req_model = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let req_repo = hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let req_file = hf_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let validated = validate_and_normalize_local_cfg(
        crate::local_llm::WorkspaceLocalLlmConfig {
            endpoint_base: endpoint_base.clone(),
            hf_repo: req_repo.clone(),
            hf_file: req_file.clone(),
        },
    )?;
    let mut chosen_model = req_model;
    let mut chosen_repo = validated.hf_repo.clone();
    let mut chosen_file = validated.hf_file.clone();

    if auto_start {
        let hw = tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect)
            .await
            .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
        let (seed_model, seed_repo, seed_file) =
            if chosen_model.is_none()
                && chosen_repo.is_none()
                && chosen_file.is_none()
                && first_persona.provider.mode == crate::provider::AccessMode::LocalLlm
            {
                if let Some(prev) = prior_local {
                    if prev.hf_repo.is_some() && prev.hf_file.is_some() {
                        (
                            Some(first_persona.provider.model.as_str()),
                            prev.hf_repo.as_deref(),
                            prev.hf_file.as_deref(),
                        )
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                }
            } else {
                (
                    chosen_model.as_deref(),
                    chosen_repo.as_deref(),
                    chosen_file.as_deref(),
                )
            };
        let spec = resolve_local_model_spec(&hw, seed_model, seed_repo, seed_file).await?;
        crate::provider::DirectSettings::local_llm(
            &endpoint_base,
            spec.model_id.trim(),
            "default",
        )?;
        let port = endpoint_port(&endpoint_base);
        let (cancel, cancel_guard) = SignalCancelGuard::spawn();
        let state = crate::local_llm::ensure_model_running(
            &spec,
            &hw,
            port,
            &|p| {
                eprintln!(
                    "{}",
                    json!({"event":"local_llm_setup","phase":p.phase,"message":p.message})
                );
            },
            Some(cancel),
        )
        .await;
        cancel_guard.finish().await;
        let state = state.map_err(failure)?;
        endpoint_base = state.endpoint_base;
        chosen_model = Some(state.model_id);
        chosen_repo = Some(state.hf_repo);
        chosen_file = Some(state.hf_file);
    } else if let (Some(repo), Some(file)) = (chosen_repo.as_deref(), chosen_file.as_deref()) {
        let spec = resolve_explicit_hf_pair(chosen_model.as_deref(), repo, file);
        chosen_model = Some(spec.model_id);
        chosen_repo = Some(spec.hf_repo);
        chosen_file = Some(spec.hf_file);
    } else if let Some(sel) = chosen_model.clone() {
        if sel.eq_ignore_ascii_case("auto") {
            let hw =
                tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect)
                    .await
                    .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
            let spec = resolve_local_model_spec(&hw, Some("auto"), None, None).await?;
            chosen_model = Some(spec.model_id);
            chosen_repo = Some(spec.hf_repo);
            chosen_file = Some(spec.hf_file);
        } else if let Some(spec) = find_curated_matching_quant(&sel) {
            chosen_model = Some(spec.model_id);
            chosen_repo = Some(spec.hf_repo);
            chosen_file = Some(spec.hf_file);
        } else if let Some(state) = crate::local_llm::load_live_server_state()
            .filter(|s| {
                crate::local_llm::endpoint_matches_managed(s, &endpoint_base)
                    && s.model_id.eq_ignore_ascii_case(&sel)
            })
        {
            chosen_model = Some(state.model_id);
            chosen_repo = Some(state.hf_repo);
            chosen_file = Some(state.hf_file);
        } else if let Some(prev) = prior_local.filter(|p| {
            first_persona.provider.model.eq_ignore_ascii_case(&sel)
                && crate::local_llm::normalize_loopback_endpoint_base(&p.endpoint_base)
                    .ok()
                    .as_deref()
                    == Some(endpoint_base.as_str())
        }) {
            chosen_repo = prev.hf_repo.clone();
            chosen_file = prev.hf_file.clone();
        }
    } else if let Some(prev) = prior_local {
        // Endpoint-only update: preserve saved HF repo/file metadata.
        chosen_repo = prev.hf_repo.clone();
        chosen_file = prev.hf_file.clone();
    } else if let Some(state) = crate::local_llm::load_live_server_state()
        .filter(|s| crate::local_llm::endpoint_matches_managed(s, &endpoint_base))
    {
        chosen_model = Some(state.model_id);
        chosen_repo = Some(state.hf_repo);
        chosen_file = Some(state.hf_file);
    }

    let cfg = validate_and_normalize_local_cfg(
        crate::local_llm::WorkspaceLocalLlmConfig {
            endpoint_base,
            hf_repo: chosen_repo,
            hf_file: chosen_file,
        },
    )?;
    let mut store = Store::open(&store_root)?;
    super::connection::change_with_lock(
        &store_root,
        &mut store,
        &lock,
        operator,
        super::connection::Route::LocalLlm {
            config: cfg,
            model: chosen_model,
        },
        overrides,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn connect_colab(
    root: &Path,
    operator: &str,
    endpoint: Option<String>,
    model: Option<String>,
    gpu: Option<String>,
    tpu: Option<String>,
    high_mem: bool,
    engine: Option<String>,
    auth_mode: Option<String>,
    session: Option<String>,
    colab_bin: Option<String>,
    hf_repo: Option<String>,
    hf_file: Option<String>,
    auto_start: bool,
    auto_stop_on_exit: Option<bool>,
    strict_accelerator: bool,
    overrides: Option<&ConnectionModelOverride>,
) -> Result<Value> {
    use crate::colab_cli::accelerators::{ColabAccelerator, ColabAuthMode, ColabServingEngine};
    // Validate workspace ownership, reconcile any interrupted orphan invocations from
    // a prior crashed/stopped run under `RunnerLock`, and inspect existing config
    // BEFORE provisioning any Colab VM or restarting the remote server.
    // Drop `store` before awaiting `ensure_colab_running`, keeping `lock` alive.
    let (store_root, lock, existing_cfg, first_persona) = {
        let mut store = Store::open(root)?;
        let lock = runner::RunnerLock::acquire(&store.root)?;
        runner::recover_orphans(&mut store, &lock)?;
        let existing_cfg: Config =
            serde_json::from_value(store::required(&store.db, "config", "runtime")?.body)?;
        let first_persona = first_non_retired_persona(&store.db)?;
        (store.root.clone(), lock, existing_cfg, first_persona)
    };

    let prior_colab = existing_cfg.colab_cli.as_ref();
    let req_endpoint = endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let default_ep = crate::colab_cli::runtime::default_endpoint_base(
        crate::colab_cli::DEFAULT_COLAB_CLI_PORT,
    );
    let mut endpoint_base = crate::colab_cli::normalize_colab_endpoint_base(
        req_endpoint
            .or_else(|| prior_colab.map(|p| p.endpoint_base.as_str()))
            .unwrap_or(&default_ep),
    )
    .map_err(failure)?;

    let live_on_endpoint = crate::colab_cli::runtime::load_live_colab_state()
        .filter(|s| crate::colab_cli::runtime::endpoint_matches_managed(s, &endpoint_base));

    let accel_explicit = gpu.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
        || tpu.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
    let high_mem_explicit = high_mem;
    let engine_explicit = engine
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let parsed_req_engine = if engine_explicit {
        Some(parse_colab_engine(engine.as_deref())?)
    } else {
        None
    };

    let mut accelerator = if accel_explicit {
        parse_colab_accelerator(gpu.as_deref(), tpu.as_deref())?
    } else if let Some(prev) = prior_colab {
        prev.accelerator
    } else if let Some(live) = live_on_endpoint.as_ref().filter(|l| {
        (!high_mem_explicit || l.high_mem)
            && parsed_req_engine
                .is_none_or(|e| e == ColabServingEngine::Auto || l.engine == e)
    }) {
        live.accelerator
    } else {
        ColabAccelerator::T4
    };

    let mut effective_high_mem = if high_mem {
        accelerator.supports_high_mem()
    } else if !accel_explicit {
        prior_colab
            .map(|p| p.high_mem && accelerator.supports_high_mem())
            .or_else(|| {
                live_on_endpoint
                    .as_ref()
                    .filter(|l| {
                        l.accelerator == accelerator
                            && parsed_req_engine
                                .is_none_or(|e| e == ColabServingEngine::Auto || l.engine == e)
                    })
                    .map(|l| l.high_mem && accelerator.supports_high_mem())
            })
            .unwrap_or(false)
    } else {
        false
    };

    let mut selected_engine = if let Some(req_eng) = parsed_req_engine {
        req_eng
    } else if let Some(prev) = prior_colab {
        if same_accelerator_class(prev.accelerator, accelerator)
            && prev.engine.supports_accelerator(accelerator)
        {
            prev.engine
        } else {
            ColabServingEngine::Auto
        }
    } else if let Some(live) = live_on_endpoint.as_ref().filter(|l| {
        l.accelerator == accelerator
            && l.high_mem == effective_high_mem
            && l.engine.supports_accelerator(accelerator)
    }) {
        live.engine
    } else {
        ColabServingEngine::Auto
    };
    if !selected_engine.supports_accelerator(accelerator) {
        return Err(failure(format!(
            "Serving engine '{}' does not support Google Colab {}.",
            selected_engine.label(),
            accelerator.display_label(effective_high_mem)
        )));
    }

    let live_matching = live_on_endpoint.filter(|s| {
        live_colab_state_compatible(
            s,
            accel_explicit || prior_colab.is_some(),
            accelerator,
            high_mem_explicit || prior_colab.is_some(),
            effective_high_mem,
            engine_explicit || prior_colab.is_some(),
            selected_engine,
        )
    });

    let selected_auth_mode = if auth_mode
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        parse_colab_auth_mode(auth_mode.as_deref())?
    } else if let Some(prev) = prior_colab {
        prev.auth_mode
    } else if let Some(live) = &live_matching {
        live.auth_mode
    } else {
        ColabAuthMode::OAuth2
    };

    let mut session_name = session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| prior_colab.and_then(|p| p.session_name.clone()))
        .or_else(|| live_matching.as_ref().map(|l| l.colab_session_name.clone()));
    if let Some(name) = session_name.as_deref() {
        crate::colab_cli::cli_bridge::validate_session_name(name).map_err(failure)?;
    }
    let colab_binary = match colab_bin.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => prior_colab.and_then(|p| p.colab_binary.clone()),
    };
    let effective_auto_stop_on_exit = auto_stop_on_exit
        .or_else(|| prior_colab.map(|p| p.auto_stop_on_exit))
        .unwrap_or(true);
    let effective_allow_low_tier_fallback = !strict_accelerator;

    let req_model = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let req_repo = hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let req_file = hf_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if req_file.is_some() && req_repo.is_none() {
        return Err(failure(
            "Supply --hf-repo together with --hf-file.",
        ));
    }
    if let Some(repo) = req_repo.as_deref() {
        if (selected_engine == ColabServingEngine::Ollama
            || (selected_engine == ColabServingEngine::Auto
                && crate::colab_cli::looks_like_ollama_tag(repo)))
            && req_file.is_none()
        {
            validate_ollama_model_tag(repo).map_err(failure)?;
        } else {
            crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
        }
    }
    if let Some(file) = req_file.as_deref() {
        crate::local_llm::catalog::validate_hf_file(file).map_err(failure)?;
    }

    let prior_compatible = prior_colab.is_some_and(|prev| {
        prior_colab_model_compatible(
            prev,
            &first_persona.provider.model,
            accelerator,
            selected_engine,
        )
    });

    let mut chosen_model = req_model;
    let mut chosen_repo = req_repo;
    let mut chosen_file = req_file;

    if auto_start {
        let (seed_model, seed_repo, seed_file) = if chosen_model.is_none()
            && chosen_repo.is_none()
            && chosen_file.is_none()
            && first_persona.provider.mode == crate::provider::AccessMode::ColabCli
            && prior_compatible
        {
            if let Some(prev) = prior_colab.filter(|p| {
                p.hf_repo.is_some()
                    || p.engine == ColabServingEngine::Ollama
                    || (p.engine == ColabServingEngine::Auto
                        && p.hf_file.is_none()
                        && crate::colab_cli::looks_like_ollama_tag(&first_persona.provider.model))
            }) {
                (
                    Some(first_persona.provider.model.as_str()),
                    prev.hf_repo.as_deref(),
                    prev.hf_file.as_deref(),
                )
            } else {
                (None, None, None)
            }
        } else {
            (
                chosen_model.as_deref(),
                chosen_repo.as_deref(),
                chosen_file.as_deref(),
            )
        };
        let (resolved_model, resolved_repo, resolved_file) = resolve_colab_model_choice(
            accelerator,
            effective_high_mem,
            selected_engine,
            seed_model,
            seed_repo,
            seed_file,
            Some(&endpoint_base),
            true,
        )
        .await?;
        crate::provider::DirectSettings::colab_cli(
            &endpoint_base,
            resolved_model.trim(),
            "default",
        )?;
        let port = colab_endpoint_port(&endpoint_base);
        let req = crate::colab_cli::runtime::ColabStartRequest {
            model_id: resolved_model,
            hf_repo: resolved_repo,
            hf_file: resolved_file,
            accelerator,
            high_mem: effective_high_mem,
            engine: selected_engine,
            auth_mode: selected_auth_mode,
            session_name: session_name
                .clone()
                .unwrap_or_else(|| crate::colab_cli::DEFAULT_COLAB_SESSION_NAME.to_owned()),
            colab_binary: colab_binary.clone(),
            port,
            auto_stop_on_exit: effective_auto_stop_on_exit,
            allow_low_tier_fallback: effective_allow_low_tier_fallback,
            allow_fallback_model_reselect: true,
        };
        let (cancel, cancel_guard) = SignalCancelGuard::spawn();
        let state = crate::colab_cli::runtime::ensure_colab_running(
            &req,
            move |p| {
                eprintln!(
                    "{}",
                    json!({
                        "event": "colab_setup",
                        "stage": p.stage,
                        "message": p.message,
                        "pct": p.pct,
                        "detail": p.detail,
                    })
                );
            },
            cancel,
        )
        .await;
        cancel_guard.finish().await;
        let state = state.map_err(failure)?;
        endpoint_base = state.endpoint_base;
        chosen_model = Some(state.model_id);
        chosen_repo = (!state.hf_repo.trim().is_empty()).then_some(state.hf_repo);
        chosen_file = state.hf_file.filter(|f| !f.trim().is_empty());
        accelerator = state.accelerator;
        effective_high_mem = state.high_mem;
        selected_engine = state.engine;
        session_name = Some(state.colab_session_name);
    } else if chosen_repo.is_some() || chosen_model.is_some() {
        let (resolved_model, resolved_repo, resolved_file) = resolve_colab_model_choice(
            accelerator,
            effective_high_mem,
            selected_engine,
            chosen_model.as_deref(),
            chosen_repo.as_deref(),
            chosen_file.as_deref(),
            Some(&endpoint_base),
            false,
        )
        .await?;
        chosen_model = Some(resolved_model);
        chosen_repo = resolved_repo;
        chosen_file = resolved_file;
        if chosen_repo.is_none() && prior_compatible {
            if let Some(prev) = prior_colab.filter(|p| {
                chosen_model
                    .as_deref()
                    .is_some_and(|m| first_persona.provider.model.eq_ignore_ascii_case(m))
                    && crate::colab_cli::normalize_colab_endpoint_base(&p.endpoint_base)
                        .ok()
                        .as_deref()
                        == Some(endpoint_base.as_str())
            }) {
                chosen_repo = prev.hf_repo.clone();
                chosen_file = prev.hf_file.clone();
            }
        }
    } else if let Some(prev) = prior_colab.filter(|_| prior_compatible) {
        // Endpoint/settings-only update on an existing compatible Colab workspace: preserve saved HF metadata.
        chosen_repo = prev.hf_repo.clone();
        chosen_file = prev.hf_file.clone();
    } else if let Some(live) = live_matching {
        chosen_model = Some(live.model_id);
        chosen_repo = (!live.hf_repo.trim().is_empty()).then_some(live.hf_repo);
        chosen_file = live.hf_file.filter(|f| !f.trim().is_empty());
        if (!engine_explicit || selected_engine == ColabServingEngine::Auto)
            && live.engine.supports_accelerator(accelerator)
        {
            selected_engine = live.engine;
        }
    } else {
        let probed = race_with_signal(
            crate::colab_cli::runtime::probe_colab_server(&endpoint_base),
            "probing Google Colab server",
        )
        .await?;
        if probed.healthy {
            match probed.managed_state {
                Some(st) => {
                    if live_colab_state_compatible(
                        &st,
                        accel_explicit || prior_colab.is_some(),
                        accelerator,
                        high_mem_explicit || prior_colab.is_some(),
                        effective_high_mem,
                        engine_explicit || prior_colab.is_some(),
                        selected_engine,
                    ) {
                        if let Some(active) = probed
                            .active_model
                            .or_else(|| probed.served_models.into_iter().next())
                            .map(|m| m.trim().to_owned())
                            .filter(|m| !m.is_empty())
                        {
                            chosen_model = Some(active);
                        }
                        chosen_repo = (!st.hf_repo.trim().is_empty()).then_some(st.hf_repo);
                        chosen_file = st.hf_file.filter(|f| !f.trim().is_empty());
                        if (!engine_explicit || selected_engine == ColabServingEngine::Auto)
                            && st.engine.supports_accelerator(accelerator)
                        {
                            selected_engine = st.engine;
                        }
                    }
                }
                None => {
                    if let Some(active) = probed
                        .active_model
                        .or_else(|| probed.served_models.into_iter().next())
                        .map(|m| m.trim().to_owned())
                        .filter(|m| !m.is_empty())
                    {
                        chosen_model = Some(active);
                    }
                }
            }
        }
        if chosen_model.is_none()
            && (first_persona.provider.mode != crate::provider::AccessMode::ColabCli
                || !prior_compatible)
        {
            let (resolved_model, resolved_repo, resolved_file) = resolve_colab_model_choice(
                accelerator,
                effective_high_mem,
                selected_engine,
                None,
                None,
                None,
                Some(&endpoint_base),
                false,
            )
            .await?;
            chosen_model = Some(resolved_model);
            chosen_repo = resolved_repo;
            chosen_file = resolved_file;
        }
    }

    let cfg = validate_and_normalize_colab_cfg(crate::colab_cli::WorkspaceColabConfig {
        endpoint_base,
        accelerator,
        high_mem: effective_high_mem,
        engine: selected_engine,
        auth_mode: selected_auth_mode,
        session_name,
        colab_binary,
        hf_repo: chosen_repo,
        hf_file: chosen_file,
        auto_stop_on_exit: effective_auto_stop_on_exit,
        allow_low_tier_fallback: effective_allow_low_tier_fallback,
    })?;

    if let Some(sig) = crate::process_control::signal() {
        return Err(failure(format!(
            "Cancelled connecting Google Colab ({sig})."
        )));
    }

    let colab_endpoint_for_update = cfg.endpoint_base.clone();
    let mut store = Store::open(&store_root)?;
    let result = super::connection::change_with_lock(
        &store_root,
        &mut store,
        &lock,
        operator,
        super::connection::Route::ColabCli {
            endpoint_base: cfg.endpoint_base,
            accelerator: cfg.accelerator,
            high_mem: cfg.high_mem,
            engine: cfg.engine,
            auth_mode: cfg.auth_mode,
            session_name: cfg.session_name,
            colab_binary: cfg.colab_binary,
            hf_repo: cfg.hf_repo,
            hf_file: cfg.hf_file,
            auto_stop_on_exit: cfg.auto_stop_on_exit,
            allow_low_tier_fallback: cfg.allow_low_tier_fallback,
            model: chosen_model,
        },
        overrides,
    )
    .await?;
    if let Some(v) = auto_stop_on_exit {
        if crate::colab_cli::runtime::load_live_colab_state().is_some_and(|s| {
            crate::colab_cli::runtime::endpoint_matches_managed(&s, &colab_endpoint_for_update)
        }) {
            crate::colab_cli::update_live_auto_stop_on_exit(v);
        }
    }
    Ok(result)
}

pub(super) fn operator_request_address(operator: &str, key: &str) -> Result<String> {
    if key.trim().is_empty() { return Err(failure("Supply a nonblank operator request ID")); }
    Ok(crate::store::sha256_bytes(&serde_json::to_vec(&(operator, key))?))
}

pub fn is_mutation_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Request { .. }
            | Command::Social { .. }
            | Command::AddPersona { .. }
            | Command::Seed { .. }
            | Command::ImportProse { .. }
            | Command::ImportCompass { .. }
            | Command::ReconcileUncertain { .. }
            | Command::Invite { .. }
            | Command::RetirePersona { .. }
            | Command::Resume { .. }
            | Command::ResumeAll { .. }
            | Command::Message { .. }
            | Command::Amend { .. }
            | Command::PackageReview { .. }
            | Command::AssetFeedback { .. }
            | Command::Accept { .. }
            | Command::Control { .. }
            | Command::Configure { .. }
            | Command::ProposeAgreement { .. }
            | Command::AgreementPosition { .. }
            | Command::TaskRole { .. }
            | Command::Dissolve { .. }
            | Command::Reopen { .. }
            | Command::HumanRespond { .. }
            | Command::FinishRun { .. }
    )
}

pub fn execute_mutation_sync(
    root: &Path,
    operator: &str,
    mut command: Command,
    request_id: Option<&str>,
) -> Result<Value> {
    if operator.trim().is_empty() {
        return Err(failure("An operator name is required for attribution"));
    }
    if !is_mutation_command(&command) {
        return Err(failure("Expected a synchronous workspace mutation"));
    }
    match &mut command {
        Command::Request { files, .. }
        | Command::Social { files, .. }
        | Command::Amend { files, .. }
        | Command::Message { files, .. }
        | Command::HumanRespond { files, .. }
        | Command::PackageReview { files, .. } => files.capture_paths()?,
        _ => {}
    }
    if let Command::HumanRespond {
        note,
        files,
        field_report,
        ..
    } = &mut command
    {
        field_report.prepare(note, files)?;
    }
    let is_control = matches!(&command, Command::Control { .. });
    let mut store = Store::open(root)?;
    let result = store.transaction(|db| {
        let Some(key) = request_id else {
            return operator_action(root, db, operator, command);
        };
        let id = operator_request_address(operator, key)?;
        let mut intent = serde_json::to_value(&command)?;
        if let Some(obj) = intent.as_object_mut() {
            let mut bind_file_sha256 = |field: &str, path: &Path| -> Result<()> {
                let bytes = read_bounded_file(path, MAX_CLI_INPUT_FILE_BYTES, field)?;
                let digest = crate::store::sha256_bytes(&bytes);
                obj.insert(field.to_owned(), json!(digest));
                Ok(())
            };
            match &command {
                Command::Seed {
                    compass_package,
                    provider_config,
                    ..
                } => {
                    if let Some(path) = compass_package.as_deref() {
                        bind_file_sha256("compass_package_sha256", path)?;
                    }
                    if let Some(path) = provider_config.as_deref() {
                        bind_file_sha256("provider_config_sha256", path)?;
                    }
                }
                Command::ImportProse {
                    prose_file,
                    provider_config,
                    ..
                } => {
                    if let Some(path) = prose_file.as_deref() {
                        bind_file_sha256("prose_file_sha256", path)?;
                    }
                    if let Some(path) = provider_config.as_deref() {
                        bind_file_sha256("provider_config_sha256", path)?;
                    }
                }
                Command::ImportCompass {
                    package,
                    provider_config,
                    ..
                } => {
                    bind_file_sha256("package_sha256", package.as_path())?;
                    if let Some(path) = provider_config.as_deref() {
                        bind_file_sha256("provider_config_sha256", path)?;
                    }
                }
                _ => {}
            }
        }
        if let Some(previous) = store::head(db, "operator_request", &id)? {
            if previous.body["operator"] != operator
                || previous.body["request_id"] != key
                || previous.body["command"] != intent
            {
                return Err(failure(
                    "This operator request ID already names different content",
                ));
            }
            return Ok(previous.body["result"].clone());
        }
        let result = operator_action(root, db, operator, command)?;
        store::write(
            db,
            "operator_request",
            &id,
            0,
            &json!({"operator":operator,"request_id":key,"command":intent,"result":result}),
            None,
        )?;
        Ok(result)
    })?;
    if is_control {
        super::runner::notify_control_change(&store.root);
    } else {
        super::runner::notify_workspace_wakeup(&store.root);
    }
    Ok(result)
}

pub async fn execute_with_request(root: &Path, operator: &str, command: Command, request_id: Option<&str>) -> Result<Value> {
    if operator.trim().is_empty() { return Err(failure("An operator name is required for attribution")); }
    if is_mutation_command(&command) {
        return execute_mutation_sync(root, operator, command, request_id);
    }
    if request_id.is_some()
        && !matches!(&command, Command::RunCommand { .. } | Command::Init { .. })
    {
        return Err(failure(
            "--request-id applies to operator actions, workspace init, and portable command runs",
        ));
    }
    if request_id.is_some_and(|id|id.trim().is_empty()) {return Err(failure("Supply a nonblank operator request ID"));}
    let init_command_json = if request_id.is_some() && matches!(&command, Command::Init { .. }) {
        Some(serde_json::to_value(&command)?)
    } else {
        None
    };
    match command {
        Command::ResumePlan { work } => Ok(serde_json::to_value(super::membership::ResumePlan::inspect(root, &work)?)?),
        Command::ConnectCodex(route) =>
            super::connection::change(root, operator, super::connection::Route::Codex(route)).await,
        Command::ConnectPlatform { platform_key_file } =>
            super::connection::change(root, operator, super::connection::Route::PlatformKeyFile(platform_key_file)).await,
        Command::ConnectOpenRouter { openrouter_key_file } =>
            super::connection::change(root, operator, super::connection::Route::OpenRouterKeyFile(openrouter_key_file)).await,
        Command::ConnectAnthropic {
            anthropic_key_file,
            model,
            effort,
        } => {
            let effective = merge_connect_overrides(model, effort, None, "connect-anthropic");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::AnthropicKeyFile(anthropic_key_file),
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectGemini {
            gemini_key_file,
            model,
            effort,
        } => {
            let effective = merge_connect_overrides(model, effort, None, "connect-gemini");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::GeminiKeyFile(gemini_key_file),
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectRemote {
            endpoint,
            key_file,
            model,
            effort,
        } => {
            let route_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let effective = merge_connect_overrides(model, effort, None, "connect-remote");
            super::connection::change_with_overrides(
                root,
                operator,
                super::connection::Route::RemoteEndpoint {
                    config: runner::WorkspaceRemoteEndpointConfig {
                        endpoint_base: endpoint,
                        key_file,
                        api_key_env: None,
                        custom_headers: Default::default(),
                    },
                    model: route_model,
                },
                effective.as_ref(),
            )
            .await
        }
        Command::ConnectLocalLlm {
            endpoint,
            model,
            hf_repo,
            hf_file,
            auto_start,
        } => {
            connect_local_llm(
                root,
                operator,
                endpoint,
                model,
                hf_repo,
                hf_file,
                auto_start,
                None,
            )
            .await
        }
        Command::ConnectColab {
            endpoint,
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
            auto_start,
            auto_stop_on_exit,
            strict_accelerator,
        } => {
            connect_colab(
                root,
                operator,
                endpoint,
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
                auto_start,
                auto_stop_on_exit,
                strict_accelerator,
                None,
            )
            .await
        }
        Command::ConnectAcp { agent, model } => {
            super::connection::connect_acp(root, operator, agent, model, None).await
        }
        Command::ConnectProviderConfig { provider_config } => {
            let settings: crate::provider::DirectSettings = read_json(&provider_config)?;
            super::connection::change(
                root,
                operator,
                super::connection::Route::ProviderConfig(Box::new(settings)),
            )
            .await
        }
        Command::Manifest => {
            if root.join("neural.sqlite").is_file() {
                let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
                let db = store::open_inspection(&resolved)?;
                super::manifest::build(Some(&db), Some(&resolved))
            } else {
                let resolved = root.canonicalize().ok();
                super::manifest::build(None, resolved.as_deref().or(Some(root)))
            }
        }
        Command::EraseWorkspace { confirm, reason } => {
            if reason.trim().is_empty() {
                return Err(failure(
                    "Supply a nonblank --reason explaining why this local workspace is being erased",
                ));
            }
            if !confirm {
                return Err(failure(format!(
                    "Workspace erasure is irreversible and local-only (it cannot claw back external provider logs, exported copies, or shared working_directory files). Re-run with --confirm --reason \"...\" to erase local workspace state at '{}'.",
                    root.display()
                )));
            }
            let (root, operator) = (root.to_owned(), operator.to_owned());
            tokio::task::spawn_blocking(move || {
                let mut receipt = super::archive::erase_workspace(&root, reason.trim())?;
                if let Some(obj) = receipt.as_object_mut() {
                    obj.insert("operator".into(), json!(operator));
                    obj.insert("erased".into(), json!(true));
                }
                Ok(receipt)
            })
            .await?
        }
        Command::Export {
            directory,
            work,
            allow_secrets,
        } => Ok(serde_json::to_value(
            super::delivery_export::collection_with_options(
                root,
                &directory,
                work.as_deref(),
                None,
                allow_secrets,
            )?,
        )?),
        Command::ExportReviewFile {
            file,
            destination,
            allow_secrets,
        } => file.save_with_options(&store::open_inspection(root)?, &destination, allow_secrets),
        Command::AfterIssue(query)=>super::package_review::after_issue::inspect(&store::open_inspection(root)?, &query),
        Command::CompareIssuedZips { baseline_edition, baseline_file, edition, file, baseline_root, selected_root, inspection } => {
            let result = super::issued_zip::compare(&store::open_inspection(root)?, &baseline_edition, &baseline_file, &edition, &file, &baseline_root, &selected_root)?;
            match inspection {
                Some(ZipInspection::Locate { side, path, offset, page_size }) => {
                    let locations = result.contents.locate(&super::issued_zip::MemberAddress { side, path }, offset, page_size)?;
                    Ok(json!({"baseline":result.baseline,"selected":result.selected,"locations":locations}))
                }
                None => Ok(serde_json::to_value(result)?),
            }
        },
        Command::ExportPackage {
            reference,
            destination,
            current_request_digest,
            allow_secrets,
        } => super::human_requests::export_package_with_options(
            &export_snapshot(root, &reference, current_request_digest.as_deref())?,
            &reference,
            &destination,
            allow_secrets,
        ),
        Command::ExportDispatch {
            delivery,
            number,
            destination,
            packet,
            allow_secrets,
        } => {
            let export = if packet {
                super::human_requests::export_dispatch_packet_with_options
            } else {
                super::human_requests::export_dispatch_with_options
            };
            export(
                &store::open_inspection(root)?,
                &delivery,
                number,
                &destination,
                allow_secrets,
            )
        }
        Command::ExportHandoff {
            reference,
            destination,
            format,
            current_request_digest,
            allow_secrets,
        } => super::human_requests::export_handoff_with_options(
            &export_snapshot(root, &reference, current_request_digest.as_deref())?,
            &reference,
            &destination,
            format,
            allow_secrets,
        ),
        Command::LibraryFolder(query)=>super::discovery::folder(&store::open_inspection(root)?,&query),
        Command::ZipMembers(query)=>query.inspect(&store::open_inspection(root)?,None),
        Command::ReadZipText(query)=>query.inspect(&store::open_inspection(root)?,None),
        Command::Read{reference,start,end}=>context::read(&store::open_inspection(root)?,&reference,start,end),
        Command::CommandHistory(query)=>super::commands::history(&store::open_inspection(root)?,&query),
        Command::QuestionHistory{reference}=>super::question_history::inspect(&store::open_inspection(root)?,&reference),
        Command::TaskRoleReceipts{reference,before,page_size}=>super::task_roles::received(&store::open_inspection(root)?,&reference,before,page_size),
        Command::RejectedDecision{event}=>super::live::rejected_decision(&store::open_inspection(root)?,event),
        Command::MessageReceipt{event}=>super::live::message_receipt(&store::open_inspection(root)?,event),
        Command::PacketChanges{event}=>Ok(serde_json::to_value(super::human_requests::PacketChanges::at(&store::open_inspection(root)?,event)?)?),
        Command::ParticipationTerms{work,persona}=>super::live::participation_terms(&store::open_inspection(root)?,&work,&persona),
        Command::Find(query)=>super::discovery::find(&store::open_inspection(root)?,None,&query),
        Command::ReceivedBriefs{persona,query}=>Ok(serde_json::to_value(super::briefs::search(&store::open_inspection(root)?,&persona,&query)?)?),
        Command::VisualHistory{persona,query}=>Ok(serde_json::to_value(super::visual_history::search(&store::open_inspection(root)?,&persona,&query)?)?),
        Command::ExperienceSearch{persona,search}=>super::experience::search(&store::open_inspection(root)?,&persona,&search),
        Command::RecallChoice{persona,decision,event}=>super::experience::recall::read(&store::open_inspection(root)?,&persona,&decision,&event),
        Command::IntakeHistory{work,page}=>super::intake::inspect(&store::open_inspection(root)?,&work,&page),
        Command::Agreements{work,query}=>super::agreements::inspect(&store::open_inspection(root)?,&work,&super::relationships::Contact::operator(operator),&query),
        Command::Restore {
            archive,
            sha256,
            working_directory,
        } => {
            let (root, operator) = (root.to_owned(), operator.to_owned());
            tokio::task::spawn_blocking(move || {
                super::archive::restore(
                    &root,
                    &archive,
                    sha256.as_deref(),
                    working_directory.as_deref(),
                    &operator,
                )
            })
            .await?
        }
        Command::Init {
            seeds,
            working_directory,
            provider_config,
            platform_key_file,
            openrouter_key_file,
            anthropic_key_file,
            gemini_key_file,
            remote_endpoint,
            remote_key_file,
            local_llm,
            local_llm_endpoint,
            local_llm_hf_repo,
            local_llm_hf_file,
            local_llm_auto_setup,
            colab,
            colab_endpoint,
            colab_gpu,
            colab_tpu,
            colab_high_mem,
            colab_engine,
            colab_auth,
            colab_session,
            colab_bin,
            colab_hf_repo,
            colab_hf_file,
            colab_auto_setup,
            colab_no_auto_stop,
            colab_strict_accelerator,
            acp,
            acp_agent,
            codex_executable,
            host_home,
            codex_home,
            model,
            effort,
            reuse_vault,
            elastic_pools,
            routing_strategy,
            browser_budget_preset,
        } => {
            let parsed_routing_strategy = match routing_strategy.as_deref() {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(failure("--routing-strategy cannot be empty"));
                    }
                    Some(
                        <crate::fabric::RoutingStrategy as std::str::FromStr>::from_str(trimmed)
                            .map_err(|e| {
                                failure(format!("invalid --routing-strategy '{trimmed}': {e}"))
                            })?,
                    )
                }
                None => None,
            };
            let parsed_browser_budget_preset = match browser_budget_preset.as_deref() {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(failure("--browser-budget-preset cannot be empty"));
                    }
                    Some(
                        <crate::fabric::BrowserBudgetPreset as std::str::FromStr>::from_str(
                            trimmed,
                        )
                        .map_err(|e| {
                            failure(format!("invalid --browser-budget-preset '{trimmed}': {e}"))
                        })?,
                    )
                }
                None => None,
            };
            if remote_endpoint.as_deref().is_some_and(|s| s.trim().is_empty()) {
                return Err(failure("--remote-endpoint cannot be empty"));
            }
            if acp_agent.as_deref().is_some_and(|s| s.trim().is_empty()) {
                return Err(failure("--acp-agent cannot be empty"));
            }
            let acp_agent_clean = acp_agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let use_acp = acp || acp_agent_clean.is_some();
            if parsed_routing_strategy
                == Some(crate::fabric::RoutingStrategy::StrictZeroRetention)
                && (use_acp || codex_executable.is_some())
            {
                return Err(failure(
                    "Cannot combine --routing-strategy strict_zero_retention with consumer-plan --acp or --codex-executable routes",
                ));
            }
            let remote_endpoint_clean = remote_endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if remote_key_file.is_some() && remote_endpoint_clean.is_none() {
                return Err(failure(
                    "Supply --remote-endpoint together with --remote-key-file",
                ));
            }
            let selected_routes = usize::from(local_llm)
                + usize::from(colab)
                + usize::from(use_acp)
                + usize::from(codex_executable.is_some())
                + usize::from(openrouter_key_file.is_some())
                + usize::from(platform_key_file.is_some())
                + usize::from(anthropic_key_file.is_some())
                + usize::from(gemini_key_file.is_some())
                + usize::from(remote_endpoint_clean.is_some())
                + usize::from(provider_config.is_some());
            if selected_routes > 1 {
                return Err(failure(
                    "Select at most one provider route (--provider-config, --platform-key-file, --openrouter-key-file, --anthropic-key-file, --gemini-key-file, --remote-endpoint, --local-llm, --colab, --acp, or --codex-executable)",
                ));
            }
            if root.exists() && !root.is_dir() {
                return Err(failure(format!(
                    "State root '{}' exists and is not a directory",
                    root.display()
                )));
            }
            let seeds_bytes = read_bounded_file(&seeds, MAX_CLI_INPUT_FILE_BYTES, "seeds file")?;
            let seeds_sha256 = crate::store::sha256_bytes(&seeds_bytes);
            let parsed_seeds: Seeds = {
                let value = crate::files::parse_json_unique(&seeds_bytes)
                    .map_err(|e| failure(format!("JSON: {e}")))?;
                serde_json::from_value(value)?
            };
            if parsed_seeds.personas.is_empty() {
                return Err(failure("at least one persona seed is required"));
            }
            let provider_config_data = provider_config
                .as_ref()
                .map(|path| -> Result<(Vec<u8>, String)> {
                    let bytes =
                        read_bounded_file(path, MAX_CLI_INPUT_FILE_BYTES, "provider config file")?;
                    let digest = crate::store::sha256_bytes(&bytes);
                    Ok((bytes, digest))
                })
                .transpose()?;
            if root.join("neural.sqlite").exists() {
                if let (Some(key), Some(cmd_json)) = (request_id, init_command_json.as_ref()) {
                    // Check existing operator_request BEFORE touching the live mutable host vault,
                    // hashing only explicit file-backed compass packages from the caller's command.
                    let mut explicit_compass_digests =
                        std::collections::BTreeMap::<String, String>::new();
                    for seed in &parsed_seeds.personas {
                        if let Some(ref raw_path) = seed.compass_package {
                            let resolved_path =
                                resolve_compass_package_path(raw_path, Some(&seeds));
                            let loaded =
                                load_and_validate_compass(&resolved_path, Some(&seed.id))?;
                            explicit_compass_digests
                                .insert(seed.id.clone(), loaded.original_wrapper_digest);
                        }
                    }
                    let mut replay_intent = json!({
                        "command": cmd_json,
                        "seeds_sha256": seeds_sha256,
                        "compass_packages_sha256": explicit_compass_digests,
                    });
                    if let Some((_, ref digest)) = provider_config_data {
                        replay_intent["provider_config_sha256"] = json!(digest);
                    }
                    let address = operator_request_address(operator, key)?;
                    let db = store::open_inspection(root)?;
                    if let Some(previous) = store::head(&db, "operator_request", &address)? {
                        if previous.body["operator"] != operator
                            || previous.body["request_id"] != key
                            || previous.body["command"] != replay_intent
                        {
                            return Err(failure(
                                "This operator request ID already names different content",
                            ));
                        }
                        return Ok(previous.body["result"].clone());
                    }
                }
                return Err(failure(format!(
                    "Workspace already exists at '{}'",
                    root.display()
                )));
            }
            let mut seen = BTreeSet::new();
            let mut prepared_seeds = Vec::with_capacity(parsed_seeds.personas.len());
            let mut compass_digests = std::collections::BTreeMap::<String, String>::new();
            let mut reused_from_vault = Vec::<String>::new();
            for seed in parsed_seeds.personas {
                let prepared = prepare_seed(seed, operator, Some(&seeds), reuse_vault)?;
                if !seen.insert(prepared.id.clone()) {
                    return Err(failure("Each seed must have a distinct persona ID"));
                }
                if let PreparedOrigin::ImportedCompass {
                    ref source,
                    ref loaded,
                } = prepared.origin
                {
                    if prepared.reused_from_vault {
                        reused_from_vault.push(source.clone());
                    } else {
                        compass_digests
                            .insert(prepared.id.clone(), loaded.original_wrapper_digest.clone());
                    }
                }
                prepared_seeds.push(prepared);
            }
            let init_intent = init_command_json.map(|cmd_json| {
                let mut intent = json!({
                    "command": cmd_json,
                    "seeds_sha256": seeds_sha256,
                    "compass_packages_sha256": compass_digests,
                });
                if let Some((_, ref digest)) = provider_config_data {
                    intent["provider_config_sha256"] = json!(digest);
                }
                intent
            });
            let working_directory = working_directory.canonicalize()?;
            if !working_directory.is_dir() {
                return Err(failure("working directory must exist"));
            }
            let mut platform_key_file = platform_key_file
                .map(|p| super::platform_key::canonical(&p, &working_directory))
                .transpose()?;
            let mut openrouter_key_file = openrouter_key_file
                .map(|p| super::platform_key::canonical(&p, &working_directory))
                .transpose()?;
            let mut anthropic_key_file = anthropic_key_file
                .map(|p| super::platform_key::canonical(&p, &working_directory))
                .transpose()?;
            let mut gemini_key_file = gemini_key_file
                .map(|p| super::platform_key::canonical(&p, &working_directory))
                .transpose()?;
            let remote_key_file = remote_key_file
                .map(|p| super::platform_key::canonical(&p, &working_directory))
                .transpose()?;
            let mut remote_endpoint_cfg: Option<runner::WorkspaceRemoteEndpointConfig> = None;
            let mut acp_cli_cfg: Option<runner::WorkspaceAcpConfig> = None;
            let (provider, auth_route, local_llm_cfg, colab_cli_cfg) = if use_acp {
                let preferred = acp_agent_clean
                    .as_deref()
                    .filter(|s| !s.eq_ignore_ascii_case("auto"));
                let desc = crate::provider::acp::resolve_default_acp_brain_agent(preferred)
                    .ok_or_else(|| {
                        if let Some(req) = preferred {
                            failure(format!(
                                "ACP CLI agent '{req}' is not installed or does not support stdio ACP"
                            ))
                        } else {
                            failure(
                                "No installed stdio ACP CLI agent found in PATH (supported: opencode, antigravity, gemini_cli, claude-agent-acp, codex-acp)",
                            )
                        }
                    })?;
                let chosen_model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let model_str = chosen_model.as_deref().unwrap_or("default");
                let stored_agent = preferred.map(|_| desc.id.as_str()).unwrap_or("auto");
                let provider = crate::provider::DirectSettings::acp(stored_agent, model_str);
                acp_cli_cfg = Some(runner::WorkspaceAcpConfig {
                    agent: Some(stored_agent.to_owned()),
                    model: chosen_model,
                });
                (provider, None, None, None)
            } else if colab {
                use crate::colab_cli::accelerators::ColabServingEngine;
                let auto_stop_on_exit = !colab_no_auto_stop;
                let allow_low_tier_fallback = !colab_strict_accelerator;
                let mut accelerator =
                    parse_colab_accelerator(colab_gpu.as_deref(), colab_tpu.as_deref())?;
                let mut effective_high_mem = colab_high_mem && accelerator.supports_high_mem();
                let mut engine = parse_colab_engine(colab_engine.as_deref())?;
                if !engine.supports_accelerator(accelerator) {
                    return Err(failure(format!(
                        "Serving engine '{}' does not support Google Colab {}.",
                        engine.label(),
                        accelerator.display_label(effective_high_mem)
                    )));
                }
                let auth_mode = parse_colab_auth_mode(colab_auth.as_deref())?;
                let default_ep = crate::colab_cli::runtime::default_endpoint_base(
                    crate::colab_cli::DEFAULT_COLAB_CLI_PORT,
                );
                let mut endpoint_base = crate::colab_cli::normalize_colab_endpoint_base(
                    colab_endpoint
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&default_ep),
                )
                .map_err(failure)?;
                let mut session_name = colab_session
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if let Some(name) = session_name.as_deref() {
                    crate::colab_cli::cli_bridge::validate_session_name(name).map_err(failure)?;
                }
                let colab_binary = colab_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mut chosen_repo = colab_hf_repo
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mut chosen_file = colab_hf_file
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if chosen_file.is_some() && chosen_repo.is_none() {
                    return Err(failure(
                        "Supply --colab-hf-repo together with --colab-hf-file.",
                    ));
                }
                if let Some(repo) = chosen_repo.as_deref() {
                    if (engine == ColabServingEngine::Ollama
                        || (engine == ColabServingEngine::Auto
                            && crate::colab_cli::looks_like_ollama_tag(repo)))
                        && chosen_file.is_none()
                    {
                        validate_ollama_model_tag(repo).map_err(failure)?;
                    } else {
                        crate::local_llm::validate_hf_repo(repo).map_err(failure)?;
                    }
                }
                if let Some(file) = chosen_file.as_deref() {
                    crate::local_llm::catalog::validate_hf_file(file).map_err(failure)?;
                }
                let mut chosen_model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let effort_str = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();

                if colab_auto_setup {
                    let (resolved_model, resolved_repo, resolved_file) =
                        resolve_colab_model_choice(
                            accelerator,
                            effective_high_mem,
                            engine,
                            chosen_model.as_deref(),
                            chosen_repo.as_deref(),
                            chosen_file.as_deref(),
                            Some(&endpoint_base),
                            true,
                        )
                        .await?;
                    // Validate provider settings & all seed overrides before provisioning a Colab VM.
                    let trial_provider = crate::provider::DirectSettings::colab_cli(
                        &endpoint_base,
                        resolved_model.trim(),
                        &effort_str,
                    )?;
                    trial_provider.validate()?;
                    for seed in &prepared_seeds {
                        let _ = match (
                            seed.model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty()),
                            seed.effort
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty()),
                        ) {
                            (None, None) => trial_provider.clone(),
                            (m, e) => trial_provider.selection(
                                m.unwrap_or(&trial_provider.model),
                                e.unwrap_or(&trial_provider.effort),
                            )?,
                        };
                    }
                    let port = colab_endpoint_port(&endpoint_base);
                    let req = crate::colab_cli::runtime::ColabStartRequest {
                        model_id: resolved_model,
                        hf_repo: resolved_repo,
                        hf_file: resolved_file,
                        accelerator,
                        high_mem: effective_high_mem,
                        engine,
                        auth_mode,
                        session_name: session_name.clone().unwrap_or_else(|| {
                            crate::colab_cli::DEFAULT_COLAB_SESSION_NAME.to_owned()
                        }),
                        colab_binary: colab_binary.clone(),
                        port,
                        auto_stop_on_exit,
                        allow_low_tier_fallback,
                        allow_fallback_model_reselect: true,
                    };
                    let (cancel, cancel_guard) = SignalCancelGuard::spawn();
                    let state = crate::colab_cli::runtime::ensure_colab_running(
                        &req,
                        move |p| {
                            eprintln!(
                                "{}",
                                json!({
                                    "event": "colab_setup",
                                    "stage": p.stage,
                                    "message": p.message,
                                    "pct": p.pct,
                                    "detail": p.detail,
                                })
                            );
                        },
                        cancel,
                    )
                    .await;
                    cancel_guard.finish().await;
                    let state = state.map_err(failure)?;
                    endpoint_base = state.endpoint_base;
                    chosen_model = Some(state.model_id);
                    chosen_repo = (!state.hf_repo.trim().is_empty()).then_some(state.hf_repo);
                    chosen_file = state.hf_file.filter(|f| !f.trim().is_empty());
                    accelerator = state.accelerator;
                    effective_high_mem = state.high_mem;
                    engine = state.engine;
                    session_name = Some(state.colab_session_name);
                } else if chosen_model.is_none() && chosen_repo.is_none() {
                    let accel_explicit = colab_gpu
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty())
                        || colab_tpu
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty());
                    let high_mem_explicit = colab_high_mem;
                    let engine_explicit = colab_engine
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                    if let Some(state) = crate::colab_cli::runtime::load_live_colab_state()
                        .filter(|s| {
                            crate::colab_cli::runtime::endpoint_matches_managed(s, &endpoint_base)
                                && live_colab_state_compatible(
                                    s,
                                    accel_explicit,
                                    accelerator,
                                    high_mem_explicit,
                                    effective_high_mem,
                                    engine_explicit,
                                    engine,
                                )
                        })
                    {
                        chosen_model = Some(state.model_id);
                        chosen_repo = (!state.hf_repo.trim().is_empty()).then_some(state.hf_repo);
                        chosen_file = state.hf_file.filter(|f| !f.trim().is_empty());
                        if !accel_explicit {
                            accelerator = state.accelerator;
                            effective_high_mem = (colab_high_mem || state.high_mem)
                                && accelerator.supports_high_mem();
                        }
                        if (!engine_explicit || engine == ColabServingEngine::Auto)
                            && state.engine.supports_accelerator(accelerator)
                        {
                            engine = state.engine;
                        }
                        if session_name.is_none() {
                            session_name = Some(state.colab_session_name);
                        }
                    } else {
                        let probed = race_with_signal(
                            crate::colab_cli::runtime::probe_colab_server(&endpoint_base),
                            "probing Google Colab server",
                        )
                        .await?;
                        if probed.healthy {
                            match probed.managed_state {
                                Some(st) => {
                                    if live_colab_state_compatible(
                                        &st,
                                        accel_explicit,
                                        accelerator,
                                        high_mem_explicit,
                                        effective_high_mem,
                                        engine_explicit,
                                        engine,
                                    ) {
                                        chosen_model = probed
                                            .active_model
                                            .or_else(|| probed.served_models.into_iter().next())
                                            .map(|m| m.trim().to_owned())
                                            .filter(|m| !m.is_empty());
                                        chosen_repo =
                                            (!st.hf_repo.trim().is_empty()).then_some(st.hf_repo);
                                        chosen_file =
                                            st.hf_file.filter(|f| !f.trim().is_empty());
                                        if !accel_explicit {
                                            accelerator = st.accelerator;
                                            effective_high_mem = (colab_high_mem || st.high_mem)
                                                && accelerator.supports_high_mem();
                                        }
                                        if (!engine_explicit || engine == ColabServingEngine::Auto)
                                            && st.engine.supports_accelerator(accelerator)
                                        {
                                            engine = st.engine;
                                        }
                                        if session_name.is_none() {
                                            session_name = Some(st.colab_session_name);
                                        }
                                    }
                                }
                                None => {
                                    chosen_model = probed
                                        .active_model
                                        .or_else(|| probed.served_models.into_iter().next())
                                        .map(|m| m.trim().to_owned())
                                        .filter(|m| !m.is_empty());
                                }
                            }
                        }
                        if chosen_model.is_none() {
                            let (resolved_model, resolved_repo, resolved_file) =
                                resolve_colab_model_choice(
                                    accelerator,
                                    effective_high_mem,
                                    engine,
                                    None,
                                    None,
                                    None,
                                    Some(&endpoint_base),
                                    false,
                                )
                                .await?;
                            chosen_model = Some(resolved_model);
                            chosen_repo = resolved_repo;
                            chosen_file = resolved_file;
                        }
                    }
                } else {
                    let (resolved_model, resolved_repo, resolved_file) =
                        resolve_colab_model_choice(
                            accelerator,
                            effective_high_mem,
                            engine,
                            chosen_model.as_deref(),
                            chosen_repo.as_deref(),
                            chosen_file.as_deref(),
                            Some(&endpoint_base),
                            false,
                        )
                        .await?;
                    chosen_model = Some(resolved_model);
                    chosen_repo = resolved_repo;
                    chosen_file = resolved_file;
                }

                let model_str = required(chosen_model, "--model")?;
                let provider = crate::provider::DirectSettings::colab_cli(
                    &endpoint_base,
                    model_str.trim(),
                    effort_str.trim(),
                )?;
                let colab_cfg = validate_and_normalize_colab_cfg(
                    crate::colab_cli::WorkspaceColabConfig {
                        endpoint_base,
                        accelerator,
                        high_mem: effective_high_mem,
                        engine,
                        auth_mode,
                        session_name,
                        colab_binary,
                        hf_repo: chosen_repo,
                        hf_file: chosen_file,
                        auto_stop_on_exit,
                        allow_low_tier_fallback,
                    },
                )?;
                (provider, None, None, Some(colab_cfg))
            } else if local_llm {
                let mut endpoint_base = crate::local_llm::normalize_loopback_endpoint_base(
                    local_llm_endpoint
                        .as_deref()
                        .unwrap_or("http://127.0.0.1:18080/v1"),
                )
                .map_err(failure)?;
                let validated = validate_and_normalize_local_cfg(
                    crate::local_llm::WorkspaceLocalLlmConfig {
                        endpoint_base: endpoint_base.clone(),
                        hf_repo: local_llm_hf_repo,
                        hf_file: local_llm_hf_file,
                    },
                )?;
                let mut chosen_repo = validated.hf_repo.clone();
                let mut chosen_file = validated.hf_file.clone();
                let mut chosen_model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let effort_str = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                if local_llm_auto_setup {
                    let hw =
                        tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect)
                            .await
                            .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
                    let spec = resolve_local_model_spec(
                        &hw,
                        chosen_model.as_deref(),
                        chosen_repo.as_deref(),
                        chosen_file.as_deref(),
                    )
                    .await?;
                    // Validate provider settings & all seed overrides before downloading/launching llama-server.
                    let trial_provider = crate::provider::DirectSettings::local_llm(
                        &endpoint_base,
                        spec.model_id.trim(),
                        &effort_str,
                    )?;
                    trial_provider.validate()?;
                    for seed in &prepared_seeds {
                        let _ = match (
                            seed.model.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                            seed.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        ) {
                            (None, None) => trial_provider.clone(),
                            (m, e) => trial_provider.selection(
                                m.unwrap_or(&trial_provider.model),
                                e.unwrap_or(&trial_provider.effort),
                            )?,
                        };
                    }
                    let port = endpoint_port(&endpoint_base);
                    let (cancel, cancel_guard) = SignalCancelGuard::spawn();
                    let state = crate::local_llm::ensure_model_running(
                        &spec,
                        &hw,
                        port,
                        &|p| {
                            eprintln!(
                                "{}",
                                json!({"event":"local_llm_setup","phase":p.phase,"message":p.message})
                            );
                        },
                        Some(cancel),
                    )
                    .await;
                    cancel_guard.finish().await;
                    let state = state.map_err(failure)?;
                    endpoint_base = state.endpoint_base;
                    chosen_model = Some(state.model_id);
                    chosen_repo = Some(state.hf_repo);
                    chosen_file = Some(state.hf_file);
                } else if let (Some(repo), Some(file)) =
                    (chosen_repo.as_deref(), chosen_file.as_deref())
                {
                    let spec = resolve_explicit_hf_pair(chosen_model.as_deref(), repo, file);
                    chosen_model = Some(spec.model_id);
                    chosen_repo = Some(spec.hf_repo);
                    chosen_file = Some(spec.hf_file);
                } else if chosen_model.is_none() {
                    if let Some(state) = crate::local_llm::load_live_server_state()
                        .filter(|s| crate::local_llm::endpoint_matches_managed(s, &endpoint_base))
                    {
                        chosen_model = Some(state.model_id);
                        chosen_repo = Some(state.hf_repo);
                        chosen_file = Some(state.hf_file);
                    } else {
                        let hw = tokio::task::spawn_blocking(
                            crate::local_llm::LocalHardwareProfile::detect,
                        )
                        .await
                        .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
                        let spec = resolve_local_model_spec(&hw, None, None, None).await?;
                        chosen_model = Some(spec.model_id);
                        chosen_repo = Some(spec.hf_repo);
                        chosen_file = Some(spec.hf_file);
                    }
                } else if chosen_model
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("auto"))
                {
                    let hw =
                        tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect)
                            .await
                            .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
                    let spec = resolve_local_model_spec(&hw, Some("auto"), None, None).await?;
                    chosen_model = Some(spec.model_id);
                    chosen_repo = Some(spec.hf_repo);
                    chosen_file = Some(spec.hf_file);
                } else if let Some(sel) = chosen_model.clone() {
                    if let Some(spec) = find_curated_matching_quant(&sel) {
                        chosen_model = Some(spec.model_id);
                        chosen_repo = Some(spec.hf_repo);
                        chosen_file = Some(spec.hf_file);
                    } else if let Some(state) = crate::local_llm::load_live_server_state()
                        .filter(|s| {
                            crate::local_llm::endpoint_matches_managed(s, &endpoint_base)
                                && s.model_id.eq_ignore_ascii_case(&sel)
                        })
                    {
                        chosen_model = Some(state.model_id);
                        chosen_repo = Some(state.hf_repo);
                        chosen_file = Some(state.hf_file);
                    }
                }
                let model_str = required(chosen_model, "--model")?;
                let provider = crate::provider::DirectSettings::local_llm(
                    &endpoint_base,
                    model_str.trim(),
                    effort_str.trim(),
                )?;
                let local_cfg = validate_and_normalize_local_cfg(
                    crate::local_llm::WorkspaceLocalLlmConfig {
                        endpoint_base,
                        hf_repo: chosen_repo,
                        hf_file: chosen_file,
                    },
                )?;
                (provider, None, Some(local_cfg), None)
            } else if let Some(executable) = codex_executable {
                let resolved_host_home = match host_home {
                    Some(path) => path,
                    None => crate::platform::home_dir().ok_or_else(|| {
                        failure(
                            "--host-home could not be defaulted because HOME/USERPROFILE is unset; pass --host-home explicitly",
                        )
                    })?,
                };
                let resolved_codex_home = match codex_home {
                    Some(path) => path,
                    None => std::env::var_os("CODEX_HOME")
                        .filter(|v| !v.to_string_lossy().trim().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| resolved_host_home.join(".codex")),
                };
                let route = AuthRoute {
                    codex_executable: executable,
                    host_home: resolved_host_home,
                    codex_home: resolved_codex_home,
                }
                .canonical()?;
                let model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("gpt-5.4")
                    .to_owned();
                let effort = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("medium")
                    .to_owned();
                let provider = route.settings(&model, &effort)?;
                (provider, Some(route), None, None)
            } else if let Some(path) = &openrouter_key_file {
                let model = required(model, "--model")?;
                let effort = effort.unwrap_or_else(|| "default".to_owned());
                (
                    super::platform_key::settings_for_mode(
                        crate::provider::AccessMode::OpenRouterApiKey,
                        path,
                        model.trim(),
                        effort.trim(),
                    )?,
                    None,
                    None,
                    None,
                )
            } else if let Some(path) = &platform_key_file {
                let model = required(model, "--model")?;
                let effort = required(effort, "--effort")?;
                (
                    super::platform_key::settings(path, model.trim(), effort.trim())?,
                    None,
                    None,
                    None,
                )
            } else if let Some(path) = &anthropic_key_file {
                let model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("claude-sonnet-4-5")
                    .to_owned();
                let effort = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                (
                    super::platform_key::settings_for_mode(
                        crate::provider::AccessMode::AnthropicApiKey,
                        path,
                        &model,
                        &effort,
                    )?,
                    None,
                    None,
                    None,
                )
            } else if let Some(path) = &gemini_key_file {
                let model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("gemini-2.5-flash")
                    .to_owned();
                let effort = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                (
                    super::platform_key::settings_for_mode(
                        crate::provider::AccessMode::GeminiApiKey,
                        path,
                        &model,
                        &effort,
                    )?,
                    None,
                    None,
                    None,
                )
            } else if let Some(raw_endpoint) = remote_endpoint_clean {
                let endpoint_base =
                    crate::provider::capability_probe::normalize_remote_endpoint_base(
                        &raw_endpoint,
                    )
                    .map_err(failure)?;
                let model = required(model, "--model")?;
                let effort = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                let provider = if let Some(path) = &remote_key_file {
                    super::platform_key::settings_for_remote_endpoint(
                        &endpoint_base,
                        path,
                        model.trim(),
                        &effort,
                        Default::default(),
                    )?
                } else {
                    crate::provider::DirectSettings::remote_endpoint(
                        &endpoint_base,
                        model.trim(),
                        &effort,
                        None,
                        None,
                        Default::default(),
                    )?
                };
                remote_endpoint_cfg = Some(runner::WorkspaceRemoteEndpointConfig {
                    endpoint_base,
                    key_file: remote_key_file,
                    api_key_env: None,
                    custom_headers: Default::default(),
                });
                (provider, None, None, None)
            } else if let Some((bytes, _)) = provider_config_data {
                let value = crate::files::parse_json_unique(&bytes)
                    .map_err(|e| failure(format!("JSON: {e}")))?;
                (
                    serde_json::from_value::<crate::provider::DirectSettings>(value)?,
                    None,
                    None,
                    None,
                )
            } else {
                if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                    let _ = crate::fabric::discover_and_enroll_logged_in_subscriptions(&reg);
                }
                let init_strict = parsed_routing_strategy
                    == Some(crate::fabric::RoutingStrategy::StrictZeroRetention);
                let discovered =
                    super::connection::discover_logged_in_subscription(init_strict)
                    .ok_or_else(|| {
                        failure(
                            "No logged-in provider subscription, live loopback LLM, or installed stdio ACP CLI agent detected. Pass --provider-config, --platform-key-file, --openrouter-key-file, --anthropic-key-file, --gemini-key-file, --remote-endpoint, --local-llm, --colab, --acp, or --codex-executable.",
                        )
                    })?;
                let chosen_model = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or(discovered.model_override);
                let chosen_effort = effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                match discovered.route {
                    super::connection::Route::Codex(route) => {
                        let route = route.canonical()?;
                        let m = chosen_model.as_deref().unwrap_or("gpt-5.4");
                        let e = if chosen_effort == "default" { "medium" } else { &chosen_effort };
                        let p = route.settings(m, e)?;
                        (p, Some(route), None, None)
                    }
                    super::connection::Route::PlatformKeyFile(path) => {
                        let path = super::platform_key::canonical(&path, &working_directory)?;
                        let m = chosen_model.as_deref().unwrap_or("gpt-5.4");
                        let p = super::platform_key::settings(&path, m, &chosen_effort)?;
                        platform_key_file = Some(path);
                        (p, None, None, None)
                    }
                    super::connection::Route::OpenRouterKeyFile(path) => {
                        let path = super::platform_key::canonical(&path, &working_directory)?;
                        let m = chosen_model.as_deref().unwrap_or("openai/gpt-5.4");
                        let p = super::platform_key::settings_for_mode(
                            crate::provider::AccessMode::OpenRouterApiKey,
                            &path,
                            m,
                            &chosen_effort,
                        )?;
                        openrouter_key_file = Some(path);
                        (p, None, None, None)
                    }
                    super::connection::Route::AnthropicKeyFile(path) => {
                        let path = super::platform_key::canonical(&path, &working_directory)?;
                        let m = chosen_model.as_deref().unwrap_or("claude-sonnet-4-5");
                        let p = super::platform_key::settings_for_mode(
                            crate::provider::AccessMode::AnthropicApiKey,
                            &path,
                            m,
                            &chosen_effort,
                        )?;
                        anthropic_key_file = Some(path);
                        (p, None, None, None)
                    }
                    super::connection::Route::GeminiKeyFile(path) => {
                        let path = super::platform_key::canonical(&path, &working_directory)?;
                        let m = chosen_model.as_deref().unwrap_or("gemini-2.5-flash");
                        let p = super::platform_key::settings_for_mode(
                            crate::provider::AccessMode::GeminiApiKey,
                            &path,
                            m,
                            &chosen_effort,
                        )?;
                        gemini_key_file = Some(path);
                        (p, None, None, None)
                    }
                    super::connection::Route::RemoteEndpoint { mut config, .. } => {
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
                            config.key_file =
                                Some(super::platform_key::canonical(&path, &working_directory)?);
                        }
                        let m = chosen_model.ok_or_else(|| {
                            failure("Remote endpoint returned no model ID; pass --model")
                        })?;
                        let p = if let Some(path) = config.key_file.as_deref() {
                            super::platform_key::settings_for_remote_endpoint(
                                &config.endpoint_base,
                                path,
                                &m,
                                &chosen_effort,
                                config.custom_headers.clone(),
                            )?
                        } else if let Some(env_name) = config.api_key_env.as_deref() {
                            let val = std::env::var(env_name)
                                .ok()
                                .map(|v| v.trim().to_owned())
                                .filter(|v| !v.is_empty())
                                .ok_or_else(|| {
                                    failure(format!(
                                        "Environment variable {env_name} is not set"
                                    ))
                                })?;
                            let sha = crate::store::sha256_bytes(val.as_bytes());
                            crate::provider::DirectSettings::remote_endpoint(
                                &config.endpoint_base,
                                &m,
                                &chosen_effort,
                                Some(env_name),
                                Some(&sha),
                                config.custom_headers.clone(),
                            )?
                        } else {
                            crate::provider::DirectSettings::remote_endpoint(
                                &config.endpoint_base,
                                &m,
                                &chosen_effort,
                                None,
                                None,
                                config.custom_headers.clone(),
                            )?
                        };
                        remote_endpoint_cfg = Some(config);
                        (p, None, None, None)
                    }
                    super::connection::Route::ProviderConfig(settings) => {
                        let m = chosen_model.as_deref().unwrap_or(&settings.model);
                        let p = settings.selection(m, &chosen_effort)?;
                        (p, None, None, None)
                    }
                    super::connection::Route::LocalLlm { mut config, .. } => {
                        config.normalize();
                        let m = chosen_model.ok_or_else(|| failure("Live local LLM returned no model ID; pass --model"))?;
                        let p = crate::provider::DirectSettings::local_llm(&config.endpoint_base, &m, &chosen_effort)?;
                        (p, None, Some(config), None)
                    }
                    super::connection::Route::ColabCli {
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
                        ..
                    } => {
                        let default_colab_model =
                            crate::colab_cli::accelerators::default_t4_gguf_spec()
                                .map(|s| s.model_id)
                                .unwrap_or_else(|| "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M".to_owned());
                        let m = chosen_model
                            .as_deref()
                            .unwrap_or(default_colab_model.as_str());
                        let p = crate::provider::DirectSettings::colab_cli(&endpoint_base, m, &chosen_effort)?;
                        let cfg = validate_and_normalize_colab_cfg(crate::colab_cli::WorkspaceColabConfig {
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
                        })?;
                        (p, None, None, Some(cfg))
                    }
                    super::connection::Route::Acp {
                        agent,
                        model: route_model,
                    } => {
                        let preferred = agent
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
                        let desc = crate::provider::acp::resolve_default_acp_brain_agent(preferred)
                            .ok_or_else(|| {
                                failure(
                                    "Discovered stdio ACP CLI agent is no longer available in PATH",
                                )
                            })?;
                        let stored_agent = preferred.map(|_| desc.id.as_str()).unwrap_or("auto");
                        let m = chosen_model
                            .or(route_model)
                            .unwrap_or_else(|| "default".to_owned());
                        let p = crate::provider::DirectSettings::acp(stored_agent, &m);
                        acp_cli_cfg = Some(runner::WorkspaceAcpConfig {
                            agent: Some(stored_agent.to_owned()),
                            model: Some(m),
                        });
                        (p, None, None, None)
                    }
                }
            };
            provider.validate()?;
            let project_start = super::intake::project_at_setup(&working_directory);
            let config = Config {
                working_directory,
                auth_route,
                platform_key_file,
                openrouter_key_file,
                anthropic_key_file,
                gemini_key_file,
                remote_endpoint: remote_endpoint_cfg,
                local_llm: local_llm_cfg,
                colab_cli: colab_cli_cfg,
                acp_cli: acp_cli_cfg,
                allow_local_proxy_env: false,
                confidential_workspace: false,
                auto_direct_wire_failover_disabled: false,
                elastic_pool_routing: elastic_pools,
                provider_bindings: Default::default(),
            };
            config.validate_route_exclusivity()?;
            if let Some(sig) = crate::process_control::signal() {
                return Err(failure(format!(
                    "Cancelled workspace initialization ({sig})."
                )));
            }
            let persona_count = seen.len();
            let mut created_result: Option<Value> = None;
            let create_outcome = Store::create(root, |db| {
                store::write(db, "config", "runtime", 0, &config, None)?;
                store::write(db, "project_start", "working-directory", 0, &project_start, None)?;
                for seed in prepared_seeds {
                    let persona_provider = match (
                        seed.model.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        seed.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    ) {
                        (None, None) => provider.clone(),
                        (m, e) => {
                            let target_effort = match e {
                                Some("default") if !provider.mode.is_api_key() => {
                                    provider.effort.as_str()
                                }
                                Some(explicit) => explicit,
                                None => provider.effort.as_str(),
                            };
                            provider.selection(m.unwrap_or(&provider.model), target_effort)?
                        }
                    };
                    write_prepared_seed(db, seed, operator, &persona_provider)?;
                }
                let canonical_root = root.canonicalize()?;
                let mut result = json!({
                    "created": canonical_root,
                    "personas": persona_count,
                    "model": provider.model,
                    "effort": provider.effort,
                    "inference_performed": false,
                });
                if !reused_from_vault.is_empty() {
                    result["reused_from_vault"] = json!(&reused_from_vault);
                }
                if parsed_routing_strategy.is_some() || parsed_browser_budget_preset.is_some() {
                    let reg = crate::fabric::FabricRegistry::open_default().map_err(failure)?;
                    if let Some(strategy) = parsed_routing_strategy {
                        reg.set_routing_strategy(strategy).map_err(failure)?;
                    }
                    if let Some(preset) = parsed_browser_budget_preset {
                        reg.set_browser_budget_preset(preset).map_err(failure)?;
                    }
                    let (active_strategy, strategy_source) =
                        reg.get_routing_strategy_with_source().map_err(failure)?;
                    let (active_preset, preset_source) =
                        reg.get_browser_budget_preset_with_source().map_err(failure)?;
                    let effective_preset = reg.effective_browser_budget_preset().map_err(failure)?;
                    let detected_plan = reg
                        .get_detected_browser_plan()
                        .map_err(failure)?
                        .map(|p| p.as_str().to_owned());
                    result["fabric_policy"] = json!({
                        "fabric_db": reg.path.to_string_lossy(),
                        "routing_strategy": active_strategy.as_str(),
                        "routing_strategy_source": strategy_source,
                        "browser_budget_preset": active_preset.as_str(),
                        "browser_budget_preset_source": preset_source,
                        "effective_browser_budget_preset": effective_preset.as_str(),
                        "detected_plan": detected_plan,
                    });
                }
                if let (Some(key), Some(intent)) = (request_id, init_intent.as_ref()) {
                    let address = operator_request_address(operator, key)?;
                    store::write(
                        db,
                        "operator_request",
                        &address,
                        0,
                        &json!({
                            "operator": operator,
                            "request_id": key,
                            "command": intent,
                            "result": result,
                        }),
                        None,
                    )?;
                }
                created_result = Some(result);
                Ok(())
            });
            let store = match create_outcome {
                Ok(store) => store,
                Err(err) => {
                    if let (Some(key), Some(intent)) = (request_id, init_intent.as_ref()) {
                        if root.join("neural.sqlite").exists() {
                            let address = operator_request_address(operator, key)?;
                            if let Ok(db) = store::open_inspection(root) {
                                if let Ok(Some(previous)) =
                                    store::head(&db, "operator_request", &address)
                                {
                                    if previous.body["operator"] == operator
                                        && previous.body["request_id"] == key
                                        && previous.body["command"] == *intent
                                    {
                                        return Ok(previous.body["result"].clone());
                                    }
                                    return Err(failure(
                                        "This operator request ID already names different content",
                                    ));
                                }
                            }
                        }
                    }
                    return Err(err);
                }
            };
            if let Some(ref colab_cfg) = config.colab_cli {
                if crate::colab_cli::runtime::load_live_colab_state().is_some_and(|s| {
                    crate::colab_cli::runtime::endpoint_matches_managed(
                        &s,
                        &colab_cfg.endpoint_base,
                    )
                }) {
                    crate::colab_cli::update_live_auto_stop_on_exit(colab_cfg.auto_stop_on_exit);
                }
            }
            let final_result = created_result.unwrap_or_else(|| {
                let mut result = json!({
                    "created": store.root,
                    "personas": persona_count,
                    "model": provider.model,
                    "effort": provider.effort,
                    "inference_performed": false,
                });
                if !reused_from_vault.is_empty() {
                    result["reused_from_vault"] = json!(&reused_from_vault);
                }
                result
            });
            Ok(final_result)
        }
        Command::InstallOpenscad{source}=>super::geometry::install(root,operator,None,&super::geometry::Install{source},||crate::process_control::signal().is_some()).await,
        Command::RenderScad{reference,companions,parameters}=>{
            let input=super::geometry::Render{reference,companions,parameters:parse_unique_json_arg(&parameters,"--parameters")?};
            let result=super::geometry::render(root,&input,||crate::process_control::signal().is_some()).await?;
            let mut store=Store::open(root)?;
            store.transaction(|db|{
                let receipt=store::write(db,"operator_render",&id("render")?,0,&json!({"operator":operator,"at":now(),"tool":"geometry.render","input":input,"result":result}),None)?;
                store::event(db,"",operator,operator,"operator_render",&json!({"origin":"operator","tool":"geometry.render","record":receipt.handle(),"result":format!("object:{}",receipt.digest)}),None)?;
                let mut result=result;
                result["operator_receipt"]=json!(format!("object:{}",receipt.digest));
                Ok(result)
            })
        }
        Command::MeshProfile{work,profile}=>super::geometry::profile::run(root,profile,operator,work.as_deref(),None).await,
        Command::InspectStl{reference,member,edition}=>super::geometry::inspect(root,super::geometry::Inspect{reference,member,edition}).await,
        Command::InstallCommand{package,from_file}=>{
            let control = Store::open(root)?;
            super::commands::install(root,operator,None,&package,from_file.as_deref(),|| workspace_command_paused(&control)).await
        }
        Command::RunCommand{installation,arguments,files,outputs,stdin}=>{
            let input=super::commands::Run{installation,arguments:parse_unique_json_arg(&arguments,"--arguments")?,files:parse_unique_json_arg(&files,"--files")?,outputs,stdin,timeout_seconds:None};
            let origin=super::commands::Origin{actor:operator,work:None,invocation:None,operation:request_id};
            let control = Store::open(root)?;
            super::commands::run(root,origin,&input,|| workspace_command_paused(&control)).await
        }
        Command::Run { watch,work,persona,from_activity } => runner::run_selected(root, watch,
            work.as_deref(),persona.as_deref(),from_activity.as_deref()).await,
        Command::CharacterAtlas { personas, inputs, from_decision } => {
            use super::revision_uses::atlas;
            let db = store::open_inspection(root)?;
            let report = match from_decision {
                Some(decision) => atlas::from_decision(&db, &personas, &decision)?,
                None => atlas::inspect(&db, &personas, &atlas::parse_inputs(&inputs)?)?,
            };
            Ok(serde_json::to_value(report)?)
        }
        Command::Backup {
            archive,
            allow_secrets,
        } => {
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || {
                let store = Store::open(&root)?;
                super::archive::backup_with_options(&store, &archive, allow_secrets)
            })
            .await?
        }
        command => {
            let db = store::open_inspection(root)?;
            match command {
                Command::Status=>store::status(&db),
                Command::RunnerStatus=>Ok(serde_json::to_value(super::live::observe_runner(root,&db))?),
                Command::OutsideSteps{work,query}=>{
                    store::required(&db,"work",&work)?;
                    super::human_requests::register::list(&db,&work,query)
                }
                Command::ActivityTree{work}=>super::activity_tree::describe(&db,&work),
                Command::FileHistory{reference,offset,page_size}=>super::asset_history::history(&db,&reference,offset,page_size),
                Command::FileDeliveries{reference,offset,page_size}=>super::asset_history::deliveries(&db,&reference,offset,page_size),
                Command::RequestCorrespondence{reference,offset,page_size}=>super::human_requests::correspondence(&db,&reference,offset,page_size),
                Command::DeliveryFeedback{delivery,offset,limit}=>super::delivery_feedback::history(&db,&delivery,offset,limit),
                Command::OperatorReceipt{key}=>{
                    let address=operator_request_address(operator,&key)?;
                    let receipt=store::head(&db,"operator_request",&address)?.ok_or_else(||failure("No committed request with this ID for this operator"))?;
                    if receipt.body["operator"] != operator || receipt.body["request_id"] != key { return Err(failure("Operator receipt attribution differs")); }
                    Ok(receipt.body["result"].clone())
                }
                Command::ActivitySources{work,persona,query}=>super::activity_sources::inspect(&db,&work,persona.as_deref(),&query),
                Command::GeometryHistory{reference,offset,page_size}=>super::geometry::history::lookup(&db,&super::geometry::history::Lookup{reference,offset,page_size}),
                Command::PackageReviews{work,query}=>super::package_review::lookup(&db,work.as_deref(),&query),
                Command::Relationships{observer,page}=>super::relationships::contacts(&db,&observer,&page),
                Command::RelationshipHistory{observer,counterpart,page,revision_offset}=>super::relationships::history(&db,&observer,&super::relationships::History{counterpart,page,revision_offset}),
                Command::RelationshipUse{reference}=>super::relationships::trace(&db,&reference),
                Command::AssetFeedbackHistory(query)=>super::asset_feedback::history(&db,&query),
                Command::Catalog(query)=>super::discovery::catalog(&db,&query),
                Command::RequestHistory{work,query}=>super::activity_requests::history(&db,&work,None,&query),
                Command::PriorFileChecks{persona,query}=>super::activity_sources::prior_checks(&db,persona.as_deref(),&query),
                Command::RevisionUses(query)=>super::revision_uses::inspect(&db,None,&query),
                Command::CharacterPaths(query)=>super::character_paths::inspect(&db,None,&query),
                Command::AppraisalContext{work,persona}=>{
                    let part:Participation=serde_json::from_value(store::required(&db,"participation",&format!("{work}/{persona}"))?.body)?;
                    context::appraisal_context(&db,&part)
                }
                Command::VerifyAssessment{reference}=>super::assessment::verify(&db,&store::exact(&db,&reference)?),
                Command::ReplayInput{decision,resources,reappraisal,own_baseline}=>{
                    let original=super::experience::metadata(&db,None,&decision)?;
                    let actor=original["actor"].as_str().ok_or_else(||failure("Missing original actor"))?;
                    super::assessment::inspect(&db,actor,super::tools::ReplayInput{decision,references:resources,own_baseline,
                        reappraisal:reappraisal.as_deref().map(read_json).transpose()?})
                }
                Command::Adoptions { persona } => {
                    let items = super::adoption::list_for(&db, persona.as_deref())?;
                    Ok(json!({
                        "persona": persona,
                        "count": items.len(),
                        "adoptions": items,
                    }))
                }
                Command::ProofStaircase { persona, query } => Ok(serde_json::to_value(
                    super::revision_uses::staircase::evaluate(&db, persona.as_deref(), &query)?,
                )?),
                Command::Audit=>audit_db(&db),
                Command::Responsibilities{work}=>super::membership::responsibilities(&db,&work),
                Command::Usage {work}=>super::accounting::activity(&db,&work),
                Command::AuthoredFiles{person,query,view,offset,page_size}=>super::asset_history::authored(&db,&person,&query,&view,offset,page_size),
                Command::Footprint {archives}=>super::footprint::observe(&db,root,&archives),
                _=>unreachable!(),
            }
        }
    }
}

fn export_snapshot(root: &Path, reference: &str, current_digest: Option<&str>) -> Result<rusqlite::Connection> {
    let db = store::open_inspection(root)?;
    if let Some(digest) = current_digest {
        super::human_requests::check_current_export(&db, reference, digest)?;
    }
    Ok(db)
}

fn operator_action(root: &Path, db: &rusqlite::Connection, operator: &str, command: Command) -> Result<Value> {
    match command {
        Command::FinishRun{session}=>super::live::request_finish(root,db,&session,operator),
        Command::Configure{persona,model,effort,expected,reason} => {
            if reason.trim().is_empty() || (model.is_none() && effort.is_none()) {
                return Err(failure("Select a reasoning model or effort and explain the change"));
            }
            let active = store::required(db,"persona",&persona)?;
            if expected.is_some_and(|r| r != active.reference.handle()) {
                return Err(failure("This persona revision has changed. Inspect its current configuration."));
            }
            let mut person: Persona = serde_json::from_value(active.body)?;
            if person.lifecycle == "retired" {
                return Err(failure(format!("Cannot configure retired persona {persona}.")));
            }
            let previous = json!({"model":person.provider.model,"effort":person.provider.effort});
            person.provider = person.provider.selection(
                model.as_deref().map(str::trim).unwrap_or(&person.provider.model),
                effort.as_deref().map(str::trim).unwrap_or(&person.provider.effort),
            )?;
            let selected = json!({"model":person.provider.model,"effort":person.provider.effort});
            if previous == selected {
                return Ok(json!({"configuration":active.reference.handle(),"selected":selected,"changed":false}));
            }
            let version = store::write(db,"persona",&persona,active.reference.revision,&person,None)?;
            let record = json!({
                "operator": operator,
                "persona": persona,
                "reason": reason,
                "previous": previous,
                "selected": selected,
                "prior_configuration": active.reference.handle(),
                "configuration": version.handle(),
                "character_epoch": person.epoch,
                "character_package": person.model,
                "inference_started": false,
                "stopped_participations_resumed": false,
                "character_weights_unchanged": true,
                "fresh_live_proof_required": true,
            });
            store::write(db,"configuration_change",&id("configuration")?,0,&record,None)?;
            let mut emitted = false;
            for part in store::list(db, "participation")?.into_iter().filter(|p|p.body["persona"]==persona) {
                store::event(db,part.body["work"].as_str().ok_or_else(||failure("Missing activity"))?,
                    operator,&persona,"configuration_changed",&record,None)?;
                emitted = true;
            }
            if !emitted {
                store::event(db,"",operator,&persona,"configuration_changed",&record,None)?;
            }
            Ok(record)
        }
        Command::Request{need,from_edition,invite,files}=>operations::create_activity(db,ActivityKind::Task,need,&invite,operator,None,files.retain(db)?,from_edition),
        Command::HumanRespond{request,response,note,files,field_report}=>super::human_requests::respond(db,operator,&request,response,&note,&files,&field_report),
        Command::Social{topic,invite,files}=>operations::create_activity(db,ActivityKind::Social,topic,&invite,operator,None,files.retain(db)?,None),
        Command::AddPersona{id: requested,label,seed,provider_from}=>{
            let source:Persona=serde_json::from_value(store::required(db,"persona",&provider_from)?.body)?;
            let prepared = prepare_seed(
                Seed {
                    id: match requested {
                        Some(id) => id,
                        None => id("persona")?,
                    },
                    label,
                    seed,
                    seed_author: None,
                    origin: None,
                    origin_source: None,
                    compass_package: None,
                    model: None,
                    effort: None,
                },
                operator,
                None,
                false,
            )?;
            let mut result = write_prepared_seed(db, prepared, operator, &source.provider)?;
            result["provider_from"] = json!(provider_from);
            Ok(result)
        },
        Command::Seed {
            id: requested,
            label,
            seed,
            seed_author,
            origin,
            origin_source,
            compass_package,
            provider_from,
            provider_config,
            model,
            effort,
        } => {
            let provider = resolve_persona_provider(
                db,
                provider_from.as_deref(),
                provider_config.as_deref(),
                model.as_deref(),
                effort.as_deref(),
            )?;
            let origin_field = origin.map(|o| {
                SeedOriginField::Kind(match o {
                    SeedOriginArg::Fresh => "fresh_seed".to_owned(),
                    SeedOriginArg::ImportedProse => "imported_prose".to_owned(),
                    SeedOriginArg::ImportedCompass => "imported_compass".to_owned(),
                })
            });
            let persona_id = match requested {
                Some(id) => id,
                None => {
                    if let Some(pkg_path) = compass_package.as_deref() {
                        load_and_validate_compass(pkg_path, None)?.target_id
                    } else {
                        id("persona")?
                    }
                }
            };
            let prepared = prepare_seed(
                Seed {
                    id: persona_id,
                    label,
                    seed,
                    seed_author,
                    origin: origin_field,
                    origin_source,
                    compass_package,
                    model: None,
                    effort: None,
                },
                operator,
                None,
                false,
            )?;
            write_prepared_seed(db, prepared, operator, &provider)
        }
        Command::ImportProse {
            id: requested,
            name,
            prose,
            prose_file,
            seed_author,
            source,
            provider_from,
            provider_config,
            model,
            effort,
        } => {
            let (prose_text, default_source) = match (prose, prose_file) {
                (Some(text), None) => (text, "inline_prose".to_owned()),
                (None, Some(path)) => {
                    let bytes =
                        read_bounded_file(&path, MAX_CLI_INPUT_FILE_BYTES, "prose file")?;
                    let text = String::from_utf8(bytes)
                        .map_err(|_| failure("Prose file must contain valid UTF-8 text"))?;
                    (text, path.display().to_string())
                }
                _ => {
                    return Err(failure(
                        "Supply exactly one of --prose or --prose-file for import-prose",
                    ));
                }
            };
            let provider = resolve_persona_provider(
                db,
                provider_from.as_deref(),
                provider_config.as_deref(),
                model.as_deref(),
                effort.as_deref(),
            )?;
            let prepared = prepare_seed(
                Seed {
                    id: match requested {
                        Some(id) => id,
                        None => id("persona")?,
                    },
                    label: name,
                    seed: prose_text,
                    seed_author,
                    origin: Some(SeedOriginField::Kind("imported_prose".to_owned())),
                    origin_source: source.or(Some(default_source)),
                    compass_package: None,
                    model: None,
                    effort: None,
                },
                operator,
                None,
                false,
            )?;
            write_prepared_seed(db, prepared, operator, &provider)
        }
        Command::ImportCompass {
            id: requested,
            name,
            package,
            seed,
            seed_author,
            source,
            provider_from,
            provider_config,
            model,
            effort,
        } => {
            let provider = resolve_persona_provider(
                db,
                provider_from.as_deref(),
                provider_config.as_deref(),
                model.as_deref(),
                effort.as_deref(),
            )?;
            let loaded = load_and_validate_compass(&package, requested.as_deref())?;
            let vault_meta = loaded.vault_metadata.as_ref();
            let label = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    vault_meta
                        .map(|m| m.label.trim())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(&loaded.target_id)
                .to_owned();
            let src = source
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    if let Some(m) = vault_meta {
                        format!("persona-vault:{}@E{}", m.persona_id, m.epoch)
                    } else {
                        package.display().to_string()
                    }
                });
            let author = seed_author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    vault_meta
                        .map(|m| m.seed_author.trim())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(operator)
                .to_owned();
            let seed_text = seed
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    vault_meta
                        .map(|m| m.seed.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| {
                    let short: String = loaded.numerical_digest.chars().take(12).collect();
                    format!(
                        "Imported compass package (weights {short}) from {src} (original owner: {})",
                        loaded.original_owner
                    )
                });
            let vault_epoch = vault_meta.map(|m| m.epoch);
            let prepared = PreparedSeed {
                id: loaded.target_id.clone(),
                label,
                seed: seed_text,
                seed_author: author,
                origin: PreparedOrigin::ImportedCompass {
                    source: src,
                    loaded: Box::new(loaded),
                },
                reused_from_vault: false,
                vault_epoch,
                model: None,
                effort: None,
            };
            write_prepared_seed(db, prepared, operator, &provider)
        }
        Command::ReconcileUncertain {
            invocation,
            outbox,
            outcome,
            evidence,
        } => reconcile_uncertain(db, operator, invocation, outbox, &outcome, &evidence),
        Command::Invite{work,persona,reason}=>{
            if reason.trim().is_empty(){return Err(failure("Describe the invitation"));}
            operations::invite(db,&work,&persona,operator,&reason,None)?;
            Ok(json!({"work":work,"invited":[persona]}))
        },
        Command::RetirePersona{persona,reason,expected}=>{
            super::membership::retire_persona(db,&persona,operator,&reason,expected.as_deref())
        },
        Command::Control{scope,state,reason}=>{
            if reason.trim().is_empty() {
                return Err(failure("Supply a nonblank reason explaining this control change"));
            }
            if scope!="global"&&scope!="admission" {
                let (kind,key)=scope.split_once(':').ok_or_else(||failure("scope must be global, admission, work:<id> or persona:<id>"))?;
                if !["work","persona"].contains(&kind){return Err(failure("unknown control scope"));}store::required(db,kind,key)?;
            }
            let record=super::controls::change(db,&scope,&state,&reason,super::controls::Origin::Operator(operator),None)?;Ok(json!({"scope":scope,"state":state,"reason":reason,"record":record.handle(),"stopped_participations_resumed":false}))
        },
        Command::ResumeAll{work,reason,expected} => super::membership::request_all(db,&work,operator,&reason,&expected),
        Command::Resume{work,persona,reason,expected} => super::membership::request_resume(db,&work,&persona,operator,&reason,&expected),
        Command::Message{work,persona,text,reply_to,delivery,files}=>{
            if text.trim().is_empty() && files.is_empty(){return Err(failure("Write a message or attach a file before sending"));}
            store::open_activity(db, &work)?;
            let continuation_kind = |continuation: &Continuation| -> &'static str {
                match continuation {
                    Continuation::Ready { .. } => "ready",
                    Continuation::Wait { .. } => "wait",
                    Continuation::Stop { .. } => "stop",
                }
            };
            if persona == "*" {
                if delivery.is_some() {
                    return Err(failure(
                        "Delivery feedback must be addressed to the issuing persona, not '*'",
                    ));
                }
                if reply_to.is_some() {
                    return Err(failure(
                        "A reply must be addressed to the persona who sent the original message, not '*'",
                    ));
                }
                let mut targets = Vec::new();
                for record in store::in_work(db, "participation", &work)? {
                    let part: Participation = serde_json::from_value(record.body)?;
                    if !part.accepted
                        || part.declined
                        || part.departure.is_some()
                        || part.closed_by_activity.is_some()
                    {
                        continue;
                    }
                    let retired = store::head(db, "persona", &part.persona)?
                        .is_none_or(|p| p.body["lifecycle"] == "retired");
                    if retired {
                        continue;
                    }
                    targets.push((part.persona, continuation_kind(&part.continuation)));
                }
                if targets.is_empty() {
                    return Err(failure(
                        "No active accepted participants in this activity to broadcast to",
                    ));
                }
                let mut body = json!({"text": text});
                if !files.is_empty() {
                    body["attachments"] = json!(files.retain(db)?);
                }
                let mut recipients = Vec::with_capacity(targets.len());
                let mut continuations = serde_json::Map::with_capacity(targets.len());
                for (recipient, cont) in targets {
                    continuations.insert(recipient.clone(), json!(cont));
                    recipients.push(recipient);
                }
                let event = store::event(db, &work, operator, "*", "user_message", &body, None)?;
                return Ok(json!({
                    "broadcast": true,
                    "target": "*",
                    "work": work,
                    "event": event,
                    "events": [event],
                    "recipients": recipients,
                    "continuations": continuations,
                    "stopped_participation_resumed": false,
                }));
            }
            let part: Participation = serde_json::from_value(
                store::required(db, "participation", &format!("{work}/{persona}"))?.body,
            )?;
            let person = store::required(db, "persona", &persona)?;
            if person.body["lifecycle"] == "retired" {
                return Err(failure(format!("Cannot message retired persona {persona}.")));
            }
            if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
                return Err(failure("Cannot message a declined, departed, or closed participation; send a fresh invitation first."));
            }
            let mut body=json!({"text":text});
            if let Some(reference) = &delivery {
                let issue = super::delivery_feedback::issued(db,reference)?;
                issue.check_destination(&work,&persona)?;
                body["delivery"] = json!(reference);
                body["delivery_title"] = issue.record.body["title"].clone();
            }
            if !files.is_empty() { body["attachments"]=json!(files.retain(db)?); }
            if let Some(parent)=reply_to {
                super::experience::check_reply(db,&work,None,&persona,&parent)?;
                body["reply_to"]=json!(parent);
            }
            let event=store::event(db,&work,operator,&persona,"user_message",&body,None)?;
            let mut result = json!({
                "event": event,
                "continuation": continuation_kind(&part.continuation),
                "stopped_participation_resumed": false,
            });
            if let Some(reference) = delivery { result["delivery"] = json!(reference); }
            Ok(result)
        },
        Command::Amend{brief,text,expect_digest,files}=>super::briefs::amend(db,operator,&brief,expect_digest.as_deref(),&text,&files),
        Command::TaskRole{work,role,note,brief,base}=>super::task_roles::choose(db,operator,&work,&brief,base.as_deref(),role,&note),
        Command::ProposeAgreement{work,proposal}=>super::agreements::propose(db,&work,super::agreements::Author::Operator(operator),&proposal),
        Command::AgreementPosition{work,response}=>super::agreements::respond(db,&work,super::agreements::Author::Operator(operator),&response),
        Command::Dissolve{work,reason,expected}=>super::membership::change_activity(db,&work,operator,&reason,expected.as_deref(),false),
        Command::Reopen{work,reason,expected}=>super::membership::change_activity(db,&work,operator,&reason,expected.as_deref(),true),
        Command::PackageReview{work,review,files}=>super::package_review::publish(db,&work,operator,super::package_review::Publisher::Operator(&files),&review),
        Command::AssetFeedback{work,feedback}=>super::asset_feedback::publish(db,&work,operator,None,&feedback),
        Command::Accept{delivery,brief,current_brief,reject,reason}=>{
            if reason.trim().is_empty(){return Err(failure("Explain the delivery review"));}
            let issue=super::package_review::after_issue::public_issue(db,&delivery)?;
            let work=issue.issue.record.body["work"].as_str().ok_or_else(||failure("Delivery missing work"))?;
            let current=store::required(db,"work",work)?;
            let head=current.reference.handle();
            if current_brief.as_ref().unwrap_or(&brief)!=&head {
                return Err(failure(format!("The current brief is {head}. Check its terms before recording your review.")));
            }
            let basis=store::exact(db,&brief)?;
            let r=&basis.reference;
            if r.kind!="work" || r.id!=work || r.handle()!=brief || r.revision>current.reference.revision || basis.body["id"]!=work {
                return Err(failure("Review against an exact brief revision of the issuing activity"));
            }
            let head_digest_matches = if brief == head {
                basis.reference.digest == current.reference.digest
            } else {
                use rusqlite::OptionalExtension;
                db.query_row(
                    "SELECT digest FROM versions WHERE kind='work' AND id=?1 AND revision=?2",
                    rusqlite::params![work, current.reference.revision],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .as_deref()
                    == Some(current.reference.digest.as_str())
            };
            if current.body["id"] != work || !head_digest_matches {
                return Err(failure("The current brief does not match its retained revision"));
            }
            let decision=json!({"delivery":delivery,"user":operator,"accepted":!reject,"reason":reason,
                "reviewed_brief":brief,"brief_at_review":head});
            let r=store::write(db,"acceptance",&id("acceptance")?,0,&decision,None)?;
            store::event(db,work,operator,"*","user_acceptance",&json!({"reference":r.handle(),"decision":decision}),None)?;
            Ok(json!({"reference":r.handle(),"accepted":!reject,"reviewed_brief":brief,"brief_at_review":head}))
        },
        _ => Err(failure("Expected a workspace mutation")),
    }
}

fn audit_db(db: &rusqlite::Connection) -> Result<Value> {
    let calls = super::accounting::workspace_calls(db)?;
    let coverage = super::accounting::usage_totals(calls.iter().map(|c| &c["usage"]));
    let mut totals = serde_json::Map::new();
    for (&key, measure) in &coverage {
        let reported = measure["reported"].as_u64().unwrap_or(0);
        let missing = measure["missing"].as_u64().unwrap_or(0);
        if reported == 0 {
            if missing > 0 {
                totals.insert(key.to_owned(), json!("unknown"));
            }
        } else if missing == 0 {
            if let Some(sum) = measure["sum"].as_u64() {
                totals.insert(key.to_owned(), json!(sum));
            }
        } else {
            // Partial coverage: keep unmeasured/None calls distinct from 0.
            totals.insert(
                key.to_owned(),
                json!({
                    "reported_sum": measure["sum"],
                    "reported_calls": reported,
                    "unknown_calls": missing,
                    "status": "partial",
                }),
            );
        }
    }
    let cost_measure = coverage.get("actual_cost_microusd");
    let cost_reported_calls = cost_measure
        .and_then(|m| m["reported"].as_u64())
        .unwrap_or(0);
    let cost_unknown_calls = cost_measure
        .and_then(|m| m["missing"].as_u64())
        .unwrap_or(0);
    let cost_status = if calls.is_empty() {
        "no_calls"
    } else if cost_reported_calls == 0 {
        "unknown"
    } else if cost_unknown_calls == 0 {
        "complete"
    } else {
        "partial"
    };
    let missing = calls
        .iter()
        .filter(|c| {
            !c["usage"]
                .as_object()
                .is_some_and(|fields| fields.values().any(Value::is_u64))
        })
        .count();
    Ok(json!({
        "calls": calls,
        "reported_usage_totals": Value::Object(totals),
        "usage_coverage": coverage,
        "calls_without_reported_usage": missing,
        "cost_reported_calls": cost_reported_calls,
        "cost_unknown_calls": cost_unknown_calls,
        "cost_status": cost_status,
        "cost_meaning": "Only explicitly reported costs are measured charges; unmeasured/None calls remain \"unknown\" rather than 0 micro-USD. Each usage field has its own reporting coverage.",
        "candidates": store::list(db, "candidate")?,
        "assessments": store::list(db, "assessment")?,
        "adoptions": super::adoption::list_for(db, None)?,
        "lane_c_reconciliations": store::list(db, "lane_c_reconciliation")?,
        "configuration_changes": store::list(db, "configuration_change")?,
        "personas": store::list(db, "persona")?,
        "acceptances": store::list(db, "acceptance")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_ollama_model_tag_rejects_shell_metacharacters_and_accepts_valid_tags() {
        for good in [
            "qwen2.5:7b",
            "llama3.2:latest",
            "hf.co/unsloth/Qwen3.5-9B-GGUF:Q4_K_M",
            "mistral_7b-instruct.v0.3:q4_0",
            "owner/model-name",
        ] {
            assert!(
                validate_ollama_model_tag(good).is_ok(),
                "expected valid Ollama tag '{good}'"
            );
        }

        for bad in [
            "",
            "   ",
            "-leading-dash",
            "qwen2.5:7b;rm -rf /",
            "qwen2.5:7b|cat /etc/passwd",
            "qwen2.5:7b&whoami",
            "$(whoami)",
            "`id`",
            "qwen'2.5",
            "qwen\"2.5",
            "qwen(2.5)",
            "qwen>out",
            "qwen<in",
            "qwen 2.5:7b",
            "qwen2.5:7b\n",
            " qwen2.5:7b",
            "../etc/passwd",
            ".hidden:tag",
            "/abs/path",
            "owner/repo/",
            ":missing-name",
            "missing-tag:",
            "a//b",
            "a::b",
            "a\\b",
        ] {
            assert!(
                validate_ollama_model_tag(bad).is_err(),
                "expected invalid Ollama tag '{bad:?}'"
            );
        }
    }

    #[test]
    fn validate_persona_id_delegates_to_vault_validator() {
        assert!(validate_persona_id("ada").is_ok());
        assert!(validate_persona_id("lead_1-alpha").is_ok());
        for bad in ["con", "nul", "com1", "lpt9", "../escape", "Upper", ""] {
            assert!(
                validate_persona_id(bad).is_err(),
                "expected invalid persona_id '{bad}'"
            );
        }
        assert!(validate_persona_id(&"a".repeat(129)).is_err());
    }

    #[test]
    fn parse_unique_json_arg_rejects_duplicate_keys() {
        let ok: std::collections::BTreeMap<String, String> =
            parse_unique_json_arg(r#"{"a":"1","b":"2"}"#, "--files").expect("valid json");
        assert_eq!(ok.len(), 2);

        let err = parse_unique_json_arg::<std::collections::BTreeMap<String, String>>(
            r#"{"a":"1","a":"2"}"#,
            "--files",
        )
        .expect_err("duplicate JSON keys must be rejected");
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn control_command_requires_nonblank_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _store = Store::create(dir.path(), |_| Ok(())).expect("create store");
        let err = execute_mutation_sync(
            dir.path(),
            "operator",
            Command::Control {
                scope: "global".into(),
                state: "paused".into(),
                reason: "   ".into(),
            },
            None,
        )
        .expect_err("blank reason must be rejected");
        assert!(
            err.to_string().contains("nonblank reason"),
            "unexpected error: {err}"
        );
    }

    struct VaultEnvGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl VaultEnvGuard {
        fn set(path: &Path) -> Self {
            let prev = std::env::var_os("AI_PERSONAS_VAULT_DIR");
            std::env::set_var("AI_PERSONAS_VAULT_DIR", path);
            Self { prev }
        }
    }

    impl Drop for VaultEnvGuard {
        fn drop(&mut self) {
            match self.prev.as_deref() {
                Some(v) => std::env::set_var("AI_PERSONAS_VAULT_DIR", v),
                None => std::env::remove_var("AI_PERSONAS_VAULT_DIR"),
            }
        }
    }

    fn test_vault_package(persona: &str, bias_val: f64) -> crate::persona_model::ModelPackage {
        let contract = crate::persona_model::FeatureContract::standard();
        crate::persona_model::ModelPackage {
            version: 1,
            persona: persona.to_owned(),
            contract: contract.digest().expect("standard contract digest"),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![crate::persona_model::Parameter {
                tensor: crate::persona_model::Tensor::Bias,
                row: 0,
                column: 0,
                value: bias_val,
            }],
            intent: format!("test compass ({bias_val})"),
            evidence: vec!["experience:event-1@1".to_owned()],
        }
    }

    #[test]
    fn reuse_vault_preserves_attribution_and_rejects_mismatched_seed_text() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vault_tmp = tempfile::tempdir().expect("vault tempdir");
        let _env = VaultEnvGuard::set(vault_tmp.path());

        let original_seed = "Methodical systems architect focused on verifiable invariants.";
        let persona = Persona {
            id: "ada".to_owned(),
            label: "Ada Original".to_owned(),
            seed: original_seed.to_owned(),
            seed_author: "chief_architect".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("deadbeef".to_owned()),
            epoch: 3,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        };
        let export = super::super::vault::VaultAdoptionExport {
            persona,
            package: test_vault_package("ada", 0.45),
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("Mature E3 calibration".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-origin"),
        };
        super::super::vault::save_adopted_persona(&export)
            .expect("save vault")
            .expect("saved path");

        // Omitted label, seed, and seed_author inherit from vault entry.
        let prepared = prepare_seed(
            Seed {
                id: "ada".to_owned(),
                label: String::new(),
                seed: String::new(),
                seed_author: None,
                origin: None,
                origin_source: None,
                compass_package: None,
                model: None,
                effort: None,
            },
            "new_operator",
            None,
            true,
        )
        .expect("reuse vault with defaults");
        assert!(prepared.reused_from_vault);
        assert_eq!(prepared.label, "Ada Original");
        assert_eq!(prepared.seed_author, "chief_architect");
        assert_eq!(prepared.seed, original_seed);
        assert_eq!(prepared.vault_epoch, Some(3));
        match prepared.origin {
            PreparedOrigin::ImportedCompass { ref source, .. } => {
                assert_eq!(source, "persona-vault:ada@E3");
            }
            _ => panic!("expected ImportedCompass origin"),
        }

        // Supplying matching seed text also succeeds and preserves vault seed_author.
        let matched = prepare_seed(
            Seed {
                id: "ada".to_owned(),
                label: "Ada Override".to_owned(),
                seed: original_seed.to_owned(),
                seed_author: None,
                origin: None,
                origin_source: None,
                compass_package: None,
                model: None,
                effort: None,
            },
            "new_operator",
            None,
            true,
        )
        .expect("reuse vault with matching seed");
        assert_eq!(matched.label, "Ada Override");
        assert_eq!(matched.seed_author, "chief_architect");
        assert_eq!(matched.vault_epoch, Some(3));

        // Supplying different seed text must be rejected rather than grafting weights.
        let err = prepare_seed(
            Seed {
                id: "ada".to_owned(),
                label: "Different Ada".to_owned(),
                seed: "Unrelated persona seed text.".to_owned(),
                seed_author: None,
                origin: None,
                origin_source: None,
                compass_package: None,
                model: None,
                effort: None,
            },
            "new_operator",
            None,
            true,
        )
        .err()
        .expect("mismatched seed text must be rejected on --reuse-vault");
        assert!(
            err.to_string().contains("seed_sha256"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn import_compass_preserves_vault_entry_attribution_and_rejects_future_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_dir = dir.path().join("vault");
        let original_seed = "Calibrated specialist compass seed prose.";
        let persona = Persona {
            id: "ada".to_owned(),
            label: "Ada Vault".to_owned(),
            seed: original_seed.to_owned(),
            seed_author: "original_custodian".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("deadbeef".to_owned()),
            epoch: 4,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        };
        let export = super::super::vault::VaultAdoptionExport {
            persona,
            package: test_vault_package("ada", 0.60),
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("Vault E4".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-source"),
        };
        let vault_file = super::super::vault::save_adopted_persona_in(&vault_dir, &export)
            .expect("save vault file")
            .expect("vault path");

        // Future v2 vault schema must be explicitly rejected by load_and_validate_compass.
        let future_file = dir.path().join("future.json");
        std::fs::write(
            &future_file,
            br#"{"schema":"ai-personas-vault-entry/v2","persona_id":"ada","epoch":2}"#,
        )
        .expect("write future schema");
        let err = load_and_validate_compass(&future_file, None)
            .err()
            .expect("future vault schema must be rejected");
        assert!(
            err.to_string().contains("Unsupported vault entry schema"),
            "unexpected error: {err}"
        );

        // Import vault JSON via Command::ImportCompass without explicit overrides.
        let ws_root = dir.path().join("ws");
        let _store = Store::create(&ws_root, |db| {
            let base = Persona {
                id: "base".to_owned(),
                label: "Base".to_owned(),
                seed: "Base seed".to_owned(),
                seed_author: "op".to_owned(),
                origin: PersonaOrigin::FreshSeed,
                model: None,
                epoch: 0,
                lifecycle: "pending".to_owned(),
                provider: crate::provider::DirectSettings::acp("auto", "default"),
            };
            store::write(db, "persona", "base", 0, &base, None)?;
            Ok(())
        })
        .expect("create workspace");

        let result = execute_mutation_sync(
            &ws_root,
            "importing_operator",
            Command::ImportCompass {
                id: None,
                name: None,
                package: vault_file,
                seed: None,
                seed_author: None,
                source: None,
                provider_from: Some("base".to_owned()),
                provider_config: None,
                model: None,
                effort: None,
            },
            None,
        )
        .expect("import-compass from vault entry");

        assert_eq!(result["persona"], "ada");
        assert_eq!(result["label"], "Ada Vault");
        assert_eq!(result["seed_author"], "original_custodian");
        assert_eq!(result["vault_epoch"], 4);
        assert_eq!(result["origin"]["source"], "persona-vault:ada@E4");

        let db = store::open_inspection(&ws_root).expect("open inspection");
        let stored_rec = store::required(&db, "persona", "ada").expect("load imported persona");
        let stored: Persona = serde_json::from_value(stored_rec.body).expect("parse persona");
        assert_eq!(stored.label, "Ada Vault");
        assert_eq!(stored.seed_author, "original_custodian");
        assert_eq!(stored.seed, original_seed);
        assert_eq!(stored.epoch, 1);
    }

    #[test]
    fn init_reuse_vault_request_id_replay_survives_vault_evolution() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_dir = dir.path().join("vault");
        let _env = VaultEnvGuard::set(&vault_dir);

        let contract = crate::persona_model::FeatureContract::standard();
        let pkg_e2 = test_vault_package("ada", 0.30);
        let d2 = pkg_e2.numerical_digest(&contract).expect("d2");
        let seed_text = "Steady architect persona.";
        let persona_e2 = Persona {
            id: "ada".to_owned(),
            label: "Ada".to_owned(),
            seed: seed_text.to_owned(),
            seed_author: "creator".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("deadbeef".to_owned()),
            epoch: 2,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        };
        super::super::vault::save_adopted_persona(&super::super::vault::VaultAdoptionExport {
            persona: persona_e2.clone(),
            package: pkg_e2,
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("E2".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-0"),
        })
        .expect("save e2")
        .expect("e2 path");

        let seeds_path = dir.path().join("seeds.json");
        std::fs::write(
            &seeds_path,
            serde_json::to_vec_pretty(&json!({
                "personas": [{ "id": "ada", "label": "Ada", "seed": seed_text }]
            }))
            .expect("serialize seeds"),
        )
        .expect("write seeds");
        let provider_cfg_path = dir.path().join("provider.json");
        std::fs::write(
            &provider_cfg_path,
            serde_json::to_vec_pretty(&crate::provider::DirectSettings::acp("auto", "default"))
                .expect("serialize provider"),
        )
        .expect("write provider");
        let work_dir = dir.path().join("project");
        std::fs::create_dir_all(&work_dir).expect("mkdir project");
        let state_root = dir.path().join("state");

        let make_init_cmd = || Command::Init {
            seeds: seeds_path.clone(),
            working_directory: work_dir.clone(),
            provider_config: Some(provider_cfg_path.clone()),
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            remote_key_file: None,
            local_llm: false,
            local_llm_endpoint: None,
            local_llm_hf_repo: None,
            local_llm_hf_file: None,
            local_llm_auto_setup: false,
            colab: false,
            colab_endpoint: None,
            colab_gpu: None,
            colab_tpu: None,
            colab_high_mem: false,
            colab_engine: None,
            colab_auth: None,
            colab_session: None,
            colab_bin: None,
            colab_hf_repo: None,
            colab_hf_file: None,
            colab_auto_setup: false,
            colab_no_auto_stop: false,
            colab_strict_accelerator: false,
            acp: false,
            acp_agent: None,
            codex_executable: None,
            host_home: None,
            codex_home: None,
            model: None,
            effort: None,
            reuse_vault: true,
            elastic_pools: false,
            routing_strategy: None,
            browser_budget_preset: None,
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let first = rt
            .block_on(execute_with_request(
                &state_root,
                "operator",
                make_init_cmd(),
                Some("init-req-1"),
            ))
            .expect("first init succeeds");
        assert_eq!(first["reused_from_vault"], json!(["persona-vault:ada@E2"]));

        // Now advance the live host vault from E2 -> E3 (changing weights & epoch).
        let mut persona_e3 = persona_e2;
        persona_e3.epoch = 3;
        super::super::vault::save_adopted_persona(&super::super::vault::VaultAdoptionExport {
            persona: persona_e3,
            package: test_vault_package("ada", 0.75),
            prior_numerical_digest: Some(d2),
            transition: "activation".to_owned(),
            reason: Some("E3 after init".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-1"),
        })
        .expect("save e3")
        .expect("e3 path");

        // Replaying the exact same init --reuse-vault --request-id must return the
        // original receipt instead of failing on the mutated host vault!
        let replayed = rt
            .block_on(execute_with_request(
                &state_root,
                "operator",
                make_init_cmd(),
                Some("init-req-1"),
            ))
            .expect("replayed init succeeds after vault evolution");
        assert_eq!(replayed, first);
    }
}
