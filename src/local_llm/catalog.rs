//! Hugging Face GGUF model catalog, live Hub search/inspection, and
//! hardware-ranked recommendations (with estimated and measured tok/s).
use super::{
    benchmarks::cached_community_benchmarks,
    hardware::{LocalHardwareProfile, ModelHardwareEstimate},
};
use futures_util::{
    future,
    stream::{self, StreamExt},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_HF_API_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

fn default_supports_tools() -> bool {
    true
}

fn default_hf_context_length() -> u32 {
    32_768
}

fn default_true_bool() -> bool {
    true
}

/// Dynamically discovered or user-defined Hugging Face safetensors model specification
/// for native GPU (`vLLM` / `SGLang`) and Cloud TPU (`vLLM-TPU` / `SGLang-JAX`) serving.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HfSafetensorsSpec {
    pub model_id: String,
    pub display_name: String,
    pub hf_repo: String,
    pub quant: String,
    pub size_gb: f64,
    pub params_b: f64,
    #[serde(default)]
    pub active_params_b: f64,
    #[serde(default = "default_hf_context_length")]
    pub context_length: u32,
    pub min_memory_gb: f64,
    #[serde(default)]
    pub supports_fp8: bool,
    #[serde(default)]
    pub supports_tpu: bool,
    #[serde(default = "default_true_bool")]
    pub supports_gpu: bool,
    #[serde(default)]
    pub supports_thinking: bool,
    #[serde(default)]
    pub supports_mtp: bool,
    #[serde(default)]
    pub gated: bool,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalModelSpec {
    /// Stable model identifier passed in OpenAI-compatible `model` field and llama-server `--alias`.
    pub model_id: String,
    pub display_name: String,
    /// Hugging Face repository ID (e.g. `unsloth/Qwen3-4B-Instruct-2507-GGUF`).
    pub hf_repo: String,
    /// Exact `.gguf` file path within the repository (shard 1 for multi-part split GGUFs).
    pub hf_file: String,
    /// Additional shard `.gguf` file paths for multi-part split GGUFs (ordered 2..=N).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hf_extra_files: Vec<String>,
    /// Optional SHA-256 hex digest of `hf_file` (from Hugging Face `lfs.oid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional per-shard SHA-256 hex digests aligned with `hf_extra_files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hf_extra_sha256s: Vec<Option<String>>,
    /// Quantization tag (e.g. `Q4_K_M`, `MXFP4`, `Q8_0`).
    pub quant: String,
    /// Exact GGUF file size in bytes.
    pub size_bytes: u64,
    /// Total parameter count in billions (e.g. 30.5 for Qwen3-30B-A3B).
    pub total_params_b: f64,
    /// Active parameter count per token in billions (equals `total_params_b` for dense models).
    pub active_params_b: f64,
    /// Native context window in tokens.
    pub context_length: u32,
    /// Unquantized (f16) KV-cache size per token in bytes (`4 * n_kv_layers * n_kv_heads * head_dim`).
    /// Zero means unknown (hardware estimator falls back to GQA approximation).
    #[serde(default)]
    pub kv_bytes_per_token_f16: u32,
    /// Total number of transformer layers (used for accurate partial GPU layer offloading).
    #[serde(default)]
    pub num_layers: u16,
    /// Relative reasoning / structured-JSON capability tier (1 = basic .. 5 = strong).
    pub quality_tier: u8,
    /// Whether the model emits `<think>` reasoning traces by default.
    pub supports_thinking: bool,
    /// Whether the model reliably supports OpenAI-style structured tool/function calling.
    #[serde(default = "default_supports_tools")]
    pub supports_tools: bool,
    pub notes: String,
}

impl LocalModelSpec {
    pub fn is_moe(&self) -> bool {
        self.total_params_b > 0.0 && (self.active_params_b / self.total_params_b) < 0.75
    }

    pub fn size_gb(&self) -> f64 {
        (self.size_bytes as f64) / (1024.0 * 1024.0 * 1024.0)
    }

    /// Windows-safe local filename for a specific file within `self.hf_repo`, preserving
    /// parent subdirectory disambiguation and sanitizing `:`.
    pub fn local_filename_for(&self, hf_file: &str) -> String {
        let sanitize = |s: &str| -> String {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let safe_repo = sanitize(&self.hf_repo);
        let safe_file = hf_file
            .split(['/', '\\'])
            .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
            .map(sanitize)
            .collect::<Vec<_>>()
            .join("__");
        let safe_file = if safe_file.is_empty() {
            "model.gguf".to_owned()
        } else {
            safe_file
        };
        format!("{safe_repo}__{safe_file}")
    }

    /// Windows-safe local filename that preserves parent subdirectory disambiguation
    /// (e.g. `Q4_K_M/model.gguf` vs `Q8_0/model.gguf`) and sanitizes `:`.
    pub fn local_filename(&self) -> String {
        self.local_filename_for(&self.hf_file)
    }

    /// Safe Hugging Face resolve URL for any validated file within `self.hf_repo`,
    /// rejecting path traversal or URL injection characters before percent-encoding.
    pub fn hf_download_url_for_file(&self, hf_file: &str) -> Result<String, String> {
        let repo = self.hf_repo.trim();
        validate_hf_repo(repo)?;
        let file = hf_file.trim();
        validate_hf_file(file)?;
        let encoded_repo = repo
            .split('/')
            .map(percent_encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        let encoded_file = file
            .split('/')
            .map(percent_encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        if is_hf_offline() {
            return Err(
                "HF_HUB_OFFLINE=1 is active; Hugging Face model downloads are disabled.".to_owned(),
            );
        }
        let base = hf_endpoint_base()?;
        let base_str = base.as_str().trim_end_matches('/');
        let url = format!("{base_str}/{encoded_repo}/resolve/main/{encoded_file}");
        let parsed = url::Url::parse(&url)
            .map_err(|_| "Constructed Hugging Face download URL is invalid.".to_owned())?;
        if parsed.scheme() != base.scheme()
            || parsed.host_str() != base.host_str()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("Refusing unsafe Hugging Face download URL.".to_owned());
        }
        Ok(url)
    }

    /// Construct a fallback spec for a user-supplied custom `(hf_repo, hf_file)` pair.
    pub fn custom_hf(
        model_id: Option<&str>,
        hf_repo: &str,
        hf_file: &str,
        notes: &str,
    ) -> Self {
        let quant = infer_quant_tag(hf_file);
        let (name_total, name_active) = infer_params_from_name(&format!("{hf_repo} {hf_file}"));
        let total_b = name_total.unwrap_or(7.0);
        let active_b = name_active.unwrap_or(total_b).min(total_b);
        let est_bytes = (total_b * 1e9 * bytes_per_param(&quant)) as u64;
        let resolved_id = model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("hf/{hf_repo}:{quant}"));
        let thinking = infer_supports_thinking(hf_repo, None);
        let tools = infer_supports_tools(hf_repo, None);
        Self {
            model_id: resolved_id,
            display_name: format!("{hf_repo} ({hf_file})"),
            hf_repo: hf_repo.to_owned(),
            hf_file: hf_file.to_owned(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant,
            size_bytes: est_bytes.max(1_000_000_000),
            total_params_b: total_b,
            active_params_b: active_b,
            context_length: 65_536,
            kv_bytes_per_token_f16: 0,
            num_layers: 0,
            quality_tier: quality_tier_for_params(total_b),
            supports_thinking: thinking,
            supports_tools: tools,
            notes: notes.to_owned(),
        }
    }
}

/// Strictly validate a Hugging Face repository ID (`owner/repo`), rejecting traversal,
/// backslashes, query/fragment injection, or unsafe characters before URL interpolation.
pub fn validate_hf_repo(repo: &str) -> Result<(), String> {
    if repo.is_empty()
        || repo.starts_with('/')
        || repo.ends_with('/')
        || repo.contains("..")
        || repo.contains('\\')
        || repo.contains('?')
        || repo.contains('#')
        || repo.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!(
            "Invalid Hugging Face repository ID '{repo}'. Expected owner/repo."
        ));
    }
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else {
        return Err("Enter a Hugging Face repository ID in the form owner/repo.".into());
    };
    let Some(name) = parts.next() else {
        return Err("Enter a Hugging Face repository ID in the form owner/repo.".into());
    };
    if parts.next().is_some() {
        return Err(format!(
            "Invalid Hugging Face repository ID '{repo}'. Expected exactly owner/repo."
        ));
    }
    for seg in [owner, name] {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with('.')
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(format!(
                "Invalid Hugging Face repository ID '{repo}'."
            ));
        }
    }
    Ok(())
}

/// Strictly validate a Hugging Face file path within a repository before percent-encoding.
pub fn validate_hf_file(file: &str) -> Result<(), String> {
    if file.is_empty()
        || file.starts_with('/')
        || file.ends_with('/')
        || file.contains('\\')
        || file.contains('?')
        || file.contains('#')
        || file.chars().any(char::is_control)
    {
        return Err(format!("Invalid Hugging Face file path '{file}'."));
    }
    for seg in file.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
            return Err(format!("Invalid Hugging Face file path '{file}'."));
        }
    }
    Ok(())
}

pub(crate) fn hf_http_error(context: &str, status: u16) -> String {
    match status {
        401 => format!(
            "{context}: Hugging Face returned HTTP 401 Unauthorized. Check that HF_TOKEN is valid and not expired."
        ),
        403 => format!(
            "{context}: Hugging Face returned HTTP 403 Forbidden (gated or private repo). Accept the model license on huggingface.co and set HF_TOKEN."
        ),
        404 => format!(
            "{context}: Hugging Face returned HTTP 404 Not Found. Verify the repository ID and filename."
        ),
        429 => format!(
            "{context}: Hugging Face rate limit reached (HTTP 429). Wait briefly or set HF_TOKEN for higher limits."
        ),
        _ => format!("{context}: Hugging Face returned HTTP {status}."),
    }
}

