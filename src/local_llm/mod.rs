//! Local LLM hardware detection, Hugging Face GGUF model catalog & tok/s
//! recommendation engine, automatic `llama-server` setup, and managed loopback runtime.
pub mod benchmarks;
pub mod catalog;
pub mod hardware;
pub mod runtime;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use benchmarks::{
    builtin_community_benchmarks, custom_benchmarks_path, infer_tps_from_community_benchmarks,
    load_community_benchmarks, BenchmarkAnchor, CommunityTpsInference, HardwareBenchmarkProfile,
};
pub use catalog::{
    curated_catalog, discover_trending_huggingface_gguf,
    discover_trending_huggingface_safetensors, find_curated_model, inspect_huggingface_repo,
    inspect_huggingface_safetensors_repo, load_cached_dynamic_gguf,
    load_cached_dynamic_safetensors, load_user_overlay_models, rank_models_for_hardware,
    search_huggingface_gguf, search_huggingface_safetensors, validate_hf_repo, BenchmarkStore,
    HfSafetensorsSpec, LocalModelSpec, RankedLocalModel,
};
pub use hardware::{
    sample_live_vitals, spawn_background_detect, try_cached_has_gpu, AcceleratorKind, DetectedGpu,
    ExecutionFit, LiveVitalsSnapshot, LocalHardwareProfile, ModelHardwareEstimate,
};
pub use runtime::{
    chat_completions_url_from_base, default_endpoint_base, endpoint_matches_managed,
    ensure_llama_server, ensure_model_running, find_installed_llama_server,
    load_live_server_state, load_server_state, normalize_loopback_endpoint_base,
    probe_llama_gpu_devices, probe_server, probe_server_blocking, pull_model,
    resolve_local_api_key, stop_if_owned_by_pid, stop_managed_server, LocalServerStatus,
    ManagedServerState, PullProgress, ResolvedLocalApiKey, DEFAULT_FALLBACK_LOCAL_API_KEY,
    DEFAULT_LOCAL_LLM_PORT, LOCAL_LLM_API_KEY_ENV,
};

/// Workspace-level Local LLM configuration stored in `config:runtime`.
/// Contains NO secrets — only loopback endpoint and optional Hugging Face model provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLocalLlmConfig {
    /// Loopback OpenAI-compatible base URL (e.g. `http://127.0.0.1:18080/v1`).
    pub endpoint_base: String,
    /// Hugging Face repository ID if pulled via the managed HF catalog (optional for custom local servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_repo: Option<String>,
    /// Exact `.gguf` file within `hf_repo` if managed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_file: Option<String>,
}

impl WorkspaceLocalLlmConfig {
    pub fn normalize(&mut self) {
        self.endpoint_base = self.endpoint_base.trim().to_owned();
    }

    pub fn chat_completions_url(&self) -> String {
        chat_completions_url_from_base(&self.endpoint_base)
    }
}

#[cfg(target_os = "windows")]
fn windows_local_app_data_base() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("APPDATA")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|s| !s.is_empty())
                .map(|p| PathBuf::from(p).join("AppData").join("Local"))
        })
}

pub fn data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(windows_local_app_data_base)
            .map(|b| b.join("ai-personas").join("local-llm"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| crate::platform::home_dir().map(|h| h.join(".local").join("share")))
            .map(|b| b.join("ai-personas").join("local-llm"))
    }
}

pub fn state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(windows_local_app_data_base)
            .map(|b| b.join("ai-personas").join("local-llm"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| crate::platform::home_dir().map(|h| h.join(".local").join("state")))
            .map(|b| b.join("ai-personas").join("local-llm"))
    }
}

pub fn bin_dir() -> Option<PathBuf> {
    std::env::var_os("AI_PERSONAS_BIN_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| data_dir().map(|d| d.join("bin")))
}

pub fn models_dir() -> Option<PathBuf> {
    std::env::var_os("AI_PERSONAS_MODELS_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| data_dir().map(|d| d.join("models")))
}

/// Collect chunks from a byte stream up to `max_bytes`, failing cleanly before OOM.
pub(crate) async fn collect_bounded_chunks<S, B, E>(
    mut stream: S,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, String>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|e| format!("Failed reading {context} body: {e}"))?;
        let slice = chunk.as_ref();
        if out.len().saturating_add(slice.len()) > max_bytes {
            return Err(format!(
                "{context} response exceeded size limit ({max_bytes} bytes)."
            ));
        }
        out.extend_from_slice(slice);
    }
    Ok(out)
}

/// Read a `reqwest::Response` body up to `max_bytes`, rejecting oversized `Content-Length`
/// headers upfront and capping streamed chunks to prevent OOM.
pub(crate) async fn read_bounded_response_bytes(
    resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length().filter(|&l| l > max_bytes as u64) {
        return Err(format!(
            "{context} response too large ({len} bytes > limit {max_bytes} bytes)."
        ));
    }
    collect_bounded_chunks(resp.bytes_stream(), max_bytes, context).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn collect_bounded_chunks_accepts_up_to_limit_and_rejects_overflow() {
        let ok_stream = futures_util::stream::iter(vec![
            Ok::<&[u8], &str>(b"hello "),
            Ok::<&[u8], &str>(b"world"),
        ]);
        let bytes = collect_bounded_chunks(ok_stream, 11, "test")
            .await
            .expect("exact limit succeeds");
        assert_eq!(bytes, b"hello world");

        let over_stream = futures_util::stream::iter(vec![
            Ok::<&[u8], &str>(b"hello "),
            Ok::<&[u8], &str>(b"world!"),
        ]);
        let err = collect_bounded_chunks(over_stream, 11, "test")
            .await
            .expect_err("overflow must fail");
        assert!(err.contains("exceeded size limit"));

        let single_over = futures_util::stream::iter(vec![Ok::<Vec<u8>, &str>(vec![b'x'; 64])]);
        assert!(collect_bounded_chunks(single_over, 32, "test")
            .await
            .is_err());
    }
}