fn parse_valid_sha256(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    let s = s.strip_prefix("sha256:").unwrap_or(s).trim();
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

fn percent_encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for &b in seg.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RankedLocalModel {
    pub spec: LocalModelSpec,
    pub estimate: ModelHardwareEstimate,
    pub downloaded: bool,
    pub local_path: Option<PathBuf>,
    pub running: bool,
    pub measured_decode_tok_s: Option<f64>,
    pub badge: Option<String>,
    pub is_suggested_best: bool,
}

impl RankedLocalModel {
    /// Returns measured real tok/s if observed on this machine, else hardware estimate.
    pub fn effective_tok_s(&self) -> f64 {
        self.measured_decode_tok_s
            .unwrap_or(self.estimate.estimated_decode_tok_s)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BenchmarkStore {
    pub measured_decode_tok_s: BTreeMap<String, f64>,
}

static BENCHMARK_STORE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

impl BenchmarkStore {
    pub fn path() -> Option<PathBuf> {
        super::state_dir().map(|d| d.join("benchmarks.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        let Ok(bytes) = fs::read(p) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    /// Locked cross-process read-modify-write helper to persist a measured decode speed (tok/s).
    pub fn record_measured_speed(model_id: &str, tok_per_sec: f64) {
        if model_id.trim().is_empty()
            || !tok_per_sec.is_finite()
            || tok_per_sec <= 0.0
            || tok_per_sec > 5000.0
        {
            return;
        }
        let _in_proc = BENCHMARK_STORE_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let Some(lock_file) = super::state_dir().and_then(|dir| {
            crate::platform::create_private_dir_all(&dir).ok()?;
            let lock_path = dir.join("benchmarks.lock");
            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let file = opts.open(&lock_path).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match crate::platform::try_lock_exclusive(&file) {
                    Ok(true) => return Some(file),
                    Ok(false) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => return None,
                }
            }
        }) else {
            return;
        };

        let mut store = Self::load();
        store.record(model_id, tok_per_sec);

        crate::platform::unlock_file(&lock_file);
    }

    pub fn record(&mut self, model_id: &str, tok_s: f64) {
        if !tok_s.is_finite() || tok_s <= 0.0 || tok_s > 5000.0 {
            return;
        }
        let rounded = (tok_s * 10.0).round() / 10.0;
        let entry = self
            .measured_decode_tok_s
            .entry(model_id.to_owned())
            .or_insert(rounded);
        // Smooth EMA toward latest observed tok/s.
        *entry = (((*entry * 0.4) + (rounded * 0.6)) * 10.0).round() / 10.0;
        if let Some(p) = Self::path() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = atomic_write_private_file(&p, &bytes);
            }
        }
    }
}

/// Curated catalog of verified single-file Hugging Face GGUF models covering
/// every hardware tier from 8 GB CPU laptops to 80 GB+ GPU workstations.
pub fn curated_catalog() -> Vec<LocalModelSpec> {
    vec![
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3-4B-Instruct-2507-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 4B Instruct (2507)".into(),
            hf_repo: "unsloth/Qwen3-4B-Instruct-2507-GGUF".into(),
            hf_file: "Qwen3-4B-Instruct-2507-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_497_280_000,
            total_params_b: 4.0,
            active_params_b: 4.0,
            context_length: 262_144,
            kv_bytes_per_token_f16: 147_456, // 36L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 36,
            quality_tier: 4,
            supports_thinking: false,
            supports_tools: true,
            notes: "Fast 256K non-thinking instruct model; excels at strict JSON & tool use on CPU and entry GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3-30B-A3B-Instruct-2507-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 30B-A3B Instruct MoE (2507)".into(),
            hf_repo: "unsloth/Qwen3-30B-A3B-Instruct-2507-GGUF".into(),
            hf_file: "Qwen3-30B-A3B-Instruct-2507-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 18_556_690_000,
            total_params_b: 30.5,
            active_params_b: 3.3,
            context_length: 262_144,
            kv_bytes_per_token_f16: 98_304, // 48L * 4 kv_heads * 128 head_dim * 4B
            num_layers: 48,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: true,
            notes: "30B MoE with only 3.3B active params/token — 30B intelligence at 3B decode speed on 24GB+ RAM/VRAM.".into(),
        },
        LocalModelSpec {
            model_id: "hf/bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Qwen2.5 7B Instruct".into(),
            hf_repo: "bartowski/Qwen2.5-7B-Instruct-GGUF".into(),
            hf_file: "Qwen2.5-7B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 4_683_075_000,
            total_params_b: 7.6,
            active_params_b: 7.6,
            context_length: 32_768,
            kv_bytes_per_token_f16: 57_344, // 28L * 4 kv_heads * 128 head_dim * 4B
            num_layers: 28,
            quality_tier: 4,
            supports_thinking: false,
            supports_tools: true,
            notes: "Rock-solid JSON adherence and instruction following; tiny KV cache for 8-12 GB GPUs or 16+ GB CPU.".into(),
        },
        LocalModelSpec {
            model_id: "hf/Qwen/Qwen2.5-3B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Qwen2.5 3B Instruct".into(),
            hf_repo: "Qwen/Qwen2.5-3B-Instruct-GGUF".into(),
            hf_file: "qwen2.5-3b-instruct-q4_k_m.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_104_933_000,
            total_params_b: 3.1,
            active_params_b: 3.1,
            context_length: 32_768,
            kv_bytes_per_token_f16: 36_864, // 36L * 2 kv_heads * 128 head_dim * 4B
            num_layers: 36,
            quality_tier: 3,
            supports_thinking: false,
            supports_tools: true,
            notes: "Very fast CPU decode with reliable JSON formatting for lightweight hardware.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3.5-4B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3.5 4B".into(),
            hf_repo: "unsloth/Qwen3.5-4B-GGUF".into(),
            hf_file: "Qwen3.5-4B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_740_000_000,
            total_params_b: 4.0,
            active_params_b: 4.0,
            context_length: 262_144,
            kv_bytes_per_token_f16: 32_768, // Hybrid DeltaNet + 8 full GQA layers * 4 kv * 256 dim * 4B
            num_layers: 32,
            quality_tier: 4,
            supports_thinking: true,
            supports_tools: true,
            notes: "Compact Qwen3.5 generation with tiny hybrid-attention KV footprint, 256K context & reasoning.".into(),
        },
        LocalModelSpec {
            model_id: "hf/Qwen/Qwen3-8B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 8B".into(),
            hf_repo: "Qwen/Qwen3-8B-GGUF".into(),
            hf_file: "Qwen3-8B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 5_027_784_000,
            total_params_b: 8.2,
            active_params_b: 8.2,
            context_length: 40_960,
            kv_bytes_per_token_f16: 147_456, // 36L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 36,
            quality_tier: 4,
            supports_thinking: true,
            supports_tools: true,
            notes: "Strong 8B reasoning & coding model; great on 8-12 GB GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3.5 9B".into(),
            hf_repo: "unsloth/Qwen3.5-9B-GGUF".into(),
            hf_file: "Qwen3.5-9B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 5_680_000_000,
            total_params_b: 9.0,
            active_params_b: 9.0,
            context_length: 262_144,
            kv_bytes_per_token_f16: 32_768, // Hybrid DeltaNet + 8 full GQA layers * 4 kv * 256 dim * 4B
            num_layers: 32,
            quality_tier: 4,
            supports_thinking: true,
            supports_tools: true,
            notes: "High-capability 9B model with 256K context and small hybrid KV cache for 12-16 GB GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/bartowski/Meta-Llama-3.1-8B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Llama 3.1 8B Instruct".into(),
            hf_repo: "bartowski/Meta-Llama-3.1-8B-Instruct-GGUF".into(),
            hf_file: "Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 4_920_739_000,
            total_params_b: 8.0,
            active_params_b: 8.0,
            context_length: 131_072,
            kv_bytes_per_token_f16: 131_072, // 32L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 32,
            quality_tier: 4,
            supports_thinking: false,
            supports_tools: true,
            notes: "Meta Llama 3.1 8B general instruct model with 128K context and native tool calling.".into(),
        },
        LocalModelSpec {
            model_id: "hf/bartowski/Llama-3.2-3B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Llama 3.2 3B Instruct".into(),
            hf_repo: "bartowski/Llama-3.2-3B-Instruct-GGUF".into(),
            hf_file: "Llama-3.2-3B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_019_377_000,
            total_params_b: 3.2,
            active_params_b: 3.2,
            context_length: 131_072,
            kv_bytes_per_token_f16: 114_688, // 28L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 28,
            quality_tier: 3,
            supports_thinking: false,
            supports_tools: true,
            notes: "Lightweight 3B Llama model with 128K context for fast CPU runs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/gemma-3-4b-it-GGUF:Q4_K_M".into(),
            display_name: "Gemma 3 4B Instruct".into(),
            hf_repo: "unsloth/gemma-3-4b-it-GGUF".into(),
            hf_file: "gemma-3-4b-it-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_489_757_000,
            total_params_b: 4.0,
            active_params_b: 4.0,
            context_length: 131_072,
            kv_bytes_per_token_f16: 24_576, // 5 global layers * 4 kv * 256 dim * 4B + SWA-1024 amortised
            num_layers: 34,
            quality_tier: 3,
            supports_thinking: false,
            supports_tools: false,
            notes: "Google Gemma 3 4B instruct with 128K context (no native OpenAI tool-calling template).".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Phi-4-mini-instruct-GGUF:Q4_K_M".into(),
            display_name: "Phi-4 Mini Instruct (3.8B)".into(),
            hf_repo: "unsloth/Phi-4-mini-instruct-GGUF".into(),
            hf_file: "Phi-4-mini-instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 2_491_875_000,
            total_params_b: 3.8,
            active_params_b: 3.8,
            context_length: 131_072,
            kv_bytes_per_token_f16: 131_072, // 32L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 32,
            quality_tier: 3,
            supports_thinking: false,
            supports_tools: true,
            notes: "Microsoft Phi-4 Mini compact reasoning & structured output model.".into(),
        },
        LocalModelSpec {
            model_id: "hf/Qwen/Qwen2.5-1.5B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Qwen2.5 1.5B Instruct (Ultra-Fast)".into(),
            hf_repo: "Qwen/Qwen2.5-1.5B-Instruct-GGUF".into(),
            hf_file: "qwen2.5-1.5b-instruct-q4_k_m.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 1_117_320_000,
            total_params_b: 1.5,
            active_params_b: 1.5,
            context_length: 32_768,
            kv_bytes_per_token_f16: 28_672, // 28L * 2 kv_heads * 128 head_dim * 4B
            num_layers: 28,
            quality_tier: 2,
            supports_thinking: false,
            supports_tools: true,
            notes: "Smallest / fastest model for 4-8 GB low-RAM systems.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/gemma-3-12b-it-GGUF:Q4_K_M".into(),
            display_name: "Gemma 3 12B Instruct".into(),
            hf_repo: "unsloth/gemma-3-12b-it-GGUF".into(),
            hf_file: "gemma-3-12b-it-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 7_300_580_000,
            total_params_b: 12.2,
            active_params_b: 12.2,
            context_length: 131_072,
            kv_bytes_per_token_f16: 73_728, // 8 global layers * 8 kv * 256 dim * 4B + SWA-1024 amortised
            num_layers: 48,
            quality_tier: 4,
            supports_thinking: false,
            supports_tools: false,
            notes: "Strong 12B general model for 12-16 GB GPUs (no native OpenAI tool-calling template).".into(),
        },
        LocalModelSpec {
            model_id: "hf/bartowski/Qwen2.5-14B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Qwen2.5 14B Instruct".into(),
            hf_repo: "bartowski/Qwen2.5-14B-Instruct-GGUF".into(),
            hf_file: "Qwen2.5-14B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 8_988_124_000,
            total_params_b: 14.8,
            active_params_b: 14.8,
            context_length: 32_768,
            kv_bytes_per_token_f16: 196_608, // 48L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 48,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: true,
            notes: "High-accuracy 14B instruct model with native 32K context; ideal for 16 GB+ GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/Qwen/Qwen3-14B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 14B".into(),
            hf_repo: "Qwen/Qwen3-14B-GGUF".into(),
            hf_file: "Qwen3-14B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 9_001_754_000,
            total_params_b: 14.8,
            active_params_b: 14.8,
            context_length: 40_960,
            kv_bytes_per_token_f16: 163_840, // 40L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 40,
            quality_tier: 5,
            supports_thinking: true,
            supports_tools: true,
            notes: "Strong 14B Qwen3 reasoning & tool-calling model for 16 GB+ GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/ggml-org/gpt-oss-20b-GGUF:MXFP4".into(),
            display_name: "GPT-OSS 20B MoE (3.6B Active)".into(),
            hf_repo: "ggml-org/gpt-oss-20b-GGUF".into(),
            hf_file: "gpt-oss-20b-MXFP4.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "MXFP4".into(),
            size_bytes: 12_109_566_624,
            total_params_b: 20.9,
            active_params_b: 3.6,
            context_length: 131_072,
            kv_bytes_per_token_f16: 24_576, // 12 full + 12 SWA-128 layers, 8 kv_heads * 64 head_dim * 4B
            num_layers: 24,
            quality_tier: 5,
            supports_thinking: true,
            supports_tools: true,
            notes: "Open-weight 20.9B MoE (3.6B active, native MXFP4) with tiny KV footprint, reasoning & tool calling for 16 GB+ GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Mistral-Small-3.2-24B-Instruct-2506-GGUF:Q4_K_M".into(),
            display_name: "Mistral Small 3.2 24B Instruct".into(),
            hf_repo: "unsloth/Mistral-Small-3.2-24B-Instruct-2506-GGUF".into(),
            hf_file: "Mistral-Small-3.2-24B-Instruct-2506-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 14_334_000_000,
            total_params_b: 24.0,
            active_params_b: 24.0,
            context_length: 131_072,
            kv_bytes_per_token_f16: 163_840, // 40L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 40,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: true,
            notes: "Fast 24B non-thinking workhorse with upgraded function calling and 128K context for 24 GB GPUs.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 Coder 30B-A3B MoE".into(),
            hf_repo: "unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF".into(),
            hf_file: "Qwen3-Coder-30B-A3B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 18_556_690_000,
            total_params_b: 30.5,
            active_params_b: 3.3,
            context_length: 262_144,
            kv_bytes_per_token_f16: 98_304, // 48L * 4 kv_heads * 128 head_dim * 4B
            num_layers: 48,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: true,
            notes: "Agentic coding & tool-calling 30B MoE (3.3B active) with 256K context.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/gemma-3-27b-it-GGUF:Q4_K_M".into(),
            display_name: "Gemma 3 27B Instruct".into(),
            hf_repo: "unsloth/gemma-3-27b-it-GGUF".into(),
            hf_file: "gemma-3-27b-it-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 16_553_400_000,
            total_params_b: 27.0,
            active_params_b: 27.0,
            context_length: 131_072,
            kv_bytes_per_token_f16: 94_208, // 10 global layers * 16 kv * 128 dim * 4B + SWA-1024 amortised
            num_layers: 62,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: false,
            notes: "Flagship Gemma 3 27B for 24 GB+ GPUs (no native OpenAI tool-calling template).".into(),
        },
        LocalModelSpec {
            model_id: "hf/Qwen/Qwen3-32B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3 32B".into(),
            hf_repo: "Qwen/Qwen3-32B-GGUF".into(),
            hf_file: "Qwen3-32B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 19_762_150_000,
            total_params_b: 32.8,
            active_params_b: 32.8,
            context_length: 40_960,
            kv_bytes_per_token_f16: 262_144, // 64L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 64,
            quality_tier: 5,
            supports_thinking: true,
            supports_tools: true,
            notes: "Dense 32B powerhouse for 32 GB+ VRAM workstations.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Qwen3.5-35B-A3B-GGUF:Q4_K_M".into(),
            display_name: "Qwen3.5 35B-A3B MoE".into(),
            hf_repo: "unsloth/Qwen3.5-35B-A3B-GGUF".into(),
            hf_file: "Qwen3.5-35B-A3B-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 22_020_000_000,
            total_params_b: 35.0,
            active_params_b: 3.0,
            context_length: 262_144,
            kv_bytes_per_token_f16: 20_480, // Hybrid DeltaNet + 10 full GQA layers * 2 kv * 256 dim * 4B
            num_layers: 40,
            quality_tier: 5,
            supports_thinking: true,
            supports_tools: true,
            notes: "35B MoE (3B active) with ultra-low KV footprint — top-tier local intelligence for 32+ GB RAM/VRAM.".into(),
        },
        LocalModelSpec {
            model_id: "hf/unsloth/Llama-3.3-70B-Instruct-GGUF:Q4_K_M".into(),
            display_name: "Llama 3.3 70B Instruct".into(),
            hf_repo: "unsloth/Llama-3.3-70B-Instruct-GGUF".into(),
            hf_file: "Llama-3.3-70B-Instruct-Q4_K_M.gguf".into(),
            hf_extra_files: Vec::new(),
            sha256: None,
            hf_extra_sha256s: Vec::new(),
            quant: "Q4_K_M".into(),
            size_bytes: 42_520_400_000,
            total_params_b: 70.6,
            active_params_b: 70.6,
            context_length: 131_072,
            kv_bytes_per_token_f16: 327_680, // 80L * 8 kv_heads * 128 head_dim * 4B
            num_layers: 80,
            quality_tier: 5,
            supports_thinking: false,
            supports_tools: true,
            notes: "70B flagship dense model for 48-80 GB+ VRAM or 64+ GB unified workstations.".into(),
        },
    ]
}

/// Rank all catalog models for a given hardware profile, annotate downloaded/running status,
/// attach measured tok/s (feeding observed speed back into ranking score), and assign badges.
pub fn rank_models_for_hardware(
    hw: &LocalHardwareProfile,
    extra_models: &[LocalModelSpec],
    running_model_id: Option<&str>,
) -> Vec<RankedLocalModel> {
    let models_dir = super::models_dir();
    let benchmarks = BenchmarkStore::load();
    // Load community benchmark profiles ONCE for the whole ranking pass.
    let community_profiles = cached_community_benchmarks();

    let mut specs = curated_catalog();
    let mut seen_ids: BTreeSet<String> = specs
        .iter()
        .map(|s| s.model_id.to_ascii_lowercase())
        .collect();
    let mut seen_files: BTreeSet<(String, String)> = specs
        .iter()
        .map(|s| (s.hf_repo.to_ascii_lowercase(), s.hf_file.to_ascii_lowercase()))
        .collect();

    for extra in extra_models
        .iter()
        .cloned()
        .chain(load_cached_dynamic_gguf())
    {
        let id_key = extra.model_id.to_ascii_lowercase();
        let file_key = (
            extra.hf_repo.to_ascii_lowercase(),
            extra.hf_file.to_ascii_lowercase(),
        );
        if seen_ids.contains(&id_key) || seen_files.contains(&file_key) {
            continue;
        }
        seen_ids.insert(id_key);
        seen_files.insert(file_key);
        specs.push(extra);
    }

    let mut ranked: Vec<RankedLocalModel> = specs
        .into_iter()
        .map(|spec| {
            let mut estimate = hw.estimate_spec_with_profiles(&community_profiles, &spec);
            let local_path = models_dir
                .as_ref()
                .map(|d| d.join(spec.local_filename()))
                .filter(|p| p.is_file());
            let all_shards_present = local_path.is_some()
                && models_dir.as_ref().is_some_and(|d| {
                    spec.hf_extra_files
                        .iter()
                        .all(|extra| d.join(spec.local_filename_for(extra)).is_file())
                });
            let downloaded = all_shards_present;
            let local_path = if downloaded { local_path } else { None };
            let running = running_model_id.is_some_and(|r| r == spec.model_id);
            let measured_decode_tok_s = benchmarks.measured_decode_tok_s.get(&spec.model_id).copied();
            if let Some(measured) = measured_decode_tok_s {
                if estimate.fit.runnable() {
                    estimate.recommendation_score =
                        hw.recompute_score_with_measured_tps(&estimate, &spec, measured);
                }
            }
            RankedLocalModel {
                spec,
                estimate,
                downloaded,
                local_path,
                running,
                measured_decode_tok_s,
                badge: None,
                is_suggested_best: false,
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.estimate
            .fit
            .runnable()
            .cmp(&a.estimate.fit.runnable())
            .then_with(|| {
                b.estimate
                    .recommendation_score
                    .partial_cmp(&a.estimate.recommendation_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.effective_tok_s()
                    .partial_cmp(&a.effective_tok_s())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    // Mark #1 runnable model as Suggested Best.
    if let Some(best) = ranked.iter_mut().find(|m| m.estimate.fit.runnable()) {
        best.is_suggested_best = true;
        best.badge = Some("SUGGESTED BEST".into());
    }

    // Tag the fastest >=2.5B runnable model (if distinct from suggested best).
    let fastest_idx = ranked
        .iter()
        .enumerate()
        .filter(|(_, m)| m.estimate.fit.runnable() && m.spec.total_params_b >= 2.5)
        .max_by(|(ia, a), (ib, b)| {
            a.effective_tok_s()
                .partial_cmp(&b.effective_tok_s())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ib.cmp(ia))
        })
        .map(|(i, _)| i);
    if let Some(idx) = fastest_idx {
        if !ranked[idx].is_suggested_best {
            ranked[idx].badge = Some("FASTEST TOK/S".into());
        }
    }

    // Tag highest-quality runnable model achieving >= 6.0 tok/s (preferring supports_tools).
    let best_qual_idx = ranked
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
                // Tie-break in favor of earlier-ranked / earlier-curated entry.
                .then_with(|| ib.cmp(ia))
        })
        .map(|(i, _)| i);
    if let Some(idx) = best_qual_idx {
        if ranked[idx].badge.is_none() {
            ranked[idx].badge = Some("HIGHEST QUALITY".into());
        }
    }

    ranked
}

pub fn find_curated_model(selector: &str) -> Option<LocalModelSpec> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return None;
    }
    let catalog = curated_catalog();

    // 1. Exact case-insensitive matches on canonical identifiers.
    let stripped_hf = trimmed
        .strip_prefix("hf/")
        .or_else(|| trimmed.strip_prefix("HF/"))
        .unwrap_or(trimmed);
    let stripped_quant = stripped_hf.split(':').next().unwrap_or(stripped_hf);

    if let Some(found) = catalog.iter().find(|m| {
        m.model_id.eq_ignore_ascii_case(trimmed)
            || m.hf_repo.eq_ignore_ascii_case(trimmed)
            || m.hf_repo.eq_ignore_ascii_case(stripped_hf)
            || m.hf_repo.eq_ignore_ascii_case(stripped_quant)
            || m.display_name.eq_ignore_ascii_case(trimmed)
            || m.hf_file.eq_ignore_ascii_case(trimmed)
    }) {
        return Some(found.clone());
    }

    // 1b. Exact canonical matches in cached trending / user-overlay dynamic GGUF entries.
    let dynamic_gguf = load_cached_dynamic_gguf();
    if let Some(found) = dynamic_gguf.iter().find(|m| {
        m.model_id.eq_ignore_ascii_case(trimmed)
            || m.hf_repo.eq_ignore_ascii_case(trimmed)
            || m.hf_repo.eq_ignore_ascii_case(stripped_hf)
            || m.hf_repo.eq_ignore_ascii_case(stripped_quant)
            || m.display_name.eq_ignore_ascii_case(trimmed)
            || m.hf_file.eq_ignore_ascii_case(trimmed)
    }) {
        return Some(found.clone());
    }

    // 2. Tightened substring fallback: reject short (< 4 chars) or overly generic tokens
    //    (e.g. "a", "8b", "gguf", "q4_k_m", "unsloth") that would ambiguously hit arbitrary models.
    let lower = trimmed.to_ascii_lowercase();
    if lower.len() < 4
        || matches!(
            lower.as_str(),
            "gguf"
                | "q4_k_m"
                | "q4_k_s"
                | "q5_k_m"
                | "q6_k"
                | "q8_0"
                | "mxfp4"
                | "nvfp4"
                | "fp8"
                | "awq"
                | "gptq"
                | "instruct"
                | "unsloth"
                | "bartowski"
                | "ggml-org"
                | "qwen"
                | "qwen3"
                | "qwen2.5"
                | "llama"
                | "gemma"
                | "mistral"
                | "model"
                | "local"
        )
    {
        return None;
    }

    let matches: Vec<LocalModelSpec> = catalog
        .into_iter()
        .filter(|m| {
            let repo_slug = m
                .hf_repo
                .split('/')
                .nth(1)
                .unwrap_or(&m.hf_repo)
                .trim_end_matches("-GGUF")
                .trim_end_matches("-gguf")
                .to_ascii_lowercase();
            repo_slug.contains(&lower) || m.display_name.to_ascii_lowercase().contains(&lower)
        })
        .collect();

    if matches.len() == 1 {
        return matches.into_iter().next();
    }
    // If multiple models share a prefix (e.g. "qwen3-4b"), pick the shortest slug match
    // only when the query contains a digit or hyphen identifying a specific family/size.
    if !matches.is_empty() && lower.chars().any(|c| c.is_ascii_digit() || c == '-') {
        return matches
            .into_iter()
            .min_by_key(|m| m.display_name.len());
    }
    None
}

/// Parse a Hugging Face selector like `hf/owner/repo:Q5_K_M`, `https://huggingface.co/owner/repo`,
/// or `owner/repo:UD-Q4_K_XL` into `(repo_id, optional_requested_quant)`.
pub fn parse_hf_selector_quant(selector: &str) -> (&str, Option<&str>) {
    let stripped = selector
        .trim()
        .trim_start_matches("https://www.huggingface.co/")
        .trim_start_matches("http://www.huggingface.co/")
        .trim_start_matches("https://huggingface.co/")
        .trim_start_matches("http://huggingface.co/")
        .trim_start_matches("https://hf.co/")
        .trim_start_matches("http://hf.co/")
        .trim_start_matches("hf://")
        .trim_start_matches("hf/")
        .trim_start_matches("HF/");
    if let Some((repo, quant)) = stripped.split_once(':') {
        let q = quant.trim();
        (
            repo.trim_matches('/'),
            (!q.is_empty() && !q.eq_ignore_ascii_case("GGUF")).then_some(q),
        )
    } else {
        (stripped.trim_matches('/'), None)
    }
}

/// Select the best matching GGUF spec from an inspected Hugging Face repo for an optional
/// `:QUANT` suffix (e.g. from `hf/owner/repo:Q5_K_M`).
///
/// - When `requested_quant` is `None`, returns the top-ranked spec (`specs.first()`).
/// - When `requested_quant` is `Some(q)`, matches exact quant tag, normalized quant tag
///   (`-` vs `_`), or filename containing the requested quant token.
pub fn select_repo_quant(
    specs: &[LocalModelSpec],
    requested_quant: Option<&str>,
) -> Option<LocalModelSpec> {
    let Some(req) = requested_quant
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("GGUF"))
    else {
        return specs.first().cloned();
    };

    // 1. Exact case-insensitive quant match.
    if let Some(m) = specs.iter().find(|s| s.quant.eq_ignore_ascii_case(req)) {
        return Some(m.clone());
    }
    // 2. Separator-normalized quant match (e.g. Q4-K-M vs Q4_K_M).
    let req_norm = req.to_ascii_uppercase().replace('-', "_");
    if let Some(m) = specs
        .iter()
        .find(|s| s.quant.to_ascii_uppercase().replace('-', "_") == req_norm)
    {
        return Some(m.clone());
    }
    // 3. Filename / model_id substring fallback (exact token boundary preferred).
    let req_upper = req.to_ascii_uppercase();
    specs
        .iter()
        .find(|s| {
            let f_upper = s.hf_file.to_ascii_uppercase();
            f_upper.contains(&req_upper) || f_upper.replace('-', "_").contains(&req_norm)
        })
        .cloned()
}

#[derive(Clone, Debug, Default)]
struct HfGgufMeta {
    total_params: Option<u64>,
    context_length: Option<u32>,
    architecture: Option<String>,
    chat_template: Option<String>,
}

fn parse_hf_gguf_meta(val: &Value) -> HfGgufMeta {
    let g = &val["gguf"];
    if !g.is_object() {
        return HfGgufMeta::default();
    }
    HfGgufMeta {
        total_params: g["total"].as_u64().filter(|&n| n >= 100_000_000),
        context_length: g["context_length"]
            .as_u64()
            .and_then(|c| u32::try_from(c).ok())
            .filter(|&c| (2_048..=2_097_152).contains(&c)),
        architecture: g["architecture"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        chat_template: g["chat_template"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    }
}

fn is_hf_repo_gated(val: &Value) -> bool {
    match &val["gated"] {
        Value::Bool(b) => *b,
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && !t.eq_ignore_ascii_case("false")
        }
        _ => false,
    }
}

fn has_hf_token() -> bool {
    crate::colab_cli::runtime::effective_hf_token().is_some()
}

/// Live Hugging Face Hub GGUF model search (public API, optional HF_TOKEN).
pub async fn search_huggingface_gguf(
    query: &str,
    limit: usize,
) -> Result<Vec<LocalModelSpec>, String> {
    let q = query.trim();
    let hf_base = hf_base_url_checked()?;
    let client = hf_client()?;
    let url = format!(
        "{hf_base}/api/models?search={}&filter=gguf&sort=downloads&direction=-1&limit={}&expand[]=gguf&expand[]=gated",
        url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>(),
        limit.clamp(1, 20)
    );
    let resp = add_hf_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("Hugging Face search failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error("Hugging Face search failed", resp.status().as_u16()));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face search",
    )
    .await?;
    let items: Vec<Value> = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face search JSON: {e}"))?;

    let authed = has_hf_token();
    let repo_jobs: Vec<(usize, String, HfGgufMeta)> = items
        .into_iter()
        .take(limit.clamp(1, 12))
        .enumerate()
        .filter_map(|(idx, item)| {
            if !authed && is_hf_repo_gated(&item) {
                return None;
            }
            let repo_id = item["id"].as_str()?;
            if validate_hf_repo(repo_id).is_err() {
                return None;
            }
            let meta = parse_hf_gguf_meta(&item);
            Some((idx, repo_id.to_owned(), meta))
        })
        .collect();

    let mut fetched: Vec<(usize, Vec<LocalModelSpec>)> = stream::iter(repo_jobs)
        .map(|(idx, repo_id, meta)| {
            let client = client.clone();
            async move {
                let specs = fetch_repo_gguf_specs(&client, &repo_id, 2, Some(&meta))
                    .await
                    .unwrap_or_default();
                (idx, specs)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    fetched.sort_by_key(|(idx, _)| *idx);
    let mut out = Vec::new();
    for (_, mut specs) in fetched {
        out.append(&mut specs);
    }
    Ok(out)
}

/// Inspect a specific Hugging Face repo (e.g. `unsloth/Qwen3-4B-Instruct-2507-GGUF`
/// or `hf/unsloth/Qwen3-4B-Instruct-2507-GGUF:Q5_K_M`) and return ranked GGUF file specs
/// with exact byte sizes and metadata.
pub async fn inspect_huggingface_repo(repo_id: &str) -> Result<Vec<LocalModelSpec>, String> {
    let (repo, _) = parse_hf_selector_quant(repo_id);
    validate_hf_repo(repo)?;
    let hf_base = hf_base_url_checked()?;
    let client = hf_client()?;

    // Fetch model metadata (/api/models/{repo}) for exact GGUF param count, context, chat template, and gated check.
    let meta_url = format!(
        "{hf_base}/api/models/{repo}?expand[]=gguf&expand[]=gated"
    );
    let mut meta = None::<HfGgufMeta>;
    if let Ok(resp) = add_hf_auth(client.get(&meta_url)).send().await {
        let status = resp.status();
        if status.is_success() {
            if let Ok(bytes) = super::read_bounded_response_bytes(
                resp,
                MAX_HF_API_RESPONSE_BYTES,
                "Hugging Face metadata",
            )
            .await
            {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if is_hf_repo_gated(&val) && !has_hf_token() {
                        return Err(format!(
                            "Hugging Face repo {repo} is gated. Set HF_TOKEN (with accepted license access) to inspect and download it."
                        ));
                    }
                    meta = Some(parse_hf_gguf_meta(&val));
                }
            }
        } else if matches!(status.as_u16(), 401 | 403 | 404 | 429) {
            return Err(hf_http_error(
                &format!("Could not inspect repo {repo}"),
                status.as_u16(),
            ));
        }
    }

    fetch_repo_gguf_specs(&client, repo, 24, meta.as_ref()).await
}

async fn fetch_tree_entries(
    client: &reqwest::Client,
    repo_id: &str,
    recursive: bool,
) -> Result<Vec<Value>, String> {
    validate_hf_repo(repo_id)?;
    let hf_base = hf_base_url_checked()?;
    let url = if recursive {
        format!("{hf_base}/api/models/{repo_id}/tree/main?recursive=true")
    } else {
        format!("{hf_base}/api/models/{repo_id}/tree/main")
    };
    let resp = add_hf_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("Could not inspect Hugging Face repo {repo_id}: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error(
            &format!("Could not list files for repo {repo_id}"),
            resp.status().as_u16(),
        ));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face file list",
    )
    .await?;
    serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face file list JSON: {e}"))
}

struct GgufCandidate {
    file: String,
    extra_files: Vec<String>,
    sha256: Option<String>,
    extra_sha256s: Vec<Option<String>>,
    size: u64,
    quant: String,
    priority: u8,
}

struct GgufShardPart {
    path: String,
    size: u64,
    sha256: Option<String>,
}

type GgufShardMap = BTreeMap<(String, u32), BTreeMap<u32, GgufShardPart>>;

fn collect_gguf_candidates(files: &[Value]) -> (Vec<GgufCandidate>, bool) {
    let mut candidates = Vec::new();
    let mut has_dirs = false;
    let mut shard_groups: GgufShardMap = BTreeMap::new();

    for f in files {
        if f["type"].as_str() == Some("directory") {
            has_dirs = true;
            continue;
        }
        let Some(path) = f["path"].as_str() else {
            continue;
        };
        if validate_hf_file(path).is_err() {
            continue;
        }
        let lower = path.to_ascii_lowercase();
        if !lower.ends_with(".gguf") || lower.ends_with(".part") {
            continue;
        }
        if is_auxiliary_or_draft_gguf(&lower) {
            continue;
        }
        let size = f["lfs"]["size"]
            .as_u64()
            .or_else(|| f["size"].as_u64())
            .unwrap_or(0);
        let sha256 = parse_valid_sha256(f["lfs"]["oid"].as_str());

        if let Some((prefix, part, total)) = parse_gguf_shard_pattern(path) {
            shard_groups
                .entry((prefix, total))
                .or_default()
                .insert(
                    part,
                    GgufShardPart {
                        path: path.to_owned(),
                        size,
                        sha256,
                    },
                );
            continue;
        }

        if size < 100_000_000 {
            continue;
        }
        let quant = infer_quant_tag(path);
        let priority = quant_priority(&quant);
        candidates.push(GgufCandidate {
            file: path.to_owned(),
            extra_files: Vec::new(),
            sha256,
            extra_sha256s: Vec::new(),
            size,
            quant,
            priority,
        });
    }

    for ((_, total), mut parts) in shard_groups {
        if parts.len() != total as usize || !(1..=total).all(|p| parts.contains_key(&p)) {
            continue;
        }
        let total_size: u64 = parts.values().map(|part| part.size).sum();
        if total_size < 100_000_000 {
            continue;
        }
        let Some(first_part) = parts.remove(&1) else {
            continue;
        };
        let mut extra_files = Vec::with_capacity((total as usize).saturating_sub(1));
        let mut extra_sha256s = Vec::with_capacity((total as usize).saturating_sub(1));
        for p in 2..=total {
            if let Some(shard) = parts.remove(&p) {
                extra_files.push(shard.path);
                extra_sha256s.push(shard.sha256);
            }
        }
        let quant = infer_quant_tag(&first_part.path);
        let priority = quant_priority(&quant);
        candidates.push(GgufCandidate {
            file: first_part.path,
            extra_files,
            sha256: first_part.sha256,
            extra_sha256s,
            size: total_size,
            quant,
            priority,
        });
    }

    candidates.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.size.cmp(&b.size)));
    (candidates, has_dirs)
}

fn is_auxiliary_or_draft_gguf(lower_path: &str) -> bool {
    let file_name = Path::new(lower_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(lower_path);
    for needle in [
        "mmproj",
        "projector",
        "imatrix",
        "vocab",
        "dflash",
        "dspark",
        "medusa",
        "draft",
        "eagle",
        "ngram",
        "head-pilot",
        "head_pilot",
        "speculator",
        "lora",
        "adapter",
        "peft",
        "-ple-",
        "_ple_",
    ] {
        if file_name.contains(needle)
            || lower_path.contains(&format!("/{needle}"))
            || lower_path.starts_with(&format!("{needle}/"))
        {
            return true;
        }
    }
    false
}

/// Parse multi-part split GGUF shard filenames like `foo-00001-of-00004.gguf` into
/// `(lowercase_prefix, part_number, total_parts)`.
fn parse_gguf_shard_pattern(path: &str) -> Option<(String, u32, u32)> {
    let lower = path.to_ascii_lowercase();
    let stem = lower.strip_suffix(".gguf")?;
    let of_pos = stem.rfind("-of-")?;
    let total_str = &stem[of_pos + 4..];
    if total_str.len() < 4 || !total_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let before_of = &stem[..of_pos];
    let dash_pos = before_of.rfind('-')?;
    let part_str = &before_of[dash_pos + 1..];
    if part_str.len() < 4 || !part_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let part = part_str.parse::<u32>().ok()?;
    let total = total_str.parse::<u32>().ok()?;
    if total < 2 || part == 0 || part > total {
        return None;
    }
    Some((before_of[..dash_pos].to_owned(), part, total))
}

async fn fetch_repo_gguf_specs(
    client: &reqwest::Client,
    repo_id: &str,
    max_files: usize,
    meta: Option<&HfGgufMeta>,
) -> Result<Vec<LocalModelSpec>, String> {
    let root_files = fetch_tree_entries(client, repo_id, false).await?;
    let (mut candidates, has_dirs) = collect_gguf_candidates(&root_files);

    // Fallback to recursive tree scan when root has subdirectories and no root GGUF sets.
    if candidates.is_empty() && has_dirs {
        if let Ok(rec_files) = fetch_tree_entries(client, repo_id, true).await {
            let (rec_candidates, _) = collect_gguf_candidates(&rec_files);
            candidates = rec_candidates;
        }
    }

    let (name_total_b, name_active_b) = infer_params_from_name(repo_id);
    let meta_total_b = meta.and_then(|m| m.total_params).map(|p| (p as f64) / 1e9);
    let ctx_len = meta.and_then(|m| m.context_length).unwrap_or(65_536);
    let chat_tmpl = meta.and_then(|m| m.chat_template.as_deref());
    let arch_note = meta
        .and_then(|m| m.architecture.as_deref())
        .map(|a| format!(" ({a})"))
        .unwrap_or_default();

    let supports_thinking = infer_supports_thinking(repo_id, chat_tmpl);
    let supports_tools = infer_supports_tools(repo_id, chat_tmpl);

    let short_name = repo_id
        .split('/')
        .nth(1)
        .unwrap_or(repo_id)
        .trim_end_matches("-GGUF")
        .trim_end_matches("-gguf");

    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for (idx, cand) in candidates.into_iter().take(max_files).enumerate() {
        let GgufCandidate {
            file,
            extra_files,
            sha256,
            extra_sha256s,
            size,
            quant,
            ..
        } = cand;
        let (file_total_b, file_active_b) = infer_params_from_name(&file);
        let total_b = meta_total_b
            .or(name_total_b)
            .or(file_total_b)
            .unwrap_or_else(|| {
                let est = (size as f64) / (bytes_per_param(&quant) * 1e9);
                ((est * 10.0).round() / 10.0).clamp(0.5, 500.0)
            });
        let active_b = name_active_b
            .or(file_active_b)
            .unwrap_or(total_b)
            .min(total_b);

        let base_id = format!("hf/{repo_id}:{quant}");
        let model_id = if seen_ids.insert(base_id.clone()) {
            base_id
        } else {
            let stem = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&quant);
            let alt = format!("hf/{repo_id}:{stem}");
            if seen_ids.insert(alt.clone()) {
                alt
            } else {
                let numbered = format!("hf/{repo_id}:{quant}-{}", idx + 1);
                seen_ids.insert(numbered.clone());
                numbered
            }
        };

        let shard_note = if !extra_files.is_empty() {
            format!(" ({} shards)", extra_files.len() + 1)
        } else {
            String::new()
        };

        out.push(LocalModelSpec {
            model_id,
            display_name: format!("{short_name} ({quant})"),
            hf_repo: repo_id.to_owned(),
            hf_file: file,
            hf_extra_files: extra_files,
            sha256,
            hf_extra_sha256s: extra_sha256s,
            quant,
            size_bytes: size,
            total_params_b: (total_b * 10.0).round() / 10.0,
            active_params_b: (active_b * 10.0).round() / 10.0,
            context_length: ctx_len,
            kv_bytes_per_token_f16: 0,
            num_layers: 0,
            quality_tier: quality_tier_for_params(total_b),
            supports_thinking,
            supports_tools,
            notes: format!("Hugging Face GGUF{arch_note}{shard_note} from {repo_id}"),
        });
    }
    Ok(out)
}

fn quality_tier_for_params(total_b: f64) -> u8 {
    if total_b >= 20.0 {
        5
    } else if total_b >= 7.0 {
        4
    } else if total_b >= 3.0 {
        3
    } else {
        2
    }
}

fn is_qwen3_or_newer_token(tok: &str) -> bool {
    let Some(rest) = tok.strip_prefix("qwen") else {
        return false;
    };
    let major_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    major_digits
        .parse::<u32>()
        .is_ok_and(|major| major >= 3)
}

fn infer_supports_thinking(repo_id: &str, chat_template: Option<&str>) -> bool {
    if let Some(tmpl) = chat_template {
        if tmpl.contains("<think>")
            || tmpl.contains("</think>")
            || tmpl.contains("reasoning_content")
            || tmpl.contains("<|channel|>analysis")
            || tmpl.contains("<|thought|>")
            || tmpl.contains("enable_thinking")
        {
            return true;
        }
    }
    let lower = repo_id.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|s| !s.is_empty())
        .collect();

    if tokens
        .iter()
        .any(|t| matches!(*t, "thinking" | "reasoning" | "reasoner" | "qwq" | "r1" | "z1"))
    {
        return true;
    }
    if lower.contains("gpt-oss") || lower.contains("gpt_oss") {
        return true;
    }
    let is_qwen3_plus = tokens.iter().any(|t| is_qwen3_or_newer_token(t));
    if is_qwen3_plus
        && !tokens
            .iter()
            .any(|t| matches!(*t, "instruct" | "coder" | "base" | "nothink"))
        && !lower.contains("non-thinking")
        && !lower.contains("non_thinking")
    {
        return true;
    }
    false
}

fn infer_supports_tools(repo_id: &str, chat_template: Option<&str>) -> bool {
    if let Some(tmpl) = chat_template {
        let l = tmpl.to_ascii_lowercase();
        if l.contains("tools") || l.contains("tool_call") || l.contains("function_call") {
            return true;
        }
    }
    let lower = repo_id.to_ascii_lowercase();
    if lower.contains("gemma-2") || lower.contains("gemma-3") || lower.contains("gemma2") || lower.contains("gemma3") {
        return false;
    }
    true
}

fn parse_hf_endpoint_base(raw_env: Option<&str>) -> Result<url::Url, String> {
    let raw = raw_env
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://huggingface.co".to_owned());
    let parsed = url::Url::parse(&raw)
        .map_err(|_| format!("Invalid HF_ENDPOINT URL '{raw}'."))?;
    let is_https = parsed.scheme() == "https";
    let is_loopback_http = parsed.scheme() == "http"
        && matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        );
    if (!is_https && !is_loopback_http)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "HF_ENDPOINT must use https:// (or http:// on loopback) without userinfo, query, or fragment."
                .to_owned(),
        );
    }
    Ok(parsed)
}

pub(crate) fn hf_endpoint_base() -> Result<url::Url, String> {
    let raw = std::env::var("HF_ENDPOINT").ok();
    parse_hf_endpoint_base(raw.as_deref())
}

fn parse_hf_offline_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(crate) fn is_hf_offline() -> bool {
    parse_hf_offline_flag(std::env::var("HF_HUB_OFFLINE").ok().as_deref())
}

fn hf_base_url_checked() -> Result<String, String> {
    if is_hf_offline() {
        return Err("HF_HUB_OFFLINE=1 is active; live Hugging Face Hub queries are disabled.".to_owned());
    }
    Ok(hf_endpoint_base()?.as_str().trim_end_matches('/').to_owned())
}

fn hf_client() -> Result<reqwest::Client, String> {
    if is_hf_offline() {
        return Err(
            "HF_HUB_OFFLINE=1 is active; live Hugging Face Hub queries are disabled.".to_owned(),
        );
    }
    let base = hf_endpoint_base()?;
    let allow_loopback_http = base.scheme() == "http";
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 5 {
            return attempt.error("too many redirects");
        }
        let target = attempt.url();
        if !target.username().is_empty() || target.password().is_some() {
            return attempt.error("redirect URL contains userinfo");
        }
        let allowed = match target.scheme() {
            "https" => true,
            "http" if allow_loopback_http => matches!(
                target.host_str(),
                Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
            ),
            _ => false,
        };
        if allowed {
            attempt.follow()
        } else {
            attempt.error("blocked unsafe redirect")
        }
    });
    let mut builder = crate::http_fetch::client_builder_with_env_tls(reqwest::Client::builder())
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(15))
        .redirect(redirect_policy)
        .user_agent("ai-personas/local-llm-v1");
    if !allow_loopback_http {
        builder = builder.https_only(true);
    }
    builder
        .build()
        .map_err(|e| format!("Failed initializing HTTP client: {e}"))
}

pub(crate) fn add_hf_auth(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    if let Some(token) = crate::colab_cli::runtime::effective_hf_token() {
        let t = token.trim();
        if !t.is_empty() {
            return req.bearer_auth(t);
        }
    }
    req
}

fn contains_upper_token(normalized_upper: &str, token: &str) -> bool {
    let hb = normalized_upper.as_bytes();
    let nb = token.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = normalized_upper[start..].find(token) {
        let idx = start + rel;
        let end = idx + nb.len();
        let left_ok = idx == 0 || !hb[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == hb.len() || !hb[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
        while start < normalized_upper.len() && !normalized_upper.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

/// Longest-first quantization tag recognizer covering Unsloth Dynamic (`UD-*`),
/// MXFP4, NVFP4, K-quants, I-quants, Ternary quants, legacy quants,
/// safetensors quants (`FP8`, `AWQ`, `GPTQ`, `W4A16`, `INT8`), and FP16/BF16.
fn infer_quant_tag(filename: &str) -> String {
    let upper = filename.to_ascii_uppercase();
    let normalized = upper.replace('-', "_");
    // Strict longest-first order so e.g. `UD-Q4_K_XL` matches before `Q4_K`,
    // `IQ4_XS` before `Q4`, `Q3_K_XL` before `Q3_K`, etc.
    const TAGS: &[(&str, &str)] = &[
        ("UD_Q8_K_XL", "UD-Q8_K_XL"),
        ("UD_Q6_K_XL", "UD-Q6_K_XL"),
        ("UD_Q5_K_XL", "UD-Q5_K_XL"),
        ("UD_Q4_K_XL", "UD-Q4_K_XL"),
        ("UD_Q3_K_XL", "UD-Q3_K_XL"),
        ("UD_Q2_K_XL", "UD-Q2_K_XL"),
        ("UD_IQ4_XS", "UD-IQ4_XS"),
        ("UD_IQ3_XXS", "UD-IQ3_XXS"),
        ("UD_IQ2_XXS", "UD-IQ2_XXS"),
        ("UD_IQ2_M", "UD-IQ2_M"),
        ("UD_IQ1_M", "UD-IQ1_M"),
        ("UD_IQ1_S", "UD-IQ1_S"),
        ("IQ3_XXS", "IQ3_XXS"),
        ("IQ2_XXS", "IQ2_XXS"),
        ("Q8_K_XL", "Q8_K_XL"),
        ("Q6_K_XL", "Q6_K_XL"),
        ("Q5_K_XL", "Q5_K_XL"),
        ("Q4_K_XL", "Q4_K_XL"),
        ("Q3_K_XL", "Q3_K_XL"),
        ("IQ4_XS", "IQ4_XS"),
        ("IQ4_NL", "IQ4_NL"),
        ("IQ3_XS", "IQ3_XS"),
        ("IQ2_XS", "IQ2_XS"),
        ("Q6_K_L", "Q6_K_L"),
        ("Q5_K_L", "Q5_K_L"),
        ("Q5_K_M", "Q5_K_M"),
        ("Q5_K_S", "Q5_K_S"),
        ("Q4_K_L", "Q4_K_L"),
        ("Q4_K_M", "Q4_K_M"),
        ("Q4_K_S", "Q4_K_S"),
        ("Q3_K_L", "Q3_K_L"),
        ("Q3_K_M", "Q3_K_M"),
        ("Q3_K_S", "Q3_K_S"),
        ("Q2_K_L", "Q2_K_L"),
        ("Q2_K_S", "Q2_K_S"),
        ("MXFP4", "MXFP4"),
        ("NVFP4", "NVFP4"),
        ("IQ3_M", "IQ3_M"),
        ("IQ3_S", "IQ3_S"),
        ("IQ2_M", "IQ2_M"),
        ("IQ2_S", "IQ2_S"),
        ("IQ1_M", "IQ1_M"),
        ("IQ1_S", "IQ1_S"),
        ("TQ2_0", "TQ2_0"),
        ("TQ1_0", "TQ1_0"),
        ("Q6_K", "Q6_K"),
        ("Q8_0", "Q8_0"),
        ("Q5_1", "Q5_1"),
        ("Q5_0", "Q5_0"),
        ("Q4_1", "Q4_1"),
        ("Q4_0", "Q4_0"),
        ("Q2_K", "Q2_K"),
    ];
    for &(needle, canonical) in TAGS {
        if normalized.contains(needle) {
            return canonical.to_owned();
        }
    }
    const WORD_TAGS: &[(&str, &str)] = &[
        ("W4A16", "W4A16"),
        ("AWQ", "AWQ"),
        ("GPTQ", "GPTQ"),
        ("FP8", "FP8"),
        ("INT8", "INT8"),
        ("W8A8", "INT8"),
        ("BF16", "BF16"),
        ("FP16", "F16"),
        ("F16", "F16"),
    ];
    for &(needle, canonical) in WORD_TAGS {
        if contains_upper_token(&normalized, needle) {
            return canonical.to_owned();
        }
    }
    "GGUF".to_owned()
}

fn quant_priority(quant: &str) -> u8 {
    match quant {
        "Q4_K_M" | "MXFP4" | "NVFP4" => 0,
        "UD-Q4_K_XL" | "Q4_K_L" => 1,
        "IQ4_XS" | "UD-IQ4_XS" | "IQ4_NL" | "Q4_K_S" | "AWQ" | "W4A16" => 2,
        "Q5_K_M" | "UD-Q5_K_XL" | "Q5_K_L" | "Q5_K_S" => 3,
        "Q6_K" | "UD-Q6_K_XL" | "Q6_K_L" | "FP8" => 4,
        "Q8_0" | "UD-Q8_K_XL" | "INT8" => 5,
        "Q4_0" | "Q4_1" | "Q5_0" | "Q5_1" | "GPTQ" => 6,
        "Q3_K_M" | "Q3_K_L" | "Q3_K_XL" | "UD-Q3_K_XL" | "IQ3_M" | "IQ3_XS" => 7,
        _ => 8,
    }
}

/// Approximate average bytes per parameter across GGUF and safetensors quantizations
/// for size-based fallback parameter or weight estimation.
pub(super) fn bytes_per_param(quant: &str) -> f64 {
    let q = quant.trim().to_ascii_uppercase().replace('-', "_");
    if q == "FP32" || q == "F32" {
        4.0
    } else if q == "BF16" || q == "F16" || q == "FP16" {
        2.0
    } else if q.contains("FP8") || q == "INT8" || q == "W8A8" {
        1.05
    } else if q.contains("Q8") {
        1.06
    } else if q.contains("Q6_K") {
        0.82
    } else if q.contains("Q5") {
        0.70
    } else if q.contains("NVFP4") {
        0.56
    } else if q.contains("MXFP4")
        || q.contains("AWQ")
        || q.contains("GPTQ")
        || q.contains("W4A16")
        || q == "INT4"
    {
        0.58
    } else if q.contains("Q4_K_L") || q.contains("Q4_K_XL") {
        0.64
    } else if q.contains("Q4") {
        0.60
    } else if q.contains("IQ4") {
        0.56
    } else if q.contains("Q3") || q.contains("IQ3") {
        0.46
    } else if q.contains("Q2") || q.contains("IQ2") || q.contains("TQ2") {
        0.34
    } else if q.contains("IQ1") || q.contains("TQ1") {
        0.24
    } else {
        0.62
    }
}

/// Parse `(Option<total_params_b>, Option<active_params_b>)` from a repo or filename.
/// Supports dense `7B`/`14.8B`, trillion-scale `1T`, effective-param `E4B`/`E2B` (Gemma 4),
/// sub-billion `500M`/`360M`, `30B-A3B` MoE, `8x7B` Mixtral MoE,
/// `17B-16E` / `17B-128E` Llama 4 MoE, and `gpt-oss-20b` / `gpt-oss-120b`.
fn infer_params_from_name(name: &str) -> (Option<f64>, Option<f64>) {
    let lower = name.to_ascii_lowercase();
    if lower.contains("gpt-oss-20b") || lower.contains("gpt_oss_20b") {
        return (Some(20.9), Some(3.6));
    }
    if lower.contains("gpt-oss-120b") || lower.contains("gpt_oss_120b") {
        return (Some(116.8), Some(5.1));
    }

    let upper = name.to_ascii_uppercase();
    let tokens: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|s| !s.is_empty())
        .collect();

    let mut total = None::<f64>;
    let mut active = None::<f64>;
    let mut experts = None::<f64>;

    for tok in &tokens {
        // 1. Mixtral-style NxMB (e.g. 8x7B, 8x22B)
        if let Some((lhs, rhs)) = tok.split_once('X') {
            if let (Ok(n), Some(m_str)) = (lhs.parse::<f64>(), rhs.strip_suffix('B')) {
                if let Ok(m) = m_str.parse::<f64>() {
                    if (2.0..=64.0).contains(&n) && (0.5..=200.0).contains(&m) {
                        total = Some(((n * m * 0.83) * 10.0).round() / 10.0);
                        active = Some(((2.0 * m * 0.92) * 10.0).round() / 10.0);
                        continue;
                    }
                }
            }
        }
        // 2. Active-params token like A3B, A3.6B, A22B
        if let Some(rest) = tok.strip_prefix('A').and_then(|s| s.strip_suffix('B')) {
            if let Ok(n) = rest.parse::<f64>() {
                if n > 0.2 && n < 200.0 {
                    active = Some(n);
                    continue;
                }
            }
        }
        // 2b. Effective-params token like E2B, E4B (e.g. Gemma 4 E4B)
        if let Some(rest) = tok.strip_prefix('E').and_then(|s| s.strip_suffix('B')) {
            if let Ok(n) = rest.parse::<f64>() {
                if n > 0.2 && n < 200.0 && total.is_none() {
                    total = Some(n);
                    continue;
                }
            }
        }
        // 3. Expert-count token like 16E, 128E (Llama 4 Scout / Maverick)
        if let Some(rest) = tok.strip_suffix('E') {
            if let Ok(e) = rest.parse::<f64>() {
                if (4.0..=512.0).contains(&e) {
                    experts = Some(e);
                    continue;
                }
            }
        }
        // 3b. Trillion-parameter token like 1T, 1.5T
        if let Some(rest) = tok.strip_suffix('T') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
                if let Ok(t) = rest.parse::<f64>() {
                    if (0.5..=10.0).contains(&t) && total.is_none() {
                        total = Some(((t * 1000.0) * 10.0).round() / 10.0);
                        continue;
                    }
                }
            }
        }
        // 4. Standard billions token like 4B, 7.6B, 30B, 70B
        if let Some(rest) = tok.strip_suffix('B') {
            if let Ok(n) = rest.parse::<f64>() {
                if n > 0.2 && n < 1000.0 && total.is_none() {
                    total = Some(n);
                    continue;
                }
            }
        }
        // 5. Sub-billion millions token like 500M, 360M, 135M (avoid quant tags like Q4_K_M)
        if let Some(rest) = tok.strip_suffix('M') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
                if let Ok(m) = rest.parse::<f64>() {
                    if (50.0..=999.0).contains(&m) && total.is_none() {
                        total = Some(((m / 1000.0) * 100.0).round() / 100.0);
                    }
                }
            }
        }
    }

    // Llama 4 style "<active>B-<experts>E" (e.g. 17B-16E -> 109B total / 17B active; 17B-128E -> 400B total / 17B active).
    if let (Some(base_b), Some(e)) = (total, experts) {
        if active.is_none() {
            let est_total = if (base_b - 17.0).abs() < 0.5 && (e - 16.0).abs() < 0.5 {
                109.0
            } else if (base_b - 17.0).abs() < 0.5 && (e - 128.0).abs() < 0.5 {
                400.0
            } else {
                // Rough MoE ratio when E experts share attention layers (~35% FFN weight per active expert).
                (base_b * (0.4 + 0.35 * e)).min(1000.0)
            };
            active = Some(base_b);
            total = Some((est_total * 10.0).round() / 10.0);
        }
    }

    (total, active)
}

// ============================================================================
// Dynamic Hugging Face Safetensors Inspection, Search, Discovery & TTL Cache
// ============================================================================

const HF_CATALOG_CACHE_TTL_SECS: u64 = 24 * 60 * 60; // 24 hours
static HF_CATALOG_CACHE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HfCatalogCache {
    #[serde(default)]
    gguf_updated_at_unix: u64,
    #[serde(default)]
    gguf: Vec<LocalModelSpec>,
    #[serde(default)]
    safetensors_updated_at_unix: u64,
    #[serde(default)]
    safetensors: Vec<HfSafetensorsSpec>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hf_catalog_cache_path() -> Option<PathBuf> {
    super::state_dir().and_then(|d| d.parent().map(|p| p.join("hf-catalog-cache.json")))
}

fn user_overlay_catalog_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("AI_PERSONAS_MODELS_CATALOG").filter(|v| !v.is_empty())
    {
        return Some(PathBuf::from(explicit));
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("APPDATA")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .filter(|s| !s.is_empty())
                    .map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
            })
            .map(|b| b.join("ai-personas").join("models.json"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .map(|b| b.join("ai-personas").join("models.json"))
    }
}

fn atomic_write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        crate::platform::create_private_dir_all(parent)
            .map_err(|e| format!("Failed creating cache directory: {e}"))?;
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("cache");
    let mut open_out = None;
    for _ in 0..4 {
        let mut suffix = [0u8; 8];
        getrandom::fill(&mut suffix)
            .map_err(|e| format!("Failed generating temp cache suffix: {e}"))?;
        let tmp = path.with_file_name(format!(".{stem}.{}.tmp", hex::encode(suffix)));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                open_out = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed opening temp cache file: {e}")),
        }
    }
    let (tmp, mut file) =
        open_out.ok_or_else(|| "Failed allocating unique temp cache file.".to_owned())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed setting cache file permissions: {e}"));
        }
    }
    let write_res = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing temp cache file: {e}"));
    }
    if fs::rename(&tmp, path).is_err() {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if let Err(e) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("Failed committing cache file: {e}"));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err("Failed committing cache file.".to_owned());
        }
    } else {
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
}

fn validate_local_model_spec(spec: &mut LocalModelSpec) -> bool {
    if spec.model_id.trim().is_empty()
        || validate_hf_repo(spec.hf_repo.trim()).is_err()
        || validate_hf_file(spec.hf_file.trim()).is_err()
        || !spec
            .hf_extra_files
            .iter()
            .all(|f| validate_hf_file(f.trim()).is_ok())
        || spec.size_bytes == 0
        || !spec.total_params_b.is_finite()
        || spec.total_params_b <= 0.0
    {
        return false;
    }
    spec.model_id = spec.model_id.trim().to_owned();
    spec.hf_repo = spec.hf_repo.trim().to_owned();
    spec.hf_file = spec.hf_file.trim().to_owned();
    if spec.display_name.trim().is_empty() {
        spec.display_name = format!("{} ({})", spec.hf_repo, spec.quant);
    }
    if !spec.active_params_b.is_finite()
        || spec.active_params_b <= 0.0
        || spec.active_params_b > spec.total_params_b
    {
        spec.active_params_b = spec.total_params_b;
    }
    if spec.context_length == 0 {
        spec.context_length = 32_768;
    }
    if spec.quality_tier == 0 {
        spec.quality_tier = quality_tier_for_params(spec.total_params_b);
    }
    true
}

fn validate_safetensors_spec(spec: &mut HfSafetensorsSpec) -> bool {
    if spec.model_id.trim().is_empty()
        || validate_hf_repo(spec.hf_repo.trim()).is_err()
        || !spec.size_gb.is_finite()
        || spec.size_gb <= 0.0
        || !spec.params_b.is_finite()
        || spec.params_b <= 0.0
        || !spec.min_memory_gb.is_finite()
        || spec.min_memory_gb <= 0.0
    {
        return false;
    }
    spec.model_id = spec.model_id.trim().to_owned();
    spec.hf_repo = spec.hf_repo.trim().to_owned();
    if spec.display_name.trim().is_empty() {
        spec.display_name = format!("{} ({})", spec.hf_repo, spec.quant);
    }
    if spec.quant.trim().is_empty() {
        spec.quant = "BF16".to_owned();
    }
    if !spec.active_params_b.is_finite()
        || spec.active_params_b <= 0.0
        || spec.active_params_b > spec.params_b
    {
        spec.active_params_b = spec.params_b;
    }
    if spec.context_length == 0 {
        spec.context_length = default_hf_context_length();
    }
    true
}

fn parse_user_overlay_json(bytes: &[u8]) -> (Vec<LocalModelSpec>, Vec<HfSafetensorsSpec>) {
    let Ok(root) = serde_json::from_slice::<Value>(bytes) else {
        return (Vec::new(), Vec::new());
    };
    let mut gguf_out = Vec::new();
    if let Some(items) = root.get("gguf").and_then(Value::as_array) {
        for item in items {
            if let Ok(mut spec) = serde_json::from_value::<LocalModelSpec>(item.clone()) {
                if validate_local_model_spec(&mut spec) {
                    gguf_out.push(spec);
                }
            }
        }
    }
    let mut st_out = Vec::new();
    if let Some(items) = root.get("safetensors").and_then(Value::as_array) {
        for item in items {
            if let Ok(mut spec) = serde_json::from_value::<HfSafetensorsSpec>(item.clone()) {
                if validate_safetensors_spec(&mut spec) {
                    st_out.push(spec);
                }
            }
        }
    }
    (gguf_out, st_out)
}

fn load_user_overlay_models_from_path(
    path: &Path,
) -> (Vec<LocalModelSpec>, Vec<HfSafetensorsSpec>) {
    let Ok(bytes) = fs::read(path) else {
        return (Vec::new(), Vec::new());
    };
    parse_user_overlay_json(&bytes)
}

/// Read optional user-editable JSON overlay from env `AI_PERSONAS_MODELS_CATALOG`
/// or `~/.config/ai-personas/models.json` (`{"gguf": [...], "safetensors": [...]}`).
/// Validates Hugging Face repo IDs and skips malformed entries gracefully.
pub fn load_user_overlay_models() -> (Vec<LocalModelSpec>, Vec<HfSafetensorsSpec>) {
    let Some(path) = user_overlay_catalog_path() else {
        return (Vec::new(), Vec::new());
    };
    load_user_overlay_models_from_path(&path)
}

fn load_hf_catalog_cache_raw() -> HfCatalogCache {
    let Some(path) = hf_catalog_cache_path() else {
        return HfCatalogCache::default();
    };
    let Ok(bytes) = fs::read(path) else {
        return HfCatalogCache::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn persist_hf_catalog_cache(
    gguf_update: Option<Vec<LocalModelSpec>>,
    safetensors_update: Option<Vec<HfSafetensorsSpec>>,
) {
    let Some(path) = hf_catalog_cache_path() else {
        return;
    };
    let _guard = HF_CATALOG_CACHE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut cache = load_hf_catalog_cache_raw();
    let now = now_unix_secs();
    if let Some(gguf) = gguf_update {
        cache.gguf = gguf;
        cache.gguf_updated_at_unix = now;
    }
    if let Some(safetensors) = safetensors_update {
        cache.safetensors = safetensors;
        cache.safetensors_updated_at_unix = now;
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
        let _ = atomic_write_private_file(&path, &bytes);
    }
}

/// Fast (<1ms) disk read of cached trending GGUF specs (within the 6-hour TTL)
/// merged with any valid entries from `load_user_overlay_models()`.
pub fn load_cached_dynamic_gguf() -> Vec<LocalModelSpec> {
    let (overlay_gguf, _) = load_user_overlay_models();
    let cache = load_hf_catalog_cache_raw();
    let now = now_unix_secs();
    let cache_fresh = cache.gguf_updated_at_unix > 0
        && now.saturating_sub(cache.gguf_updated_at_unix) <= HF_CATALOG_CACHE_TTL_SECS;

    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_files = BTreeSet::new();

    for mut spec in overlay_gguf {
        if !validate_local_model_spec(&mut spec) {
            continue;
        }
        let id_key = spec.model_id.to_ascii_lowercase();
        let file_key = (
            spec.hf_repo.to_ascii_lowercase(),
            spec.hf_file.to_ascii_lowercase(),
        );
        if seen_ids.insert(id_key) && seen_files.insert(file_key) {
            out.push(spec);
        }
    }

    if cache_fresh {
        for mut spec in cache.gguf {
            if !validate_local_model_spec(&mut spec) {
                continue;
            }
            let id_key = spec.model_id.to_ascii_lowercase();
            let file_key = (
                spec.hf_repo.to_ascii_lowercase(),
                spec.hf_file.to_ascii_lowercase(),
            );
            if seen_ids.contains(&id_key) || seen_files.contains(&file_key) {
                continue;
            }
            seen_ids.insert(id_key);
            seen_files.insert(file_key);
            out.push(spec);
        }
    }

    out
}

/// Fast (<1ms) disk read of cached trending safetensors specs (within the 6-hour TTL)
/// merged with any valid entries from `load_user_overlay_models()`.
pub fn load_cached_dynamic_safetensors() -> Vec<HfSafetensorsSpec> {
    let (_, overlay_st) = load_user_overlay_models();
    let cache = load_hf_catalog_cache_raw();
    let now = now_unix_secs();
    let cache_fresh = cache.safetensors_updated_at_unix > 0
        && now.saturating_sub(cache.safetensors_updated_at_unix) <= HF_CATALOG_CACHE_TTL_SECS;

    let mut out = Vec::new();
    let mut seen_repos = BTreeSet::new();

    for mut spec in overlay_st {
        if !validate_safetensors_spec(&mut spec) {
            continue;
        }
        let repo_key = spec.hf_repo.to_ascii_lowercase();
        if seen_repos.insert(repo_key) {
            out.push(spec);
        }
    }

    if cache_fresh {
        for mut spec in cache.safetensors {
            if !validate_safetensors_spec(&mut spec) {
                continue;
            }
            let repo_key = spec.hf_repo.to_ascii_lowercase();
            if seen_repos.insert(repo_key) {
                out.push(spec);
            }
        }
    }

    out
}

fn config_lookup<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    config
        .get(key)
        .filter(|v| !v.is_null())
        .or_else(|| {
            config
                .get("text_config")
                .and_then(|tc| tc.get(key))
                .filter(|v| !v.is_null())
        })
        .or_else(|| {
            config
                .get("llm_config")
                .and_then(|lc| lc.get(key))
                .filter(|v| !v.is_null())
        })
}

fn dtype_element_bytes(dtype: &str) -> Option<f64> {
    match dtype.trim().to_ascii_uppercase().as_str() {
        "F64" | "I64" | "U64" => Some(8.0),
        "F32" | "I32" | "U32" => Some(4.0),
        "BF16" | "F16" | "FP16" | "I16" | "U16" => Some(2.0),
        "F8_E4M3" | "F8_E5M2" | "FP8" | "I8" | "U8" => Some(1.0),
        "I4" | "U4" | "F4" | "FP4" => Some(0.5),
        _ => None,
    }
}

fn is_packed_4bit_quant(quant: &str) -> bool {
    matches!(
        quant.trim().to_ascii_uppercase().as_str(),
        "AWQ" | "GPTQ" | "NVFP4" | "MXFP4" | "W4A16" | "INT4"
    )
}

fn infer_quant_from_quantization_config(qcfg: &Value) -> Option<String> {
    if !qcfg.is_object() {
        return None;
    }
    let method = qcfg
        .get("quant_method")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let algo = qcfg
        .get("quant_algo")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if algo.contains("nvfp4") || algo == "fp4" {
        return Some("NVFP4".to_owned());
    }
    if algo.contains("mxfp4") {
        return Some("MXFP4".to_owned());
    }
    if algo.contains("awq") {
        return Some("AWQ".to_owned());
    }
    if algo.contains("fp8") {
        return Some("FP8".to_owned());
    }
    if algo.contains("w4a16") || algo.contains("int4") {
        return Some("W4A16".to_owned());
    }
    if algo.contains("int8") || algo.contains("w8a8") {
        return Some("INT8".to_owned());
    }

    match method.as_str() {
        "fp8" | "fbgemm_fp8" | "finegrained_fp8" | "fp8_dynamic" => return Some("FP8".to_owned()),
        "awq" | "awq_marlin" => return Some("AWQ".to_owned()),
        "gptq" | "gptq_marlin" => return Some("GPTQ".to_owned()),
        "mxfp4" => return Some("MXFP4".to_owned()),
        "nvfp4" | "fp4" => return Some("NVFP4".to_owned()),
        "int8" | "smoothquant" => return Some("INT8".to_owned()),
        "w4a16" | "marlin" | "exl2" | "hqq" | "aqlm" => return Some("W4A16".to_owned()),
        "bitsandbytes" | "bnb" => {
            if qcfg.get("load_in_8bit").and_then(Value::as_bool) == Some(true) {
                return Some("INT8".to_owned());
            }
            return Some("W4A16".to_owned());
        }
        _ => {}
    }

    // Handle `compressed-tensors` / `modelopt` / generic nested quantization configs.
    let serialized = qcfg.to_string().to_ascii_lowercase();
    if serialized.contains("nvfp4") {
        return Some("NVFP4".to_owned());
    }
    if serialized.contains("mxfp4") {
        return Some("MXFP4".to_owned());
    }
    if serialized.contains("fp8") || serialized.contains("float8") {
        return Some("FP8".to_owned());
    }
    if serialized.contains("\"awq\"") {
        return Some("AWQ".to_owned());
    }
    if serialized.contains("\"gptq\"") {
        return Some("GPTQ".to_owned());
    }
    if let Some(groups) = qcfg.get("config_groups").and_then(Value::as_object) {
        for group in groups.values() {
            let weights = &group["weights"];
            let bits = weights.get("num_bits").and_then(Value::as_u64);
            let wtype = weights
                .get("type")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            match (bits, wtype.as_deref()) {
                (Some(4), Some("float")) => return Some("NVFP4".to_owned()),
                (Some(4), None) if method == "modelopt" => return Some("NVFP4".to_owned()),
                (Some(4), _) => return Some("W4A16".to_owned()),
                (Some(8), Some("float")) => return Some("FP8".to_owned()),
                (Some(8), Some("int")) => return Some("INT8".to_owned()),
                _ => {}
            }
        }
    }
    None
}

fn infer_safetensors_quant(
    repo_id: &str,
    config: Option<&Value>,
    tags: &[String],
    safetensors: Option<&Value>,
) -> String {
    let upper_norm = repo_id.to_ascii_uppercase().replace('-', "_");
    const NAME_QUANTS: &[(&str, &str)] = &[
        ("NVFP4", "NVFP4"),
        ("MXFP4", "MXFP4"),
        ("AWQ", "AWQ"),
        ("GPTQ", "GPTQ"),
        ("FP8", "FP8"),
        ("W4A16", "W4A16"),
        ("INT4", "W4A16"),
        ("INT8", "INT8"),
        ("W8A8", "INT8"),
        ("BF16", "BF16"),
        ("FP16", "FP16"),
        ("F16", "FP16"),
    ];

    let cfg_quant = config
        .and_then(|cfg| config_lookup(cfg, "quantization_config"))
        .and_then(infer_quant_from_quantization_config);

    // Prefer explicit specific quantization from config unless it fell back to generic W4A16
    // while repo name or tags specify a concrete format like NVFP4/MXFP4/AWQ/GPTQ.
    if let Some(ref q) = cfg_quant {
        if q != "W4A16" {
            return q.clone();
        }
    }

    for &(needle, canonical) in NAME_QUANTS {
        if contains_upper_token(&upper_norm, needle) {
            return canonical.to_owned();
        }
    }

    for tag in tags {
        let t = tag.trim().to_ascii_uppercase().replace('-', "_");
        for &(needle, canonical) in NAME_QUANTS {
            if t == needle || contains_upper_token(&t, needle) {
                return canonical.to_owned();
            }
        }
    }

    if let Some(q) = cfg_quant {
        return q;
    }

    if let Some(params_map) = safetensors
        .and_then(|st| st.get("parameters"))
        .and_then(Value::as_object)
    {
        let total: u64 = params_map.values().filter_map(Value::as_u64).sum();
        if total > 0 {
            let mut dominant: Option<(&str, u64)> = None;
            for (k, v) in params_map {
                if let Some(cnt) = v.as_u64() {
                    if dominant.is_none_or(|(_, prev)| cnt > prev) {
                        dominant = Some((k.as_str(), cnt));
                    }
                }
            }
            if let Some((dtype, _)) = dominant {
                match dtype.to_ascii_uppercase().as_str() {
                    "F8_E4M3" | "F8_E5M2" | "FP8" => return "FP8".to_owned(),
                    "I4" | "U4" | "F4" | "FP4" => return "W4A16".to_owned(),
                    "I8" | "U8" => return "INT8".to_owned(),
                    "BF16" => return "BF16".to_owned(),
                    "F16" | "FP16" => return "FP16".to_owned(),
                    _ => {}
                }
            }
        }
    }

    if let Some(cfg) = config {
        if let Some(dtype) = config_lookup(cfg, "torch_dtype")
            .or_else(|| config_lookup(cfg, "dtype"))
            .and_then(Value::as_str)
        {
            match dtype.trim().to_ascii_lowercase().as_str() {
                "bfloat16" | "bf16" => return "BF16".to_owned(),
                "float16" | "fp16" | "half" => return "FP16".to_owned(),
                "float8_e4m3fn" | "float8_e4m3fnuz" | "fp8" => return "FP8".to_owned(),
                _ => {}
            }
        }
    }

    "BF16".to_owned()
}

fn is_tpu_compatible_quant(quant: &str) -> bool {
    matches!(
        quant.trim().to_ascii_uppercase().as_str(),
        "BF16" | "FP16" | "F16" | "F32" | "FP8"
    )
}

fn is_tpu_compatible_arch(
    pipeline_tag: Option<&str>,
    config: Option<&Value>,
    tags: &[String],
) -> bool {
    if let Some(pt) = pipeline_tag.map(|s| s.trim().to_ascii_lowercase()) {
        if matches!(
            pt.as_str(),
            "feature-extraction"
                | "sentence-similarity"
                | "image-classification"
                | "image-segmentation"
                | "object-detection"
                | "text-to-image"
                | "image-to-image"
                | "text-to-video"
                | "automatic-speech-recognition"
                | "text-to-speech"
                | "audio-classification"
                | "zero-shot-classification"
                | "token-classification"
                | "fill-mask"
        ) {
            return false;
        }
    }
    if let Some(cfg) = config {
        if let Some(mt) = config_lookup(cfg, "model_type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
        {
            if matches!(
                mt.as_str(),
                "bert"
                    | "roberta"
                    | "xlm-roberta"
                    | "electra"
                    | "deberta"
                    | "deberta-v2"
                    | "clip"
                    | "siglip"
                    | "vit"
                    | "whisper"
                    | "wav2vec2"
                    | "hubert"
                    | "t5"
                    | "mt5"
                    | "bart"
                    | "marian"
                    | "stable-diffusion"
                    | "flux"
                    | "dit"
                    | "qwen3_5"
                    | "qwen3_next"
                    | "mamba"
                    | "mamba2"
                    | "falcon_mamba"
                    | "jamba"
                    | "rwkv"
                    | "recurrentgemma"
            ) {
                return false;
            }
        }
    }
    if tags.iter().any(|t| {
        let l = t.to_ascii_lowercase();
        matches!(
            l.as_str(),
            "sentence-transformers" | "diffusers" | "text-to-image" | "text-to-video"
        )
    }) {
        return false;
    }
    true
}

fn infer_supports_mtp(config: Option<&Value>, tags: &[String]) -> bool {
    if tags.iter().any(|t| {
        let l = t.trim().to_ascii_lowercase();
        l == "mtp" || l == "multi-token-prediction" || l == "multi_token_prediction"
    }) {
        return true;
    }
    let Some(cfg) = config else {
        return false;
    };
    for key in ["num_nextn_predict_layers", "mtp_num_hidden_layers"] {
        if config_lookup(cfg, key)
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        {
            return true;
        }
    }
    let check_obj = |obj: &serde_json::Map<String, Value>| -> bool {
        obj.iter().any(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            let is_mtp_key = kl == "mtp"
                || kl.starts_with("mtp_")
                || kl.ends_with("_mtp")
                || kl.contains("nextn_predict");
            if !is_mtp_key {
                return false;
            }
            match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_f64().is_some_and(|x| x > 0.0),
                Value::Object(m) => !m.is_empty(),
                Value::Array(a) => !a.is_empty(),
                _ => false,
            }
        })
    };
    if cfg.as_object().is_some_and(check_obj)
        || cfg
            .get("text_config")
            .and_then(Value::as_object)
            .is_some_and(check_obj)
    {
        return true;
    }
    false
}

fn extract_context_length(config: Option<&Value>, tokenizer_config: Option<&Value>) -> u32 {
    if let Some(cfg) = config {
        for key in [
            "max_position_embeddings",
            "n_positions",
            "seq_length",
            "max_seq_len",
            "model_max_length",
        ] {
            if let Some(c) = config_lookup(cfg, key)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&c| (2_048..=4_194_304).contains(&c))
            {
                return c;
            }
        }
    }
    if let Some(tok) = tokenizer_config {
        if let Some(c) = tok
            .get("model_max_length")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&c| (2_048..=4_194_304).contains(&c))
        {
            return c;
        }
    }
    default_hf_context_length()
}

fn infer_moe_active_params_b(total_params_b: f64, config: Option<&Value>) -> Option<f64> {
    let cfg = config?;
    let num_experts = config_lookup(cfg, "num_experts")
        .or_else(|| config_lookup(cfg, "n_routed_experts"))
        .or_else(|| config_lookup(cfg, "num_local_experts"))
        .and_then(Value::as_u64)
        .filter(|&e| e >= 2)?;
    let top_k = config_lookup(cfg, "num_experts_per_tok")
        .or_else(|| config_lookup(cfg, "num_selected_experts"))
        .or_else(|| config_lookup(cfg, "top_k"))
        .and_then(Value::as_u64)
        .filter(|&k| k >= 1 && k < num_experts)?;
    let shared = config_lookup(cfg, "n_shared_experts")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            if config_lookup(cfg, "shared_expert_intermediate_size")
                .and_then(Value::as_u64)
                .is_some_and(|v| v > 0)
            {
                1
            } else {
                0
            }
        });
    let eff_ratio = ((top_k + shared) as f64) / (num_experts as f64);
    let active_frac = (0.045 + 0.955 * eff_ratio).clamp(0.03, 0.95);
    Some(((total_params_b * active_frac) * 10.0).round() / 10.0)
}

fn clean_safetensors_display_name(repo_id: &str, quant: &str) -> String {
    let slug = repo_id.split('/').nth(1).unwrap_or(repo_id);
    let q_upper = quant.to_ascii_uppercase();
    let trimmed = slug
        .strip_suffix(&format!("-{q_upper}"))
        .or_else(|| slug.strip_suffix(&format!("_{q_upper}")))
        .or_else(|| slug.strip_suffix(&format!("-{}", quant.to_ascii_lowercase())))
        .or_else(|| slug.strip_suffix(&format!("_{}", quant.to_ascii_lowercase())))
        .unwrap_or(slug);
    format!("{trimmed} ({quant})")
}

/// Build an `HfSafetensorsSpec` dynamically from Hugging Face Hub API JSON metadata
/// plus optional full `config.json` and `tokenizer_config.json` payloads.
pub(crate) fn build_safetensors_spec_from_api(
    repo_id: &str,
    api_val: &Value,
    full_config: Option<&Value>,
    tokenizer_config: Option<&Value>,
) -> Option<HfSafetensorsSpec> {
    let repo = repo_id.trim();
    if validate_hf_repo(repo).is_err() {
        return None;
    }

    let tags: Vec<String> = api_val["tags"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let siblings = api_val["siblings"].as_array();
    let has_safetensors_sibling = siblings.is_some_and(|arr| {
        arr.iter().any(|s| {
            s.get("rfilename")
                .or_else(|| s.get("path"))
                .and_then(Value::as_str)
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(".safetensors"))
        })
    });
    let st_obj = api_val.get("safetensors").filter(|v| v.is_object());
    let has_st_meta = st_obj.is_some_and(|st| {
        st.get("total").and_then(Value::as_u64).is_some_and(|n| n > 0)
            || st
                .get("parameters")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
    });
    let has_st_tag = tags.iter().any(|t| t.eq_ignore_ascii_case("safetensors"));
    if !has_safetensors_sibling && !has_st_meta && !has_st_tag {
        return None;
    }

    let api_cfg = api_val.get("config").filter(|v| v.is_object());
    let effective_cfg = full_config.filter(|v| v.is_object()).or(api_cfg);
    let quant = infer_safetensors_quant(repo, effective_cfg, &tags, st_obj);
    let packed_4bit = is_packed_4bit_quant(&quant);

    const GIB: f64 = 1_073_741_824.0;

    // 1. Exact `.safetensors` byte sum from `siblings` when present.
    // Ignore duplicate `original/` or `consolidated` subdirectories when top-level shards exist.
    let has_top_level_st = siblings.is_some_and(|arr| {
        arr.iter().any(|s| {
            s.get("rfilename")
                .or_else(|| s.get("path"))
                .and_then(Value::as_str)
                .is_some_and(|p| {
                    let l = p.to_ascii_lowercase();
                    l.ends_with(".safetensors") && !l.ends_with(".part") && !l.contains('/')
                })
        })
    });
    let sibling_bytes: u64 = siblings
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    s.get("rfilename")
                        .or_else(|| s.get("path"))
                        .and_then(Value::as_str)
                        .is_some_and(|p| {
                            let l = p.to_ascii_lowercase();
                            if !l.ends_with(".safetensors") || l.ends_with(".part") {
                                return false;
                            }
                            if has_top_level_st
                                && (l.starts_with("original/")
                                    || l.starts_with("consolidated/")
                                    || l.contains("/original/"))
                            {
                                return false;
                            }
                            true
                        })
                })
                .filter_map(|s| {
                    s.get("lfs")
                        .and_then(|l| l.get("size"))
                        .and_then(Value::as_u64)
                        .or_else(|| s.get("size").and_then(Value::as_u64))
                })
                .sum()
        })
        .unwrap_or(0);

    // 2. Tensor-dtype byte sum from `safetensors.parameters`.
    // Note: Hugging Face's safetensors metadata for NVIDIA ModelOpt NVFP4 / MXFP4 models
    // stores packed 4-bit weights in U8 tensors while reporting logical parameter counts,
    // so U8/I8 elements in NVFP4/MXFP4 repos occupy ~0.56 bytes/param rather than 1.0.
    let is_fp4_packed = matches!(quant.as_str(), "NVFP4" | "MXFP4");
    let param_map_bytes: f64 = st_obj
        .and_then(|st| st.get("parameters"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(dtype, v)| {
                    let count = v.as_u64()? as f64;
                    let upper = dtype.trim().to_ascii_uppercase();
                    let bpe = if is_fp4_packed && matches!(upper.as_str(), "U8" | "I8") {
                        0.56
                    } else {
                        dtype_element_bytes(&upper)?
                    };
                    Some(count * bpe)
                })
                .sum()
        })
        .unwrap_or(0.0);

    let st_total_elems = st_obj
        .and_then(|st| st.get("total"))
        .and_then(Value::as_u64)
        .filter(|&n| n >= 50_000_000);
    let st_total_b = st_total_elems.map(|n| (n as f64) / 1e9);

    let (name_total_b, name_active_b) = infer_params_from_name(repo);

    let raw_bytes: f64 = if sibling_bytes >= 50_000_000 {
        sibling_bytes as f64
    } else if param_map_bytes >= 50_000_000.0 {
        param_map_bytes
    } else if let Some(total_elems) = st_total_elems.filter(|_| !packed_4bit) {
        (total_elems as f64) * bytes_per_param(&quant)
    } else if let Some(nb) = name_total_b {
        nb * 1e9 * bytes_per_param(&quant)
    } else if let Some(total_elems) = st_total_elems {
        (total_elems as f64) * bytes_per_param(&quant)
    } else {
        return None;
    };

    let size_gb = ((raw_bytes / GIB) * 10.0).round() / 10.0;
    let size_gb = size_gb.max(0.1);

    let raw_params_b = if packed_4bit {
        name_total_b.unwrap_or_else(|| raw_bytes / (bytes_per_param(&quant) * 1e9))
    } else if let Some(st_b) = st_total_b {
        if let Some(name_b) = name_total_b {
            // Packed checkpoints without explicit 4-bit tag report fewer tensor elements than logical params.
            if st_b < name_b * 0.65 {
                name_b
            } else {
                st_b
            }
        } else {
            st_b
        }
    } else {
        name_total_b.unwrap_or_else(|| raw_bytes / (bytes_per_param(&quant) * 1e9))
    };
    let params_b = ((raw_params_b * 10.0).round() / 10.0).clamp(0.1, 2000.0);

    let active_params_b = name_active_b
        .or_else(|| infer_moe_active_params_b(params_b, effective_cfg))
        .unwrap_or(params_b)
        .min(params_b);
    let active_params_b = ((active_params_b * 10.0).round() / 10.0).clamp(0.1, params_b);

    let api_tok_cfg = api_cfg.and_then(|c| c.get("tokenizer_config"));
    let eff_tok_cfg = tokenizer_config.or(api_tok_cfg);
    let context_length = extract_context_length(effective_cfg, eff_tok_cfg);
    let min_memory_gb = (size_gb * 1.18 + 2.0).ceil();

    let chat_template = eff_tok_cfg
        .and_then(|t| t.get("chat_template"))
        .and_then(Value::as_str);
    let supports_thinking = infer_supports_thinking(repo, chat_template);
    let supports_fp8 = quant.eq_ignore_ascii_case("FP8");
    let supports_mtp = infer_supports_mtp(effective_cfg, &tags);
    let pipeline_tag = api_val.get("pipeline_tag").and_then(Value::as_str);
    let supports_tpu = is_tpu_compatible_arch(pipeline_tag, effective_cfg, &tags)
        && is_tpu_compatible_quant(&quant)
        && min_memory_gb <= 31.25;
    let supports_gpu = true;
    let gated = is_hf_repo_gated(api_val);
    let downloads = api_val.get("downloads").and_then(Value::as_u64).unwrap_or(0);

    let arch_str = effective_cfg
        .and_then(|c| config_lookup(c, "model_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|a| format!(", {a}"))
        .unwrap_or_default();
    let moe_str = if params_b > 0.0 && (active_params_b / params_b) < 0.75 {
        format!(" / {active_params_b:.1}B active MoE")
    } else {
        String::new()
    };
    let mtp_str = if supports_mtp { ", MTP" } else { "" };
    let gated_str = if gated { ", requires HF_TOKEN" } else { "" };

    Some(HfSafetensorsSpec {
        model_id: repo.to_owned(),
        display_name: clean_safetensors_display_name(repo, &quant),
        hf_repo: repo.to_owned(),
        quant: quant.clone(),
        size_gb,
        params_b,
        active_params_b,
        context_length,
        min_memory_gb,
        supports_fp8,
        supports_tpu,
        supports_gpu,
        supports_thinking,
        supports_mtp,
        gated,
        downloads,
        notes: format!(
            "Hugging Face safetensors ({quant}, {params_b:.1}B{moe_str}, {}K ctx{arch_str}{mtp_str}{gated_str}) from {repo}",
            context_length / 1024
        ),
    })
}

fn api_config_needs_full_fetch(api_cfg: Option<&Value>) -> bool {
    let Some(cfg) = api_cfg.filter(|v| v.is_object()) else {
        return true;
    };
    let has_ctx = config_lookup(cfg, "max_position_embeddings").is_some();
    let has_quant = config_lookup(cfg, "quantization_config").is_some();
    let has_mtp = config_lookup(cfg, "num_nextn_predict_layers").is_some();
    let has_experts = config_lookup(cfg, "num_experts").is_some()
        || config_lookup(cfg, "num_experts_per_tok").is_some();
    let has_model_type = config_lookup(cfg, "model_type").is_some();
    let has_dtype = config_lookup(cfg, "torch_dtype").is_some();
    !(has_ctx && has_quant && has_mtp && has_experts && has_model_type && has_dtype)
}

async fn fetch_hf_repo_json_file(
    client: &reqwest::Client,
    repo: &str,
    filename: &str,
) -> Option<Value> {
    validate_hf_repo(repo).ok()?;
    validate_hf_file(filename).ok()?;
    let encoded_repo = repo
        .split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let encoded_file = filename
        .split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let hf_base = hf_base_url_checked().ok()?;
    let url = format!("{hf_base}/{encoded_repo}/resolve/main/{encoded_file}");
    let resp = add_hf_auth(client.get(&url)).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face repo JSON",
    )
    .await
    .ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()
}

/// Inspect any Hugging Face safetensors repository dynamically (no hardcoded model allowlist)
/// by querying the Hub API and fetching `config.json` / `tokenizer_config.json` when needed.
pub async fn inspect_huggingface_safetensors_repo(
    repo_id: &str,
) -> Result<HfSafetensorsSpec, String> {
    let (repo, _) = parse_hf_selector_quant(repo_id);
    validate_hf_repo(repo)?;
    let hf_base = hf_base_url_checked()?;
    let client = hf_client()?;
    let encoded_repo = repo
        .split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let url = format!(
        "{hf_base}/api/models/{encoded_repo}?blobs=true&expand[]=safetensors&expand[]=config&expand[]=gated&expand[]=downloads&expand[]=tags&expand[]=siblings"
    );
    let resp = add_hf_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("Could not inspect Hugging Face repo {repo}: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error(
            &format!("Could not inspect repo {repo}"),
            resp.status().as_u16(),
        ));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        &format!("Hugging Face metadata for {repo}"),
    )
    .await?;
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face metadata JSON for {repo}: {e}"))?;

    let api_cfg = val.get("config").filter(|v| v.is_object());
    let need_config = api_config_needs_full_fetch(api_cfg);
    let need_tok = api_cfg
        .and_then(|c| c.get("tokenizer_config"))
        .and_then(|t| t.get("chat_template"))
        .and_then(Value::as_str)
        .is_none();

    let (full_config, tokenizer_config) = future::join(
        async {
            if need_config {
                fetch_hf_repo_json_file(&client, repo, "config.json").await
            } else {
                None
            }
        },
        async {
            if need_tok {
                fetch_hf_repo_json_file(&client, repo, "tokenizer_config.json").await
            } else {
                None
            }
        },
    )
    .await;

    build_safetensors_spec_from_api(
        repo,
        &val,
        full_config.as_ref(),
        tokenizer_config.as_ref(),
    )
    .ok_or_else(|| format!("Hugging Face repo {repo} does not expose safetensors weights."))
}

fn looks_like_gguf_repo_name(repo_id: &str) -> bool {
    let lower = repo_id.to_ascii_lowercase();
    lower.ends_with("-gguf") || lower.ends_with("_gguf") || lower.contains("gguf")
}

/// Live Hugging Face Hub safetensors model search (public API, optional `HF_TOKEN`).
/// Builds `HfSafetensorsSpec` dynamically from API metadata with zero extra per-repo calls.
pub async fn search_huggingface_safetensors(
    query: &str,
    limit: usize,
) -> Result<Vec<HfSafetensorsSpec>, String> {
    let q = query.trim();
    let max_out = limit.clamp(1, 24);
    let fetch_lim = (max_out * 2).min(50);
    let (parsed_repo, _) = parse_hf_selector_quant(q);
    let explicit_repo = validate_hf_repo(parsed_repo).is_ok();
    let search_term = if explicit_repo { parsed_repo } else { q };

    let client = hf_client()?;
    let url = format!(
        "{}/api/models?search={}&pipeline_tag=text-generation&filter=safetensors&sort=downloads&direction=-1&limit={fetch_lim}&expand[]=safetensors&expand[]=config&expand[]=gated&expand[]=downloads&expand[]=tags",
        hf_base_url_checked()?, 
        url::form_urlencoded::byte_serialize(search_term.as_bytes()).collect::<String>()
    );
    let resp = add_hf_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("Hugging Face safetensors search failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error(
            "Hugging Face safetensors search failed",
            resp.status().as_u16(),
        ));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face safetensors search",
    )
    .await?;
    let items: Vec<Value> = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face search JSON: {e}"))?;

    let authed = has_hf_token();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in items {
        let Some(repo_id) = item["id"].as_str() else {
            continue;
        };
        if validate_hf_repo(repo_id).is_err() || looks_like_gguf_repo_name(repo_id) {
            continue;
        }
        if !authed && is_hf_repo_gated(&item) && !explicit_repo {
            continue;
        }
        let key = repo_id.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        if let Some(spec) = build_safetensors_spec_from_api(repo_id, &item, None, None) {
            out.push(spec);
            if out.len() >= max_out {
                break;
            }
        }
    }

    if out.is_empty() && explicit_repo && !looks_like_gguf_repo_name(parsed_repo) {
        if let Ok(spec) = inspect_huggingface_safetensors_repo(parsed_repo).await {
            out.push(spec);
        }
    }

    Ok(out)
}

/// Discover trending text-generation GGUF models from Hugging Face Hub,
/// fetch top GGUF specs concurrently, and persist them to the private 6-hour TTL cache.
pub async fn discover_trending_huggingface_gguf(
    limit: usize,
) -> Result<Vec<LocalModelSpec>, String> {
    let max_out = limit.clamp(1, 24);
    let fetch_lim = (max_out * 2).min(40);
    let client = hf_client()?;
    let url = format!(
        "{}/api/models?pipeline_tag=text-generation&filter=gguf&sort=trendingScore&direction=-1&limit={fetch_lim}&expand[]=gguf&expand[]=gated&expand[]=downloads", hf_base_url_checked()?
    );
    let resp = add_hf_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("Hugging Face trending GGUF discovery failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error(
            "Hugging Face trending GGUF discovery failed",
            resp.status().as_u16(),
        ));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face trending GGUF",
    )
    .await?;
    let items: Vec<Value> = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face trending GGUF JSON: {e}"))?;

    let authed = has_hf_token();
    let repo_jobs: Vec<(usize, String, HfGgufMeta)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            if !authed && is_hf_repo_gated(&item) {
                return None;
            }
            let repo_id = item["id"].as_str()?;
            if validate_hf_repo(repo_id).is_err() {
                return None;
            }
            let meta = parse_hf_gguf_meta(&item);
            Some((idx, repo_id.to_owned(), meta))
        })
        .take(max_out)
        .collect();

    let mut fetched: Vec<(usize, Vec<LocalModelSpec>)> = stream::iter(repo_jobs)
        .map(|(idx, repo_id, meta)| {
            let client = client.clone();
            async move {
                let specs = fetch_repo_gguf_specs(&client, &repo_id, 1, Some(&meta))
                    .await
                    .unwrap_or_default();
                (idx, specs)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    fetched.sort_by_key(|(idx, _)| *idx);

    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for (_, specs) in fetched {
        for spec in specs {
            let q_up = spec.quant.to_ascii_uppercase();
            if q_up.starts_with("IQ1")
                || q_up.starts_with("TQ1")
                || q_up.starts_with("IQ2")
                || q_up.starts_with("TQ2")
            {
                continue;
            }
            // Reject impossibly small partial/auxiliary GGUF files (e.g. ngram or draft heads)
            // whose file size is far below the model's parameter count at its claimed quant.
            let expected_min_bytes =
                spec.total_params_b * 1e9 * bytes_per_param(&spec.quant) * 0.48;
            if (spec.size_bytes as f64) < expected_min_bytes {
                continue;
            }
            if seen_ids.insert(spec.model_id.to_ascii_lowercase()) {
                out.push(spec);
                if out.len() >= max_out {
                    break;
                }
            }
        }
        if out.len() >= max_out {
            break;
        }
    }

    persist_hf_catalog_cache(Some(out.clone()), None);
    Ok(out)
}

async fn fetch_safetensors_api_list(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<Value>, String> {
    let resp = add_hf_auth(client.get(url))
        .send()
        .await
        .map_err(|e| format!("Hugging Face safetensors discovery failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(hf_http_error(
            "Hugging Face safetensors discovery failed",
            resp.status().as_u16(),
        ));
    }
    let raw = super::read_bounded_response_bytes(
        resp,
        MAX_HF_API_RESPONSE_BYTES,
        "Hugging Face safetensors",
    )
    .await?;
    serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid Hugging Face safetensors JSON: {e}"))
}

/// Discover trending text-generation safetensors models (including quantized FP8/AWQ/NVFP4/MXFP4
/// and popular instruct/coder/MoE models across 3B–120B+) from Hugging Face Hub and persist
/// to the private 6-hour TTL cache.
pub async fn discover_trending_huggingface_safetensors(
    limit: usize,
) -> Result<Vec<HfSafetensorsSpec>, String> {
    let max_out = limit.clamp(1, 36);
    let primary_lim = (max_out * 2).min(50);
    let quant_lim = max_out.min(20);
    let client = hf_client()?;

    let url_trending = format!(
        "{}/api/models?pipeline_tag=text-generation&filter=safetensors&sort=trendingScore&direction=-1&limit={primary_lim}&expand[]=safetensors&expand[]=config&expand[]=gated&expand[]=downloads&expand[]=tags", hf_base_url_checked()?
    );
    let url_fp8 = format!(
        "{}/api/models?search=FP8&pipeline_tag=text-generation&filter=safetensors&sort=trendingScore&direction=-1&limit={quant_lim}&expand[]=safetensors&expand[]=config&expand[]=gated&expand[]=downloads&expand[]=tags", hf_base_url_checked()?
    );
    let url_fp4_awq = format!(
        "{}/api/models?search=NVFP4&pipeline_tag=text-generation&filter=safetensors&sort=trendingScore&direction=-1&limit={quant_lim}&expand[]=safetensors&expand[]=config&expand[]=gated&expand[]=downloads&expand[]=tags", hf_base_url_checked()?
    );

    let (res_trending, res_fp8, res_fp4) = future::join3(
        fetch_safetensors_api_list(&client, &url_trending),
        fetch_safetensors_api_list(&client, &url_fp8),
        fetch_safetensors_api_list(&client, &url_fp4_awq),
    )
    .await;

    let (primary_items, fp8_items, fp4_items) = match (res_trending, res_fp8, res_fp4) {
        (Ok(primary), r_fp8, r_fp4) => (
            primary,
            r_fp8.unwrap_or_default(),
            r_fp4.unwrap_or_default(),
        ),
        (Err(_), Ok(fp8), r_fp4) => (Vec::new(), fp8, r_fp4.unwrap_or_default()),
        (Err(_), Err(_), Ok(fp4)) => (Vec::new(), Vec::new(), fp4),
        (Err(err), Err(_), Err(_)) => return Err(err),
    };

    let authed = has_hf_token();
    let is_standalone_runnable_trending = |repo_id: &str, item: &Value, spec: &HfSafetensorsSpec| -> bool {
        let repo_low = repo_id.to_ascii_lowercase();
        for bad in [
            "dflash",
            "speculator",
            "-draft",
            "_draft",
            "medusa",
            "eagle",
            "diffusion",
            "-lora",
            "_lora",
            "-adapter",
            "_adapter",
        ] {
            if repo_low.contains(bad) {
                return false;
            }
        }
        // Reject tiny draft/adapter heads that inherit a large base-model param name.
        if spec.size_gb < 1.2 && spec.params_b >= 4.0 {
            return false;
        }
        if let Some(tags) = item.get("tags").and_then(Value::as_array) {
            for tag in tags.iter().filter_map(Value::as_str) {
                let tl = tag.trim().to_ascii_lowercase();
                if matches!(
                    tl.as_str(),
                    "speculative-decoding"
                        | "dflash"
                        | "dflash2"
                        | "eagle"
                        | "medusa"
                        | "lora"
                        | "peft"
                        | "adapter"
                        | "custom_code"
                        | "diffusion"
                        | "text-diffusion"
                        | "language-flow"
                ) || tl.starts_with("base_model:adapter:")
                {
                    return false;
                }
            }
        }
        if let Some(cfg) = item.get("config").filter(|v| v.is_object()) {
            if cfg.get("auto_map").is_some_and(|v| !v.is_null()) {
                return false;
            }
            if let Some(archs) = cfg.get("architectures").and_then(Value::as_array) {
                for arch in archs.iter().filter_map(Value::as_str) {
                    let al = arch.to_ascii_lowercase();
                    if al.contains("draft")
                        || al.contains("speculator")
                        || al.contains("diffusion")
                        || al.contains("reward")
                        || al.contains("embedding")
                        || al.contains("classification")
                    {
                        return false;
                    }
                }
            }
        }
        true
    };
    let parse_items = |items: Vec<Value>| -> Vec<HfSafetensorsSpec> {
        items
            .into_iter()
            .filter_map(|item| {
                let repo_id = item["id"].as_str()?;
                if validate_hf_repo(repo_id).is_err() || looks_like_gguf_repo_name(repo_id) {
                    return None;
                }
                if !authed && is_hf_repo_gated(&item) {
                    return None;
                }
                let spec = build_safetensors_spec_from_api(repo_id, &item, None, None)?;
                if spec.params_b < 1.0 || spec.params_b > 250.0 {
                    return None;
                }
                if !is_standalone_runnable_trending(repo_id, &item, &spec) {
                    return None;
                }
                Some(spec)
            })
            .collect()
    };

    let primary_specs = parse_items(primary_items);
    let fp8_specs = parse_items(fp8_items);
    let fp4_specs = parse_items(fp4_items);

    // Interleave general trending models with quantized FP8 / NVFP4 models so high-end
    // quantized options appear alongside trending BF16 releases within `limit`.
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut p_it = primary_specs.into_iter();
    let mut f8_it = fp8_specs.into_iter();
    let mut f4_it = fp4_specs.into_iter();

    let mut push_unique = |spec: HfSafetensorsSpec, out: &mut Vec<HfSafetensorsSpec>| {
        if out.len() < max_out && seen.insert(spec.hf_repo.to_ascii_lowercase()) {
            out.push(spec);
        }
    };

    while out.len() < max_out {
        let before = out.len();
        if let Some(s) = p_it.next() {
            push_unique(s, &mut out);
        }
        if let Some(s) = p_it.next() {
            push_unique(s, &mut out);
        }
        if let Some(s) = f8_it.next() {
            push_unique(s, &mut out);
        }
        if let Some(s) = f4_it.next() {
            push_unique(s, &mut out);
        }
        if out.len() == before {
            break;
        }
    }

    persist_hf_catalog_cache(None, Some(out.clone()));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    static HF_ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn hf_endpoint_base_rejects_userinfo_query_fragment_and_plain_http() {
        assert!(parse_hf_endpoint_base(None).is_ok());
        assert!(parse_hf_endpoint_base(Some("https://hf-mirror.example.com")).is_ok());
        assert!(parse_hf_endpoint_base(Some("http://127.0.0.1:8080")).is_ok());
        assert!(parse_hf_endpoint_base(Some("https://user:pass@huggingface.co")).is_err());
        assert!(parse_hf_endpoint_base(Some("https://user@huggingface.co")).is_err());
        assert!(parse_hf_endpoint_base(Some("http://huggingface.co")).is_err());
        assert!(parse_hf_endpoint_base(Some("https://huggingface.co?x=1")).is_err());
        assert!(parse_hf_endpoint_base(Some("https://huggingface.co#frag")).is_err());
    }

    #[test]
    fn hf_hub_offline_blocks_all_catalog_and_download_network_paths() {
        let _lock = HF_ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _offline = EnvVarGuard::set("HF_HUB_OFFLINE", "1");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");

        assert!(is_hf_offline());
        assert!(hf_base_url_checked().is_err());
        assert!(hf_client().is_err());

        let spec = LocalModelSpec::custom_hf(
            None,
            "unsloth/Qwen3-4B-Instruct-2507-GGUF",
            "Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            "test",
        );
        let dl_err = spec
            .hf_download_url_for_file(&spec.hf_file)
            .expect_err("download URL must fail when HF_HUB_OFFLINE=1");
        assert!(dl_err.contains("HF_HUB_OFFLINE"));

        rt.block_on(async {
            assert!(search_huggingface_gguf("qwen", 2).await.is_err());
            assert!(inspect_huggingface_repo("unsloth/Qwen3-4B-Instruct-2507-GGUF")
                .await
                .is_err());
            assert!(discover_trending_huggingface_gguf(2).await.is_err());
            assert!(search_huggingface_safetensors("qwen", 2).await.is_err());
            assert!(inspect_huggingface_safetensors_repo("Qwen/Qwen3-8B")
                .await
                .is_err());
            assert!(discover_trending_huggingface_safetensors(2).await.is_err());

            // Also ensure fetch_tree_entries strictly honors HF_HUB_OFFLINE instead of falling back.
            let dummy_client = reqwest::Client::builder().build().expect("dummy client");
            let tree_err = fetch_tree_entries(
                &dummy_client,
                "unsloth/Qwen3-4B-Instruct-2507-GGUF",
                false,
            )
            .await
            .expect_err("fetch_tree_entries must fail when offline");
            assert!(tree_err.contains("HF_HUB_OFFLINE"));
        });
    }

    #[test]
    fn parse_gguf_shard_pattern_and_offline_flag_parsing() {
        assert!(parse_hf_offline_flag(Some("1")));
        assert!(parse_hf_offline_flag(Some("true")));
        assert!(parse_hf_offline_flag(Some("YES")));
        assert!(!parse_hf_offline_flag(Some("0")));
        assert!(!parse_hf_offline_flag(None));

        assert_eq!(
            parse_gguf_shard_pattern("Q4_K_M/model-00001-of-00003.gguf"),
            Some(("q4_k_m/model".to_owned(), 1, 3))
        );
        assert_eq!(parse_gguf_shard_pattern("model-Q4_K_M.gguf"), None);
    }
}

