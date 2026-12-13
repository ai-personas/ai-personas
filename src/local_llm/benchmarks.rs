//! Internet-sourced community `llama.cpp` (`llama-bench`) benchmark database,
//! cross-hardware / cross-model tokens-per-second (tok/s) inference engine, and
//! zero-DOM streaming SSE live loopback benchmark probe client.
//!
//! Open-source users on any GPU, Apple Silicon, or CPU machine get accurate tok/s
//! predictions *before* downloading any model — inferred from published community
//! `llama-bench` measurements across 60+ hardware classes rather than requiring
//! local benchmarking of every candidate model.
//!
//! Users and contributors can also extend or override hardware entries via
//! `~/.local/state/ai-personas/local-llm/community-benchmarks.json`.
use super::hardware::LocalHardwareProfile;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchmarkAnchor {
    /// Reference model class label (e.g. "4B Q4_K_M", "8B Q4_K_M", "30B-A3B MoE Q4_K_M").
    pub model_class: String,
    /// Active weight bytes streamed per generated token, in GiB.
    pub active_size_gb: f64,
    /// Active parameter count in billions (for prompt-processing compute scaling).
    pub active_params_b: f64,
    /// Whether this anchor is a Mixture-of-Experts model.
    pub is_moe: bool,
    /// Community-measured single-stream generation speed (`tg128`, tokens/sec).
    pub decode_tok_s: f64,
    /// Community-measured prompt processing speed (`pp512`, tokens/sec).
    pub prefill_tok_s: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HardwareBenchmarkProfile {
    pub id: String,
    pub label: String,
    pub kind: String, // "gpu", "apple_metal", "cpu"
    /// Substrings matched (all must match within a pattern group; any group matches).
    pub match_patterns: Vec<Vec<String>>,
    /// Reference memory bandwidth (GB/s) used when scaling closely related variants.
    pub ref_bandwidth_gb_s: f64,
    /// Reference physical cores (for CPU core-count prefill scaling).
    pub ref_cores: usize,
    /// Source attribution for published community results.
    pub source: String,
    pub anchors: Vec<BenchmarkAnchor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommunityTpsInference {
    pub decode_tok_s: f64,
    pub prefill_tok_s: f64,
    pub matched_profile: String,
    pub source: String,
    pub confidence: String,
}

struct MergedBenchmarksCache {
    checked_at: Instant,
    custom_path: Option<PathBuf>,
    custom_sig: Option<(Option<SystemTime>, u64)>,
    profiles: Arc<Vec<HardwareBenchmarkProfile>>,
}

static BUILTIN_PROFILES: OnceLock<Vec<HardwareBenchmarkProfile>> = OnceLock::new();
static MERGED_PROFILES_CACHE: OnceLock<Mutex<Option<MergedBenchmarksCache>>> = OnceLock::new();

fn anchor(
    model_class: &str,
    active_size_gb: f64,
    active_params_b: f64,
    is_moe: bool,
    decode_tok_s: f64,
    prefill_tok_s: f64,
) -> BenchmarkAnchor {
    BenchmarkAnchor {
        model_class: model_class.into(),
        active_size_gb,
        active_params_b,
        is_moe,
        decode_tok_s,
        prefill_tok_s,
    }
}

#[allow(clippy::too_many_arguments)]
fn profile(
    id: &str,
    label: &str,
    kind: &str,
    patterns: &[&[&str]],
    ref_bandwidth_gb_s: f64,
    ref_cores: usize,
    source: &str,
    anchors: Vec<BenchmarkAnchor>,
) -> HardwareBenchmarkProfile {
    HardwareBenchmarkProfile {
        id: id.into(),
        label: label.into(),
        kind: kind.into(),
        match_patterns: patterns
            .iter()
            .map(|group| group.iter().map(|s| (*s).to_owned()).collect())
            .collect(),
        ref_bandwidth_gb_s,
        ref_cores,
        source: source.into(),
        anchors,
    }
}

/// Optional user/community JSON override path:
/// `~/.local/state/ai-personas/local-llm/community-benchmarks.json`
pub fn custom_benchmarks_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("community-benchmarks.json"))
}

/// Cached reference to the built-in community benchmark table (initialized once per process).
pub fn builtin_community_benchmarks_ref() -> &'static [HardwareBenchmarkProfile] {
    BUILTIN_PROFILES.get_or_init(build_builtin_community_benchmarks)
}

/// Cached merged built-in + optional user-supplied `community-benchmarks.json` overrides.
/// Avoids repeated disk reads across rapid ranking/UI frames while refreshing automatically
/// if the custom override file changes.
pub fn cached_community_benchmarks() -> Arc<Vec<HardwareBenchmarkProfile>> {
    const STAT_TTL: Duration = Duration::from_secs(5);
    let cache_mutex = MERGED_PROFILES_CACHE.get_or_init(|| Mutex::new(None));
    let path = custom_benchmarks_path();
    let now = Instant::now();

    let cached_snapshot = {
        let guard = cache_mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.as_ref() {
            if entry.custom_path == path {
                if now.duration_since(entry.checked_at) < STAT_TTL {
                    return Arc::clone(&entry.profiles);
                }
                Some((entry.custom_sig, Arc::clone(&entry.profiles)))
            } else {
                None
            }
        } else {
            None
        }
    };

    let checked_at = Instant::now();
    let sig = path.as_ref().and_then(|p| {
        fs::metadata(p)
            .ok()
            .map(|m| (m.modified().ok(), m.len()))
    });

    if let Some((cached_sig, cached_profiles)) = cached_snapshot {
        if cached_sig == sig {
            let mut guard = cache_mutex
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = guard.as_mut() {
                if entry.custom_path == path && entry.custom_sig == sig {
                    entry.checked_at = checked_at;
                    return Arc::clone(&entry.profiles);
                }
            }
            return cached_profiles;
        }
    }

    let mut profiles = builtin_community_benchmarks_ref().to_vec();
    if let (Some(p), Some(_)) = (&path, &sig) {
        if let Ok(bytes) = fs::read(p) {
            if let Ok(custom) = serde_json::from_slice::<Vec<HardwareBenchmarkProfile>>(&bytes) {
                for item in custom {
                    if let Some(slot) = profiles.iter_mut().find(|x| x.id == item.id) {
                        *slot = item;
                    } else {
                        profiles.push(item);
                    }
                }
            }
        }
    }

    let arc = Arc::new(profiles);
    let mut guard = cache_mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(MergedBenchmarksCache {
        checked_at,
        custom_path: path,
        custom_sig: sig,
        profiles: Arc::clone(&arc),
    });
    arc
}

/// Load built-in internet-sourced community `llama.cpp` benchmarks merged with
/// any optional user-supplied `community-benchmarks.json` overrides.
pub fn load_community_benchmarks() -> Vec<HardwareBenchmarkProfile> {
    (*cached_community_benchmarks()).clone()
}

/// Built-in dataset of community-published `llama.cpp` (`llama-bench` `tg128` / `pp512`, `Q4_K_M`)
/// measurements compiled from `ggml-org/llama.cpp` discussions, public GPU/Apple Silicon/CPU
/// benchmark repositories, and published single-stream Q4_K_M evaluations.
pub fn builtin_community_benchmarks() -> Vec<HardwareBenchmarkProfile> {
    builtin_community_benchmarks_ref().to_vec()
}

fn build_builtin_community_benchmarks() -> Vec<HardwareBenchmarkProfile> {
    const SRC_CUDA: &str = "Community llama.cpp CUDA benchmarks (llama-bench Q4_K_M)";
    const SRC_AMD: &str = "Community llama.cpp ROCm/Vulkan benchmarks (llama-bench Q4_K_M)";
    const SRC_INTEL: &str = "Community llama.cpp Vulkan/SYCL benchmarks (llama-bench Q4_K_M)";
    const SRC_APPLE: &str = "Community llama.cpp Apple Metal benchmarks (ggml-org discussions)";
    const SRC_TPU: &str = "Google Cloud TPU vLLM / XLA serving benchmarks (Q4/INT8 equivalent)";
    const SRC_CPU: &str = "Community llama.cpp CPU benchmarks (llama-bench Q4_K_M)";

    vec![
        // ==================== NVIDIA LAPTOP GPUs (MUST PRECEDE DESKTOP) ====================
        profile(
            "nvidia-rtx-5090-laptop",
            "NVIDIA GeForce RTX 5090 Laptop GPU (24GB GDDR7)",
            "gpu",
            &[
                &["5090", "laptop"],
                &["5090", "mobile"],
                &["5090", "max-q"],
            ],
            896.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 200.0, 9800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 118.0, 5500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 68.0, 3100.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 162.0, 4300.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 34.0, 1450.0),
            ],
        ),
        profile(
            "nvidia-rtx-5080-laptop",
            "NVIDIA GeForce RTX 5080 Laptop GPU (16GB GDDR7)",
            "gpu",
            &[
                &["5080", "laptop"],
                &["5080", "mobile"],
                &["5080", "max-q"],
            ],
            896.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 185.0, 8500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 108.0, 4800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 62.0, 2700.0),
            ],
        ),
        profile(
            "nvidia-rtx-4090-laptop",
            "NVIDIA GeForce RTX 4090 Laptop GPU (16GB)",
            "gpu",
            &[
                &["4090", "laptop"],
                &["4090", "mobile"],
                &["4090", "max-q"],
            ],
            576.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 142.0, 6900.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 82.0, 3900.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 47.0, 2200.0),
            ],
        ),
        profile(
            "nvidia-rtx-4080-laptop",
            "NVIDIA GeForce RTX 4080 Laptop GPU (12GB)",
            "gpu",
            &[
                &["4080", "laptop"],
                &["4080", "mobile"],
                &["4080", "max-q"],
            ],
            432.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 125.0, 6600.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 110.0, 5400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 64.0, 3100.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 36.0, 1700.0),
            ],
        ),
        profile(
            "nvidia-rtx-4070-laptop",
            "NVIDIA GeForce RTX 4070 / 4060 Laptop GPU (8GB)",
            "gpu",
            &[
                &["4070", "laptop"],
                &["4070", "mobile"],
                &["4070", "max-q"],
                &["4060", "laptop"],
                &["4060", "mobile"],
                &["4060", "max-q"],
            ],
            256.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 78.0, 3900.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 68.0, 3200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 39.0, 1800.0),
            ],
        ),
        profile(
            "nvidia-rtx-3080-laptop",
            "NVIDIA GeForce RTX 3080 / 3070 Laptop GPU (8-16GB)",
            "gpu",
            &[
                &["3080", "laptop"],
                &["3080", "mobile"],
                &["3080", "max-q"],
                &["3070", "laptop"],
                &["3070", "mobile"],
                &["3070", "max-q"],
            ],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 116.0, 4200.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 102.0, 3500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 60.0, 2000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 34.0, 1100.0),
            ],
        ),
        profile(
            "nvidia-rtx-3060-laptop",
            "NVIDIA GeForce RTX 3060 Laptop GPU (6GB)",
            "gpu",
            &[
                &["3060", "laptop"],
                &["3060", "mobile"],
                &["3060", "max-q"],
                &["4050", "laptop"],
                &["3050", "laptop"],
            ],
            336.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 86.0, 3000.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 74.0, 2450.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 44.0, 1400.0),
            ],
        ),
        // ==================== NVIDIA DATACENTER & WORKSTATION GPUs ====================
        profile(
            "nvidia-b200",
            "NVIDIA B200 (192GB HBM3e)",
            "gpu",
            &[&["b200"]],
            8000.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 250.0, 20000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 185.0, 12000.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 130.0, 6000.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 78.0, 3100.0),
            ],
        ),
        profile(
            "nvidia-h200",
            "NVIDIA H200 (141GB HBM3e)",
            "gpu",
            &[&["h200"]],
            4800.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 200.0, 14500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 142.0, 8800.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 98.0, 4500.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 56.0, 2250.0),
            ],
        ),
        profile(
            "nvidia-h100",
            "NVIDIA H100 (80GB HBM3)",
            "gpu",
            &[&["h100"]],
            3350.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 172.0, 13000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 115.0, 7500.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 74.0, 3800.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 40.0, 1900.0),
            ],
        ),
        profile(
            "nvidia-a100-80",
            "NVIDIA A100 (80GB HBM2e)",
            "gpu",
            &[&["a100", "80gb"], &["a100", "80g"], &["a100", "80"]],
            2039.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 140.0, 8500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 92.0, 4900.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 56.0, 2450.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 29.0, 1200.0),
            ],
        ),
        profile(
            "nvidia-a100-40",
            "NVIDIA A100 (40GB HBM2)",
            "gpu",
            &[&["a100"]],
            1555.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 118.0, 7200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 76.0, 4100.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 44.0, 2050.0),
            ],
        ),
        profile(
            "nvidia-rtx-pro-6000-blackwell",
            "NVIDIA RTX PRO 6000 Blackwell (96GB GDDR7)",
            "gpu",
            &[&["rtx pro 6000"], &["colab g4"], &["pro 6000", "blackwell"]],
            1792.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 215.0, 14500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 130.0, 8800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 92.0, 5100.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 190.0, 6800.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 54.0, 2500.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 30.0, 1250.0),
            ],
        ),
        profile(
            "nvidia-rtx-6000-ada",
            "NVIDIA RTX 6000 Ada (48GB)",
            "gpu",
            &[&["rtx 6000 ada"], &["6000 ada"]],
            960.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 126.0, 7200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 74.0, 4100.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 172.0, 5400.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 38.0, 2000.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 21.0, 1000.0),
            ],
        ),
        profile(
            "nvidia-l40s",
            "NVIDIA L40S / L40 (48GB)",
            "gpu",
            &[&["l40s"], &["l40"]],
            864.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 120.0, 7500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 70.0, 4200.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 162.0, 5200.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 35.0, 1950.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 19.5, 950.0),
            ],
        ),
        profile(
            "nvidia-rtx-a6000",
            "NVIDIA RTX A6000 (48GB)",
            "gpu",
            &[&["a6000"]],
            768.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 105.0, 5200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 60.0, 3000.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 140.0, 3800.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 31.0, 1500.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 16.5, 750.0),
            ],
        ),
        profile(
            "nvidia-a40",
            "NVIDIA A40 (48GB)",
            "gpu",
            &[&["a40"]],
            696.0,
            0,
            SRC_CUDA,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 96.0, 4500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 55.0, 2600.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 28.0, 1300.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 14.5, 650.0),
            ],
        ),
        profile(
            "nvidia-a10",
            "NVIDIA A10 / A10G (24GB)",
            "gpu",
            &[&["a10g"], &["nvidia a10"], &["tesla a10"], &["a10"]],
            600.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 145.0, 6400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 84.0, 3600.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 48.0, 2050.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 24.0, 1000.0),
            ],
        ),
        profile(
            "nvidia-l4",
            "NVIDIA L4 (24GB)",
            "gpu",
            &[&["nvidia l4"], &["tesla l4"], &["l4"]],
            300.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 80.0, 6800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 46.0, 3800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 26.0, 2150.0),
            ],
        ),
        profile(
            "nvidia-t4",
            "NVIDIA Tesla T4 (16GB)",
            "gpu",
            &[&["tesla t4"], &["nvidia t4"], &["t4"]],
            300.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 68.0, 2450.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 39.0, 1350.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 22.0, 750.0),
            ],
        ),
        // ==================== NVIDIA CONSUMER DESKTOP GPUs ====================
        profile(
            "nvidia-rtx-5090",
            "NVIDIA GeForce RTX 5090 (32GB GDDR7)",
            "gpu",
            &[&["rtx 5090"], &["5090"]],
            1792.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 320.0, 19000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 215.0, 11500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 132.0, 6500.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 245.0, 8500.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 64.0, 3000.0),
            ],
        ),
        profile(
            "nvidia-rtx-5080",
            "NVIDIA GeForce RTX 5080 (16GB GDDR7)",
            "gpu",
            &[&["rtx 5080"], &["5080"]],
            960.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 220.0, 12200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 130.0, 7000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 76.0, 4000.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 175.0, 5400.0),
            ],
        ),
        profile(
            "nvidia-rtx-5070-ti",
            "NVIDIA GeForce RTX 5070 Ti (16GB GDDR7)",
            "gpu",
            &[&["5070 ti"]],
            896.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 206.0, 11000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 122.0, 6200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 71.0, 3550.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 162.0, 4800.0),
            ],
        ),
        profile(
            "nvidia-rtx-5070",
            "NVIDIA GeForce RTX 5070 (12GB GDDR7)",
            "gpu",
            &[&["rtx 5070"], &["5070"]],
            672.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 164.0, 8400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 96.0, 4800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 54.0, 2700.0),
            ],
        ),
        profile(
            "nvidia-rtx-5060-ti",
            "NVIDIA GeForce RTX 5060 Ti (8/16GB GDDR7)",
            "gpu",
            &[&["5060 ti"]],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 130.0, 6500.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 112.0, 5400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 66.0, 3100.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 38.0, 1750.0),
            ],
        ),
        profile(
            "nvidia-rtx-5060",
            "NVIDIA GeForce RTX 5060 (8GB GDDR7)",
            "gpu",
            &[&["rtx 5060"], &["5060"]],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 126.0, 5500.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 108.0, 4550.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 64.0, 2600.0),
            ],
        ),
        profile(
            "nvidia-rtx-4090",
            "NVIDIA GeForce RTX 4090 (24GB GDDR6X)",
            "gpu",
            &[&["rtx 4090"], &["4090"]],
            1008.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 225.0, 12000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 132.0, 7100.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 78.0, 4200.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 180.0, 5500.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 40.0, 1900.0),
            ],
        ),
        profile(
            "nvidia-rtx-4080",
            "NVIDIA GeForce RTX 4080 / Super (16GB)",
            "gpu",
            &[&["rtx 4080"], &["4080"]],
            736.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 180.0, 9500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 105.0, 5400.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 58.0, 3100.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 145.0, 4200.0),
            ],
        ),
        profile(
            "nvidia-rtx-4070-ti-super",
            "NVIDIA GeForce RTX 4070 Ti Super (16GB)",
            "gpu",
            &[&["4070 ti super"]],
            672.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 164.0, 8400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 96.0, 4800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 54.0, 2700.0),
            ],
        ),
        profile(
            "nvidia-rtx-4070-ti",
            "NVIDIA GeForce RTX 4070 Ti (12GB)",
            "gpu",
            &[&["4070 ti"]],
            504.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 158.0, 8200.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 138.0, 6800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 82.0, 3900.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 46.0, 2200.0),
            ],
        ),
        profile(
            "nvidia-rtx-4070-super",
            "NVIDIA GeForce RTX 4070 Super (12GB)",
            "gpu",
            &[&["4070 super"]],
            504.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 148.0, 7400.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 130.0, 6100.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 76.0, 3500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 43.0, 1950.0),
            ],
        ),
        profile(
            "nvidia-rtx-4070",
            "NVIDIA GeForce RTX 4070 (12GB)",
            "gpu",
            &[&["rtx 4070"], &["4070"]],
            504.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 140.0, 6300.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 122.0, 5200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 72.0, 3000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 41.0, 1700.0),
            ],
        ),
        profile(
            "nvidia-rtx-4060-ti",
            "NVIDIA GeForce RTX 4060 Ti (8/16GB)",
            "gpu",
            &[&["4060 ti"]],
            288.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 92.0, 4700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 79.0, 3850.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 46.0, 2200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 26.0, 1250.0),
            ],
        ),
        profile(
            "nvidia-rtx-4060",
            "NVIDIA GeForce RTX 4060 (8GB)",
            "gpu",
            &[&["rtx 4060"], &["4060"]],
            272.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 86.0, 3450.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 74.0, 2800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 43.0, 1600.0),
            ],
        ),
        profile(
            "nvidia-rtx-3090-ti",
            "NVIDIA GeForce RTX 3090 Ti (24GB)",
            "gpu",
            &[&["3090 ti"]],
            1008.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 212.0, 7900.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 124.0, 4500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 71.0, 2650.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 168.0, 3700.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 38.0, 1250.0),
            ],
        ),
        profile(
            "nvidia-rtx-3090",
            "NVIDIA GeForce RTX 3090 (24GB)",
            "gpu",
            &[&["rtx 3090"], &["3090"]],
            936.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 196.0, 7000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 115.0, 4000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 66.0, 2400.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 156.0, 3300.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 36.0, 1100.0),
            ],
        ),
        profile(
            "nvidia-rtx-3080-ti",
            "NVIDIA GeForce RTX 3080 Ti (12GB)",
            "gpu",
            &[&["3080 ti"]],
            912.0,
            0,
            SRC_CUDA,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 190.0, 7000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 112.0, 4000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 64.0, 2300.0),
            ],
        ),
        profile(
            "nvidia-rtx-3080",
            "NVIDIA GeForce RTX 3080 (10/12GB)",
            "gpu",
            &[&["rtx 3080"], &["3080"]],
            760.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 195.0, 7500.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 172.0, 6300.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 102.0, 3600.0),
            ],
        ),
        profile(
            "nvidia-rtx-3070-ti",
            "NVIDIA GeForce RTX 3070 Ti (8GB)",
            "gpu",
            &[&["3070 ti"]],
            608.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 160.0, 5700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 142.0, 4750.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 84.0, 2700.0),
            ],
        ),
        profile(
            "nvidia-rtx-3070",
            "NVIDIA GeForce RTX 3070 (8GB)",
            "gpu",
            &[&["rtx 3070"], &["3070"]],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 128.0, 5100.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 112.0, 4200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 66.0, 2400.0),
            ],
        ),
        profile(
            "nvidia-rtx-3060-ti",
            "NVIDIA GeForce RTX 3060 Ti (8GB)",
            "gpu",
            &[&["3060 ti"]],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 122.0, 4700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 107.0, 3850.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 63.0, 2200.0),
            ],
        ),
        profile(
            "nvidia-rtx-3060",
            "NVIDIA GeForce RTX 3060 (12GB)",
            "gpu",
            &[&["rtx 3060"], &["3060"]],
            360.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 105.0, 4100.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 92.0, 3350.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 54.0, 1900.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 30.0, 1050.0),
            ],
        ),
        profile(
            "nvidia-rtx-3050",
            "NVIDIA GeForce RTX 3050 / Entry CUDA (6-8GB)",
            "gpu",
            &[&["rtx 3050"], &["3050"], &["gtx 1660"]],
            224.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 64.0, 1850.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 55.0, 1500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 32.0, 850.0),
            ],
        ),
        profile(
            "nvidia-rtx-2080-ti",
            "NVIDIA GeForce RTX 2080 Ti (11GB)",
            "gpu",
            &[&["2080 ti"]],
            616.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 145.0, 4700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 128.0, 3850.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 75.0, 2200.0),
            ],
        ),
        profile(
            "nvidia-rtx-2080",
            "NVIDIA GeForce RTX 2080 / Super (8GB)",
            "gpu",
            &[&["rtx 2080"], &["2080"]],
            496.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 118.0, 3650.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 102.0, 3000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 60.0, 1700.0),
            ],
        ),
        profile(
            "nvidia-rtx-2070",
            "NVIDIA GeForce RTX 2070 / Super (8GB)",
            "gpu",
            &[&["rtx 2070"], &["2070"]],
            448.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 108.0, 3200.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 94.0, 2650.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 55.0, 1500.0),
            ],
        ),
        profile(
            "nvidia-rtx-2060",
            "NVIDIA GeForce RTX 2060 / Super (6-12GB)",
            "gpu",
            &[&["rtx 2060"], &["2060"]],
            336.0,
            0,
            SRC_CUDA,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 92.0, 2600.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 80.0, 2100.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 48.0, 1200.0),
            ],
        ),
        // ==================== AMD RADEON / INSTINCT / STRIX HALO GPUs ====================
        profile(
            "amd-mi300x",
            "AMD Instinct MI300X (192GB HBM3)",
            "gpu",
            &[&["mi300x"]],
            5300.0,
            0,
            SRC_AMD,
            vec![
                anchor("8B Q4_K_M", 4.7, 8.0, false, 195.0, 8000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 140.0, 4800.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 96.0, 2600.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 52.0, 1300.0),
            ],
        ),
        profile(
            "amd-rx-7900-xtx",
            "AMD Radeon RX 7900 XTX (24GB)",
            "gpu",
            &[&["7900 xtx"]],
            960.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 195.0, 6200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 122.0, 3500.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 64.0, 1900.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 150.0, 2700.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 37.0, 900.0),
            ],
        ),
        profile(
            "amd-rx-7900-xt",
            "AMD Radeon RX 7900 XT (20GB)",
            "gpu",
            &[&["7900 xt"]],
            800.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 168.0, 5100.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 102.0, 2900.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 54.0, 1600.0),
            ],
        ),
        profile(
            "amd-rx-9070-xt",
            "AMD Radeon RX 9070 XT (16GB RDNA4)",
            "gpu",
            &[&["9070 xt"]],
            640.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 142.0, 4300.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 84.0, 2400.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 46.0, 1320.0),
            ],
        ),
        profile(
            "amd-rx-9070",
            "AMD Radeon RX 9070 (16GB RDNA4)",
            "gpu",
            &[&["9070"]],
            640.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 136.0, 3600.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 80.0, 2000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 44.0, 1100.0),
            ],
        ),
        profile(
            "amd-rx-7900-gre",
            "AMD Radeon RX 7900 GRE (16GB)",
            "gpu",
            &[&["7900 gre"]],
            576.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 130.0, 3900.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 78.0, 2200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 42.0, 1200.0),
            ],
        ),
        profile(
            "amd-rx-7800-xt",
            "AMD Radeon RX 7800 XT (16GB)",
            "gpu",
            &[&["7800 xt"]],
            624.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 134.0, 2950.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 80.0, 1650.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 44.0, 920.0),
            ],
        ),
        profile(
            "amd-rx-7700-xt",
            "AMD Radeon RX 7700 XT (12GB)",
            "gpu",
            &[&["7700 xt"]],
            432.0,
            0,
            SRC_AMD,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 112.0, 2900.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 98.0, 2400.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 58.0, 1350.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 32.0, 750.0),
            ],
        ),
        profile(
            "amd-rx-7600",
            "AMD Radeon RX 7600 / XT (8-16GB)",
            "gpu",
            &[&["7600 xt"], &["rx 7600"], &["7600"]],
            288.0,
            0,
            SRC_AMD,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 74.0, 2050.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 65.0, 1680.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 38.0, 950.0),
            ],
        ),
        profile(
            "amd-rx-6900-6800",
            "AMD Radeon RX 6950 / 6900 / 6800 XT (16GB)",
            "gpu",
            &[
                &["6950 xt"],
                &["6900 xt"],
                &["6800 xt"],
                &["rx 6800"],
            ],
            512.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 128.0, 1800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 78.0, 1000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 42.0, 560.0),
            ],
        ),
        profile(
            "amd-rx-6700-xt",
            "AMD Radeon RX 6700 / 6750 XT (12GB)",
            "gpu",
            &[&["6750 xt"], &["6700 xt"], &["rx 6700"]],
            384.0,
            0,
            SRC_AMD,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 106.0, 1720.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 92.0, 1420.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 56.0, 800.0),
            ],
        ),
        profile(
            "amd-rx-6600",
            "AMD Radeon RX 6600 / 6650 XT (8GB)",
            "gpu",
            &[&["6650 xt"], &["6600 xt"], &["rx 6600"]],
            256.0,
            0,
            SRC_AMD,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 66.0, 1120.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 58.0, 920.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 34.0, 520.0),
            ],
        ),
        profile(
            "amd-strix-halo",
            "AMD Strix Halo / Ryzen AI Max+ 395 / Radeon 8060S (256 GB/s Unified)",
            "gpu",
            &[
                &["strix halo"],
                &["8060s"],
                &["8050s"],
                &["ai max+ 395"],
                &["ai max 395"],
                &["ai max+ 390"],
                &["ai max 390"],
            ],
            256.0,
            0,
            SRC_AMD,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 74.0, 4600.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 42.0, 2600.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 24.0, 1400.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 62.0, 2200.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 11.5, 650.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 5.2, 300.0),
            ],
        ),
        // ==================== INTEL ARC DISCRETE GPUs ====================
        profile(
            "intel-arc-b580",
            "Intel Arc B580 (12GB Battlemage)",
            "gpu",
            &[&["b580"]],
            456.0,
            0,
            SRC_INTEL,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 74.0, 1680.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 44.0, 950.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 23.0, 500.0),
            ],
        ),
        profile(
            "intel-arc-b570",
            "Intel Arc B570 (10GB Battlemage)",
            "gpu",
            &[&["b570"]],
            380.0,
            0,
            SRC_INTEL,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 62.0, 1320.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 36.0, 750.0),
            ],
        ),
        profile(
            "intel-arc-a770",
            "Intel Arc A770 / A750 (8-16GB Alchemist)",
            "gpu",
            &[&["a770"], &["a750"]],
            560.0,
            0,
            SRC_INTEL,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 62.0, 1850.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 36.0, 1050.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 20.0, 560.0),
            ],
        ),
        // ==================== GOOGLE CLOUD TPUs (COLAB) ====================
        profile(
            "google-tpu-v6e1",
            "Google Cloud TPU v6e-1 Trillium (31.25GB HBM)",
            "gpu",
            &[&["tpu v6e"], &["v6e1"], &["trillium"]],
            1600.0,
            0,
            SRC_TPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 225.0, 15000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 140.0, 9200.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 88.0, 5200.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 175.0, 6600.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 48.0, 2450.0),
            ],
        ),
        profile(
            "google-tpu-v5e1",
            "Google Cloud TPU v5e-1 (16GB HBM)",
            "gpu",
            &[&["tpu v5e"], &["v5e1"]],
            819.0,
            0,
            SRC_TPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 160.0, 7800.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 95.0, 4600.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 56.0, 2550.0),
            ],
        ),
        // ==================== APPLE SILICON (METAL UNIFIED MEMORY) ====================
        profile(
            "apple-m3-ultra",
            "Apple M3 Ultra (800 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m3 ultra"]],
            800.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 195.0, 8500.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 112.0, 4800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 64.0, 2700.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 125.0, 3200.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 31.0, 1200.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 14.5, 560.0),
            ],
        ),
        profile(
            "apple-m1-m2-ultra",
            "Apple M1/M2 Ultra (800 GB/s Metal)",
            "apple_metal",
            &[
                &["apple", "m2 ultra"],
                &["apple", "m1 ultra"],
                &["apple", "ultra"],
            ],
            800.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 172.0, 4900.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 98.0, 2800.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 58.0, 1600.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 110.0, 2100.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 29.0, 720.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 13.5, 340.0),
            ],
        ),
        profile(
            "apple-m4-max",
            "Apple M4 Max (546 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m4 max"]],
            546.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 145.0, 7000.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 82.0, 4000.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 46.0, 2300.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 92.0, 2700.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 21.0, 1050.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 10.0, 480.0),
            ],
        ),
        profile(
            "apple-m1-m2-m3-max",
            "Apple M1/M2/M3 Max (400 GB/s Metal)",
            "apple_metal",
            &[
                &["apple", "m3 max"],
                &["apple", "m2 max"],
                &["apple", "m1 max"],
                &["apple", "max"],
            ],
            400.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 112.0, 4200.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 64.0, 2400.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 35.0, 1350.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 74.0, 1700.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 15.5, 620.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 7.2, 290.0),
            ],
        ),
        profile(
            "apple-m4-pro",
            "Apple M4 Pro (273 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m4 pro"]],
            273.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 74.0, 3700.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 42.0, 2100.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 23.0, 1150.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 52.0, 1400.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 10.5, 520.0),
            ],
        ),
        profile(
            "apple-m1-m2-pro",
            "Apple M1/M2 Pro (200 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m2 pro"], &["apple", "m1 pro"]],
            200.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 56.0, 1950.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 32.0, 1100.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 18.0, 620.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 40.0, 780.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 7.8, 280.0),
            ],
        ),
        profile(
            "apple-m3-pro",
            "Apple M3 Pro (150 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m3 pro"], &["apple", "pro"]],
            150.0,
            0,
            SRC_APPLE,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 42.0, 1850.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 24.0, 1050.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 13.5, 580.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 31.0, 720.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 5.8, 260.0),
            ],
        ),
        profile(
            "apple-m4-base",
            "Apple M4 Base (120 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m4"]],
            120.0,
            0,
            SRC_APPLE,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 46.0, 1700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 37.0, 1350.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 19.5, 850.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 10.8, 460.0),
            ],
        ),
        profile(
            "apple-m2-m3-base",
            "Apple M2/M3 Base (100 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m3"], &["apple", "m2"]],
            100.0,
            0,
            SRC_APPLE,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 38.0, 1200.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 30.0, 950.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 16.5, 580.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 9.0, 320.0),
            ],
        ),
        profile(
            "apple-m1-base",
            "Apple M1 Base (68 GB/s Metal)",
            "apple_metal",
            &[&["apple", "m1"], &["apple"]],
            68.0,
            0,
            SRC_APPLE,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 26.0, 700.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 21.0, 550.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 11.5, 340.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 6.2, 180.0),
            ],
        ),
        // ==================== PURE CPU PLATFORMS ====================
        profile(
            "cpu-amd-epyc-ddr5",
            "AMD EPYC 9004/9005 Server (12ch DDR5 AVX-512)",
            "cpu",
            &[
                &["epyc", " 9"],
                &["epyc", "91"],
                &["epyc", "92"],
                &["epyc", "93"],
                &["epyc", "94"],
                &["epyc", "95"],
                &["epyc", "96"],
                &["epyc", "97"],
                &["epyc", "98"],
                &["epyc", "99"],
            ],
            360.0,
            32,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 78.0, 680.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 48.0, 380.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 27.0, 210.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 64.0, 430.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 13.5, 95.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 6.4, 45.0),
            ],
        ),
        profile(
            "cpu-amd-epyc-ddr4",
            "AMD EPYC 7002/7003 Server (8ch DDR4 AVX2)",
            "cpu",
            &[&["epyc"]],
            180.0,
            32,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 48.0, 390.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 28.0, 220.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 15.5, 120.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 38.0, 250.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 7.4, 55.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 3.5, 26.0),
            ],
        ),
        profile(
            "cpu-amd-threadripper-pro-ddr5",
            "AMD Threadripper PRO 7000/9000 (8ch DDR5 AVX-512)",
            "cpu",
            &[
                &["threadripper", "79", "wx"],
                &["threadripper", "99", "wx"],
            ],
            280.0,
            32,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 64.0, 570.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 38.0, 320.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 21.5, 175.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 52.0, 360.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 10.5, 80.0),
                anchor("70B Q4_K_M", 40.5, 70.6, false, 5.0, 38.0),
            ],
        ),
        profile(
            "cpu-amd-threadripper-ddr5",
            "AMD Threadripper 7000/9000 (4ch DDR5 AVX-512)",
            "cpu",
            &[&["threadripper", "79"], &["threadripper", "99"]],
            160.0,
            24,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 40.0, 490.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 23.0, 280.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 12.8, 155.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 32.0, 310.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 6.2, 70.0),
            ],
        ),
        profile(
            "cpu-amd-threadripper-pro-ddr4",
            "AMD Threadripper PRO 3000/5000 (8ch DDR4 AVX2)",
            "cpu",
            &[
                &["threadripper", "39", "wx"],
                &["threadripper", "59", "wx"],
            ],
            140.0,
            24,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 37.0, 280.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 22.0, 160.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 12.0, 88.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 29.0, 180.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 5.8, 40.0),
            ],
        ),
        profile(
            "cpu-amd-threadripper-ddr4",
            "AMD Threadripper 1000-5000 (4ch DDR4 AVX2)",
            "cpu",
            &[
                &["threadripper", "1950x"],
                &["threadripper", "2950x"],
                &["threadripper", "3960x"],
                &["threadripper", "3970x"],
                &["threadripper"],
            ],
            68.0,
            16,
            SRC_CPU,
            vec![
                anchor("1.5B Q4_K_M", 1.05, 1.5, false, 35.0, 245.0),
                anchor("3B Q4_K_M", 2.0, 3.1, false, 20.5, 132.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 16.8, 105.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 10.5, 65.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 5.6, 36.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 14.5, 75.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 2.7, 16.0),
            ],
        ),
        profile(
            "cpu-intel-xeon",
            "Intel Xeon Multi-Channel Workstation/Server",
            "cpu",
            &[&["xeon"]],
            130.0,
            16,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 34.0, 290.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 20.0, 165.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 11.0, 90.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 26.0, 185.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 5.2, 42.0),
            ],
        ),
        profile(
            "cpu-ryzen-ddr5",
            "AMD Ryzen 7000/8000/9000 (DDR5 AVX-512)",
            "cpu",
            &[
                &["ryzen", "9950"],
                &["ryzen", "9900"],
                &["ryzen", "9800"],
                &["ryzen", "9700"],
                &["ryzen", "9600"],
                &["ryzen", "7950"],
                &["ryzen", "7900"],
                &["ryzen", "7800"],
                &["ryzen", "7700"],
                &["ryzen", "7600"],
                &["ryzen", "7500"],
                &["ryzen", "8700"],
                &["ryzen", "8600"],
                &["ryzen", "7840"],
                &["ryzen", "7940"],
                &["ryzen", "7945"],
                &["ryzen", "8845"],
                &["ryzen ai"],
            ],
            75.0,
            12,
            SRC_CPU,
            vec![
                anchor("1.5B Q4_K_M", 1.05, 1.5, false, 45.0, 540.0),
                anchor("3B Q4_K_M", 2.0, 3.1, false, 26.5, 305.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 22.0, 240.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 12.0, 155.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 6.4, 90.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 18.5, 150.0),
            ],
        ),
        profile(
            "cpu-intel-ddr5",
            "Intel Core 12th/13th/14th/Ultra (DDR5)",
            "cpu",
            &[
                &["core ultra"],
                &["ultra 9"],
                &["ultra 7"],
                &["ultra 5"],
                &["14900"],
                &["14700"],
                &["14600"],
                &["14500"],
                &["13900"],
                &["13700"],
                &["13600"],
                &["13500"],
                &["12900"],
                &["12700"],
                &["12600"],
            ],
            72.0,
            12,
            SRC_CPU,
            vec![
                anchor("1.5B Q4_K_M", 1.05, 1.5, false, 42.0, 470.0),
                anchor("3B Q4_K_M", 2.0, 3.1, false, 25.0, 265.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 21.0, 210.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 11.5, 135.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 6.2, 80.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 17.0, 130.0),
            ],
        ),
        profile(
            "cpu-desktop-ddr4",
            "Desktop x86 CPU (Dual-Channel DDR4 AVX2)",
            "cpu",
            &[&["ryzen"], &["intel"], &["core"], &["amd"]],
            45.0,
            8,
            SRC_CPU,
            vec![
                anchor("1.5B Q4_K_M", 1.05, 1.5, false, 28.0, 260.0),
                anchor("3B Q4_K_M", 2.0, 3.1, false, 16.2, 145.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 13.5, 115.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 7.2, 65.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 3.8, 36.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 11.5, 68.0),
            ],
        ),
        profile(
            "cpu-snapdragon-x",
            "Qualcomm Snapdragon X Elite/Plus (LPDDR5X ARM64)",
            "cpu",
            &[&["snapdragon"], &["oryon"], &["x1e"], &["x1p"]],
            135.0,
            12,
            SRC_CPU,
            vec![
                anchor("3B Q4_K_M", 2.0, 3.1, false, 35.0, 175.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 29.0, 140.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 16.5, 80.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 9.0, 45.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 24.0, 90.0),
            ],
        ),
        profile(
            "cpu-arm-server",
            "ARM64 Server (Graviton / Ampere Altra / Neoverse)",
            "cpu",
            &[&["neoverse"], &["graviton"], &["ampere"], &["altra"]],
            220.0,
            32,
            SRC_CPU,
            vec![
                anchor("4B Q4_K_M", 2.4, 4.0, false, 54.0, 320.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 32.0, 180.0),
                anchor("14B Q4_K_M", 8.6, 14.8, false, 17.5, 100.0),
                anchor("30B-A3B MoE Q4_K_M", 2.0, 3.3, true, 42.0, 210.0),
                anchor("32B Q4_K_M", 19.0, 32.8, false, 8.5, 45.0),
            ],
        ),
        profile(
            "cpu-arm-neon",
            "ARM64 / NEON SBC CPU",
            "cpu",
            &[&["aarch64"], &["arm"], &["cortex"]],
            38.0,
            8,
            SRC_CPU,
            vec![
                anchor("1.5B Q4_K_M", 1.05, 1.5, false, 22.0, 105.0),
                anchor("3B Q4_K_M", 2.0, 3.1, false, 12.5, 58.0),
                anchor("4B Q4_K_M", 2.4, 4.0, false, 10.0, 46.0),
                anchor("8B Q4_K_M", 4.7, 8.0, false, 5.8, 26.0),
            ],
        ),
    ]
}

/// Default pre-allocated byte capacity for partial SSE line carry-over across TCP chunks.
pub const DEFAULT_SSE_LINE_BUFFER_CAP: usize = 4096;
/// Default pre-allocated byte capacity for multi-line W3C SSE `data:` frame accumulation.
pub const DEFAULT_SSE_EVENT_BUFFER_CAP: usize = 4096;
/// Hard safety cap on a single buffered SSE line or multi-line event frame during probing.
const MAX_SSE_BUFFER_BYTES: usize = 512 * 1024;
/// Default prompt used for live loopback `tok/s` benchmark probes.
const DEFAULT_BENCHMARK_PROBE_PROMPT: &str =
    "Count steadily from 1 to 64 separated by single spaces with no extra commentary.";

static BENCHMARK_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn build_benchmark_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(8)
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(60))
        .connection_verbose(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .map_err(|e| format!("Failed initializing shared benchmark HTTP client: {e}"))
}

/// Shared persistent HTTP client (`tcp_nodelay(true)` + HTTP/1.1 keep-alive connection pooling)
/// reused across benchmark probes to avoid per-probe TLS/socket setup and Nagle latency.
pub fn benchmark_http_client() -> Result<&'static reqwest::Client, String> {
    if let Some(client) = BENCHMARK_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let built = build_benchmark_http_client()?;
    let _ = BENCHMARK_HTTP_CLIENT.set(built);
    BENCHMARK_HTTP_CLIENT
        .get()
        .ok_or_else(|| "Shared benchmark HTTP client unavailable".to_owned())
}

/// Configuration for a live loopback OpenAI-compatible streaming `tok/s` benchmark probe.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchmarkProbeConfig {
    pub endpoint_base: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub prompt: String,
    pub max_tokens: u32,
    /// Optional short warmup completion count executed on the same pooled connection
    /// prior to the timed measurement pass (`0` skips warmup).
    pub warmup_tokens: u32,
    pub timeout: Duration,
}

impl BenchmarkProbeConfig {
    pub fn new(endpoint_base: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            endpoint_base: endpoint_base.into(),
            model_id: model_id.into(),
            api_key: None,
            prompt: DEFAULT_BENCHMARK_PROBE_PROMPT.to_owned(),
            max_tokens: 64,
            warmup_tokens: 0,
            timeout: Duration::from_secs(45),
        }
    }
}

/// Measured throughput and latency metrics from a streaming SSE benchmark probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkProbeMetrics {
    pub decode_tok_s: f64,
    pub prefill_tok_s: Option<f64>,
    pub server_reported_decode_tok_s: Option<f64>,
    pub ttft_ms: f64,
    pub total_ms: f64,
    pub completion_tokens: u64,
    pub prompt_tokens: Option<u64>,
    pub delta_events: u64,
    pub output_bytes: usize,
}

/// Zero-copy borrowed string wrapper that borrows `&'de str` directly from the SSE buffer
/// when JSON strings have no escape sequences and falls back to `Cow::Owned` only on escapes.
struct BorrowedStr<'a>(Cow<'a, str>);

impl<'a> BorrowedStr<'a> {
    #[inline]
    fn as_str(&self) -> &str {
        self.0.as_ref()
    }

    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedStr<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct BorrowedStrVisitor<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> serde::de::Visitor<'de> for BorrowedStrVisitor<'a> {
            type Value = BorrowedStr<'a>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a UTF-8 JSON string")
            }

            #[inline]
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(BorrowedStr(Cow::Borrowed(v)))
            }

            #[inline]
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(BorrowedStr(Cow::Owned(v.to_owned())))
            }

            #[inline]
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(BorrowedStr(Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(BorrowedStrVisitor(std::marker::PhantomData))
    }
}

#[derive(Default, Deserialize)]
struct BorrowedDelta<'a> {
    #[serde(borrow, default)]
    content: Option<BorrowedStr<'a>>,
    #[serde(borrow, default)]
    reasoning_content: Option<BorrowedStr<'a>>,
    #[serde(borrow, default)]
    reasoning: Option<BorrowedStr<'a>>,
}

#[derive(Default, Deserialize)]
struct BorrowedChoice<'a> {
    #[serde(borrow, default)]
    delta: Option<BorrowedDelta<'a>>,
    #[serde(borrow, default)]
    text: Option<BorrowedStr<'a>>,
    #[serde(borrow, default)]
    finish_reason: Option<BorrowedStr<'a>>,
}

/// Deserializes element 0 of `choices` inline on the stack without allocating a `Vec`.
#[derive(Default)]
struct FirstBorrowedChoice<'a>(Option<BorrowedChoice<'a>>);

impl<'de: 'a, 'a> Deserialize<'de> for FirstBorrowedChoice<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FirstChoiceVisitor<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> serde::de::Visitor<'de> for FirstChoiceVisitor<'a> {
            type Value = FirstBorrowedChoice<'a>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence of streaming choices")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let first = seq.next_element::<BorrowedChoice<'a>>()?;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FirstBorrowedChoice(first))
            }
        }

        deserializer.deserialize_seq(FirstChoiceVisitor(std::marker::PhantomData))
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
struct BorrowedSseUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct BorrowedLlamaTimings {
    #[serde(default)]
    prompt_n: Option<u64>,
    #[serde(default)]
    cache_n: Option<u64>,
    #[serde(default)]
    prompt_per_second: Option<f64>,
    #[serde(default)]
    predicted_n: Option<u64>,
    #[serde(default)]
    predicted_per_second: Option<f64>,
}

struct SseErrorField(Option<String>);

impl<'de> Deserialize<'de> for SseErrorField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ErrVisitor;

        impl<'de> serde::de::Visitor<'de> for ErrVisitor {
            type Value = SseErrorField;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an SSE error string or object")
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(SseErrorField(None))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(SseErrorField(None))
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(SseErrorField(
                    v.then(|| "remote SSE stream error".to_owned()),
                ))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    Ok(SseErrorField(None))
                } else {
                    Ok(SseErrorField(Some(trimmed.to_owned())))
                }
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                if v.trim().is_empty() {
                    Ok(SseErrorField(None))
                } else {
                    Ok(SseErrorField(Some(v)))
                }
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut msg: Option<String> = None;
                while let Some(key) = map.next_key::<BorrowedStr<'de>>()? {
                    if key.as_str() == "message" && msg.is_none() {
                        let val = map.next_value::<serde_json::Value>()?;
                        msg = match val {
                            serde_json::Value::String(s) => Some(s),
                            serde_json::Value::Null => None,
                            other => Some(other.to_string()),
                        };
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                let text = msg
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "remote SSE stream error".to_owned());
                Ok(SseErrorField(Some(text)))
            }
        }

        deserializer.deserialize_any(ErrVisitor)
    }
}

#[derive(Default, Deserialize)]
struct BorrowedSseChunk<'a> {
    #[serde(borrow, default)]
    choices: Option<FirstBorrowedChoice<'a>>,
    #[serde(default)]
    usage: Option<BorrowedSseUsage>,
    #[serde(default)]
    timings: Option<BorrowedLlamaTimings>,
    #[serde(default)]
    error: Option<SseErrorField>,
}

#[inline]
fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

/// Stateful streaming SSE `tok/s` accumulator using pre-allocated line and multi-line frame
/// buffers plus lightweight zero-DOM borrowed JSON token delta parsing.
pub struct SseTpsAccumulator {
    line_buf: Vec<u8>,
    event_data_buf: Vec<u8>,
    started_at: Instant,
    first_token_at: Option<Instant>,
    last_token_at: Option<Instant>,
    delta_events: u64,
    output_bytes: usize,
    usage_prompt_tokens: Option<u64>,
    usage_completion_tokens: Option<u64>,
    server_prefill_tok_s: Option<f64>,
    server_decode_tok_s: Option<f64>,
    saw_done: bool,
    finish_reason_seen: bool,
}

impl SseTpsAccumulator {
    pub fn new(started_at: Instant) -> Self {
        Self::with_capacities(
            started_at,
            DEFAULT_SSE_LINE_BUFFER_CAP,
            DEFAULT_SSE_EVENT_BUFFER_CAP,
        )
    }

    pub fn with_capacities(started_at: Instant, line_cap: usize, event_cap: usize) -> Self {
        Self {
            line_buf: Vec::with_capacity(line_cap),
            event_data_buf: Vec::with_capacity(event_cap),
            started_at,
            first_token_at: None,
            last_token_at: None,
            delta_events: 0,
            output_bytes: 0,
            usage_prompt_tokens: None,
            usage_completion_tokens: None,
            server_prefill_tok_s: None,
            server_decode_tok_s: None,
            saw_done: false,
            finish_reason_seen: false,
        }
    }

    /// Resets timing and counters while retaining pre-allocated SSE buffer capacities
    /// across warmup and multi-iteration benchmark runs.
    pub fn reset(&mut self, started_at: Instant) {
        self.line_buf.clear();
        self.event_data_buf.clear();
        self.started_at = started_at;
        self.first_token_at = None;
        self.last_token_at = None;
        self.delta_events = 0;
        self.output_bytes = 0;
        self.usage_prompt_tokens = None;
        self.usage_completion_tokens = None;
        self.server_prefill_tok_s = None;
        self.server_decode_tok_s = None;
        self.saw_done = false;
        self.finish_reason_seen = false;
    }

    #[inline]
    pub fn line_buffer_capacity(&self) -> usize {
        self.line_buf.capacity()
    }

    #[inline]
    pub fn event_buffer_capacity(&self) -> usize {
        self.event_data_buf.capacity()
    }

    #[inline]
    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    #[inline]
    pub fn saw_finish_reason(&self) -> bool {
        self.finish_reason_seen
    }

    /// Feeds a raw TCP byte chunk into the SSE parser.
    /// Complete lines inside `chunk` are parsed zero-copy directly from `chunk`; only
    /// partial lines spanning TCP packet boundaries touch `self.line_buf`.
    /// Returns `Ok(true)` once `data: [DONE]` has been observed.
    pub fn push_chunk(&mut self, chunk: &[u8], now: Instant) -> Result<bool, String> {
        if chunk.is_empty() || self.saw_done {
            return Ok(self.saw_done);
        }

        let mut cursor = 0usize;
        if !self.line_buf.is_empty() {
            if let Some(rel_nl) = chunk.iter().position(|&b| b == b'\n') {
                if self.line_buf.len() + rel_nl > MAX_SSE_BUFFER_BYTES {
                    return Err("Benchmark SSE line exceeded maximum buffer size.".into());
                }
                self.line_buf.extend_from_slice(&chunk[..rel_nl]);
                cursor = rel_nl + 1;
                let mut taken = std::mem::take(&mut self.line_buf);
                let res = self.process_raw_line(&taken, now);
                taken.clear();
                self.line_buf = taken;
                res?;
            } else {
                if self.line_buf.len() + chunk.len() > MAX_SSE_BUFFER_BYTES {
                    return Err("Benchmark SSE line exceeded maximum buffer size.".into());
                }
                self.line_buf.extend_from_slice(chunk);
                return Ok(self.saw_done);
            }
        }

        while !self.saw_done && cursor < chunk.len() {
            let rem = &chunk[cursor..];
            if let Some(rel_nl) = rem.iter().position(|&b| b == b'\n') {
                let raw_line = &rem[..rel_nl];
                cursor += rel_nl + 1;
                self.process_raw_line(raw_line, now)?;
            } else {
                if rem.len() > MAX_SSE_BUFFER_BYTES {
                    return Err("Benchmark SSE line exceeded maximum buffer size.".into());
                }
                self.line_buf.extend_from_slice(rem);
                break;
            }
        }

        Ok(self.saw_done)
    }

    fn process_raw_line(&mut self, raw_line: &[u8], now: Instant) -> Result<(), String> {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            if !self.event_data_buf.is_empty() {
                let mut taken = std::mem::take(&mut self.event_data_buf);
                let res = self.consume_complete_data_frame(&taken, now);
                taken.clear();
                self.event_data_buf = taken;
                res?;
            }
            return Ok(());
        }
        if line.starts_with(b":") {
            return Ok(());
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return Ok(());
        };
        let payload = rest.strip_prefix(b" ").unwrap_or(rest);
        let trimmed = trim_ascii_bytes(payload);

        // Zero-copy fast path for standard single-line SSE `data: [DONE]` and `data: {...}` frames.
        if self.event_data_buf.is_empty() {
            if trimmed == b"[DONE]" {
                self.saw_done = true;
                return Ok(());
            }
            if trimmed.starts_with(b"{") && trimmed.ends_with(b"}") {
                if let Some(outcome) = self.try_consume_borrowed_json(trimmed, now) {
                    return outcome;
                }
            }
        }

        let extra = payload.len() + usize::from(!self.event_data_buf.is_empty());
        if self.event_data_buf.len() + extra > MAX_SSE_BUFFER_BYTES {
            return Err("Benchmark SSE event payload exceeded maximum buffer size.".into());
        }
        if !self.event_data_buf.is_empty() {
            self.event_data_buf.push(b'\n');
        }
        self.event_data_buf.extend_from_slice(payload);
        Ok(())
    }

    fn consume_complete_data_frame(&mut self, data: &[u8], now: Instant) -> Result<(), String> {
        let trimmed = trim_ascii_bytes(data);
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed == b"[DONE]" {
            self.saw_done = true;
            return Ok(());
        }
        let json_str = std::str::from_utf8(trimmed)
            .map_err(|e| format!("Invalid UTF-8 in benchmark SSE chunk: {e}"))?;
        let parsed: BorrowedSseChunk<'_> = serde_json::from_str(json_str)
            .map_err(|e| format!("Malformed JSON in benchmark SSE chunk: {e}"))?;
        self.record_parsed_chunk(parsed, now)
    }

    fn try_consume_borrowed_json(
        &mut self,
        trimmed_json: &[u8],
        now: Instant,
    ) -> Option<Result<(), String>> {
        let json_str = std::str::from_utf8(trimmed_json).ok()?;
        let parsed = serde_json::from_str::<BorrowedSseChunk<'_>>(json_str).ok()?;
        Some(self.record_parsed_chunk(parsed, now))
    }

    fn record_parsed_chunk(
        &mut self,
        chunk: BorrowedSseChunk<'_>,
        now: Instant,
    ) -> Result<(), String> {
        if let Some(SseErrorField(Some(err_msg))) = chunk.error {
            return Err(format!("Benchmark probe SSE error: {err_msg}"));
        }

        if let Some(FirstBorrowedChoice(Some(choice))) = chunk.choices {
            let mut delta_bytes = 0usize;
            if let Some(ref delta) = choice.delta {
                if let Some(ref s) = delta.content {
                    delta_bytes += s.len();
                }
                if let Some(ref s) = delta.reasoning_content {
                    delta_bytes += s.len();
                }
                if let Some(ref s) = delta.reasoning {
                    delta_bytes += s.len();
                }
            }
            if delta_bytes == 0 {
                if let Some(ref s) = choice.text {
                    delta_bytes += s.len();
                }
            }
            if delta_bytes > 0 {
                if self.first_token_at.is_none() {
                    self.first_token_at = Some(now);
                }
                self.last_token_at = Some(now);
                self.delta_events = self.delta_events.saturating_add(1);
                self.output_bytes = self.output_bytes.saturating_add(delta_bytes);
            }
            if choice
                .finish_reason
                .as_ref()
                .is_some_and(|r| !r.is_empty())
            {
                self.finish_reason_seen = true;
            }
        }

        if let Some(usage) = chunk.usage {
            if let Some(pt) = usage.prompt_tokens.filter(|&n| n > 0) {
                self.usage_prompt_tokens = Some(pt);
            }
            if let Some(ct) = usage.completion_tokens.filter(|&n| n > 0) {
                self.usage_completion_tokens = Some(ct);
            }
        }

        if let Some(timings) = chunk.timings {
            if self.usage_prompt_tokens.is_none() {
                let prompt_total = timings
                    .prompt_n
                    .unwrap_or(0)
                    .saturating_add(timings.cache_n.unwrap_or(0));
                if prompt_total > 0 {
                    self.usage_prompt_tokens = Some(prompt_total);
                }
            }
            if self.usage_completion_tokens.is_none() {
                if let Some(pred_n) = timings.predicted_n.filter(|&n| n > 0) {
                    self.usage_completion_tokens = Some(pred_n);
                }
            }
            if let Some(pps) = timings
                .prompt_per_second
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                self.server_prefill_tok_s = Some(pps);
            }
            if let Some(tps) = timings
                .predicted_per_second
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                self.server_decode_tok_s = Some(tps);
            }
        }

        Ok(())
    }

    /// Flushes any trailing un-terminated SSE line/frame at stream EOF and computes
    /// TTFT, decode `tok/s`, and optional prefill `tok/s`.
    pub fn finish(&mut self, finished_at: Instant) -> Result<BenchmarkProbeMetrics, String> {
        if !self.line_buf.is_empty() && !self.saw_done {
            let mut taken = std::mem::take(&mut self.line_buf);
            let res = self.process_raw_line(&taken, finished_at);
            taken.clear();
            self.line_buf = taken;
            res?;
        }
        if !self.event_data_buf.is_empty() && !self.saw_done {
            let mut taken = std::mem::take(&mut self.event_data_buf);
            let res = self.consume_complete_data_frame(&taken, finished_at);
            taken.clear();
            self.event_data_buf = taken;
            res?;
        }

        let completion_tokens = self.usage_completion_tokens.unwrap_or(self.delta_events);
        if completion_tokens == 0 && self.server_decode_tok_s.is_none() {
            return Err("Benchmark probe stream produced zero completion tokens.".into());
        }

        let total_dur = finished_at.saturating_duration_since(self.started_at);
        let total_ms = total_dur.as_secs_f64() * 1_000.0;
        let ttft_dur = self
            .first_token_at
            .map(|t| t.saturating_duration_since(self.started_at))
            .unwrap_or(total_dur);
        let ttft_ms = ttft_dur.as_secs_f64() * 1_000.0;

        let decode_dur = match (self.first_token_at, self.last_token_at) {
            (Some(first), Some(last)) if last > first => last.saturating_duration_since(first),
            (Some(first), _) if finished_at > first => finished_at.saturating_duration_since(first),
            _ => Duration::ZERO,
        };

        let wall_decode_tok_s = if completion_tokens >= 2 && decode_dur.as_secs_f64() >= 1e-4 {
            (completion_tokens - 1) as f64 / decode_dur.as_secs_f64()
        } else if self.delta_events >= 2 && decode_dur.as_secs_f64() >= 1e-4 {
            (self.delta_events - 1) as f64 / decode_dur.as_secs_f64()
        } else if total_dur.as_secs_f64() > 0.0 {
            completion_tokens.max(1) as f64 / total_dur.as_secs_f64()
        } else {
            0.0
        };

        let server_reported_decode_tok_s = self
            .server_decode_tok_s
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 10.0).round() / 10.0);

        let raw_decode_tok_s = self
            .server_decode_tok_s
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(wall_decode_tok_s);

        if !raw_decode_tok_s.is_finite() || raw_decode_tok_s <= 0.0 {
            return Err("Benchmark probe measured non-positive decode throughput.".into());
        }

        let decode_tok_s = (raw_decode_tok_s * 10.0).round() / 10.0;
        let prefill_tok_s = self
            .server_prefill_tok_s
            .or_else(|| {
                let pt = self.usage_prompt_tokens?;
                let ttft_s = ttft_dur.as_secs_f64();
                if pt > 0 && ttft_s >= 1e-4 {
                    Some(pt as f64 / ttft_s)
                } else {
                    None
                }
            })
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 10.0).round() / 10.0);

        Ok(BenchmarkProbeMetrics {
            decode_tok_s,
            prefill_tok_s,
            server_reported_decode_tok_s,
            ttft_ms: (ttft_ms * 10.0).round() / 10.0,
            total_ms: (total_ms * 10.0).round() / 10.0,
            completion_tokens,
            prompt_tokens: self.usage_prompt_tokens,
            delta_events: self.delta_events,
            output_bytes: self.output_bytes,
        })
    }
}

#[derive(Clone, Copy, Serialize)]
struct BenchmarkStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct BenchmarkChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct BenchmarkChatRequest<'a> {
    model: &'a str,
    messages: [BenchmarkChatMessage<'a>; 1],
    max_tokens: u32,
    temperature: f32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<BenchmarkStreamOptions>,
}

fn resolve_loopback_benchmark_url(endpoint_base: &str) -> Result<String, String> {
    let trimmed = endpoint_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Benchmark endpoint URL cannot be empty.".into());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| format!("Invalid benchmark endpoint URL '{trimmed}'."))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("Benchmark endpoint must use http:// or https:// on loopback.".into());
    }
    let host = parsed.host_str().unwrap_or("");
    if !matches!(host, "127.0.0.1" | "::1" | "[::1]") && !host.eq_ignore_ascii_case("localhost") {
        return Err(format!(
            "Benchmark endpoint must stay on loopback (127.0.0.1 / localhost / ::1), got '{host}'."
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "Benchmark endpoint must not include credentials, query, or fragment.".into(),
        );
    }
    if trimmed.ends_with("/chat/completions") {
        return Ok(trimmed.to_owned());
    }
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        Ok(format!("{trimmed}/v1/chat/completions"))
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

async fn execute_streaming_probe_pass(
    client: &reqwest::Client,
    completions_url: &str,
    api_key: Option<&str>,
    model_id: &str,
    prompt: &str,
    max_tokens: u32,
    include_stream_options: bool,
    accumulator: &mut SseTpsAccumulator,
) -> Result<Result<BenchmarkProbeMetrics, String>, u16> {
    let mut body_buf = Vec::with_capacity(384);
    let payload = BenchmarkChatRequest {
        model: model_id,
        messages: [BenchmarkChatMessage {
            role: "user",
            content: prompt,
        }],
        max_tokens: max_tokens.max(1),
        temperature: 0.0,
        stream: true,
        stream_options: include_stream_options.then_some(BenchmarkStreamOptions {
            include_usage: true,
        }),
    };
    if let Err(e) = serde_json::to_writer(&mut body_buf, &payload) {
        return Ok(Err(format!("Failed encoding benchmark request JSON: {e}")));
    }

    let started_at = Instant::now();
    accumulator.reset(started_at);

    let mut req = client
        .post(completions_url)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .body(body_buf);

    if let Some(token) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(token);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return Ok(Err(format!("Benchmark probe HTTP request failed: {e}"))),
    };

    let status = resp.status();
    if !status.is_success() {
        return Err(status.as_u16());
    }

    let mut stream = resp.bytes_stream();
    let mut done_at: Option<Instant> = None;
    while let Some(item) = stream.next().await {
        let chunk = match item {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Err(format!("Benchmark SSE stream read error: {e}"))),
        };
        let now = Instant::now();
        match accumulator.push_chunk(&chunk, now) {
            Ok(true) => {
                done_at = Some(now);
                // Drain any trailing HTTP/1.1 chunked-encoding EOF so hyper returns the
                // socket to the keep-alive pool without inflating measured latency.
                let _ = tokio::time::timeout(Duration::from_millis(250), async {
                    while let Some(Ok(_)) = stream.next().await {}
                })
                .await;
                break;
            }
            Ok(false) => {}
            Err(err) => return Ok(Err(err)),
        }
    }

    Ok(accumulator.finish(done_at.unwrap_or_else(Instant::now)))
}

/// Executes a live streaming `tok/s` benchmark probe against a loopback OpenAI-compatible
/// server reusing the shared persistent `tcp_nodelay(true)` pooled HTTP client, pre-allocated
/// request/SSE buffers, and zero-DOM borrowed token delta parsing.
pub async fn probe_endpoint_tps(
    config: &BenchmarkProbeConfig,
) -> Result<BenchmarkProbeMetrics, String> {
    let completions_url = resolve_loopback_benchmark_url(&config.endpoint_base)?;
    let model_id = config.model_id.trim();
    if model_id.is_empty() {
        return Err("Benchmark probe model_id cannot be empty.".into());
    }
    let prompt = if config.prompt.trim().is_empty() {
        DEFAULT_BENCHMARK_PROBE_PROMPT
    } else {
        config.prompt.as_str()
    };
    let client = benchmark_http_client()?;
    let timeout_dur = config.timeout.max(Duration::from_secs(2));

    tokio::time::timeout(timeout_dur, async {
        let mut accumulator = SseTpsAccumulator::new(Instant::now());
        let mut use_stream_options = true;

        if config.warmup_tokens > 0 {
            match execute_streaming_probe_pass(
                client,
                &completions_url,
                config.api_key.as_deref(),
                model_id,
                prompt,
                config.warmup_tokens,
                use_stream_options,
                &mut accumulator,
            )
            .await
            {
                Ok(Ok(_)) => {}
                Err(400 | 422) => {
                    use_stream_options = false;
                    let _ = execute_streaming_probe_pass(
                        client,
                        &completions_url,
                        config.api_key.as_deref(),
                        model_id,
                        prompt,
                        config.warmup_tokens,
                        false,
                        &mut accumulator,
                    )
                    .await;
                }
                Ok(Err(_)) | Err(_) => {}
            }
        }

        match execute_streaming_probe_pass(
            client,
            &completions_url,
            config.api_key.as_deref(),
            model_id,
            prompt,
            config.max_tokens.max(4),
            use_stream_options,
            &mut accumulator,
        )
        .await
        {
            Ok(result) => result,
            Err(400 | 422) if use_stream_options => {
                match execute_streaming_probe_pass(
                    client,
                    &completions_url,
                    config.api_key.as_deref(),
                    model_id,
                    prompt,
                    config.max_tokens.max(4),
                    false,
                    &mut accumulator,
                )
                .await
                {
                    Ok(result) => result,
                    Err(code) => Err(format!("Benchmark probe returned HTTP {code}.")),
                }
            }
            Err(code) => Err(format!("Benchmark probe returned HTTP {code}.")),
        }
    })
    .await
    .map_err(|_| {
        format!(
            "Benchmark probe timed out after {:.1}s.",
            timeout_dur.as_secs_f64()
        )
    })?
}

/// Convenience helper for probing a loopback OpenAI-compatible server's `tok/s` with default
/// benchmark settings while sharing the persistent connection-pooled HTTP client.
pub async fn probe_local_endpoint_tps(
    endpoint_base: &str,
    model_id: &str,
    api_key: Option<&str>,
    max_tokens: u32,
) -> Result<BenchmarkProbeMetrics, String> {
    let mut cfg = BenchmarkProbeConfig::new(endpoint_base, model_id);
    cfg.api_key = api_key.map(ToOwned::to_owned);
    cfg.max_tokens = max_tokens.max(4);
    probe_endpoint_tps(&cfg).await
}

#[inline]
fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let bytes = haystack.as_bytes();
    if bytes.len() < needle_lower.len() {
        return false;
    }
    bytes
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn pattern_matches(haystack_lower: &str, patterns: &[Vec<String>]) -> bool {
    patterns
        .iter()
        .any(|group| !group.is_empty() && group.iter().all(|tok| haystack_lower.contains(tok)))
}

fn pattern_matches_word_bounded(haystack_lower: &str, patterns: &[Vec<String>]) -> bool {
    patterns.iter().any(|group| {
        !group.is_empty()
            && group.iter().all(|tok| {
                if tok.bytes().all(|b| !b.is_ascii_uppercase()) {
                    super::hardware::contains_word(haystack_lower, tok)
                } else {
                    let lower = tok.to_ascii_lowercase();
                    super::hardware::contains_word(haystack_lower, &lower)
                }
            })
    })
}

fn classify_normalized_quant(q: &str) -> (f64, f64) {
    if q.is_empty() || q == "GGUF" {
        return (1.0, 1.0);
    }
    if q.contains("Q4_K") {
        (1.00, 1.00)
    } else if q == "Q4_0" || q == "Q4_1" {
        (1.04, 1.04)
    } else if q.contains("MXFP4") {
        (1.03, 1.06)
    } else if q.contains("Q8_0") || q.contains("Q8_K") {
        (1.05, 1.08)
    } else if q == "F16" || q == "FP16" || q == "BF16" || q == "F32" {
        (1.06, 1.15)
    } else if q.contains("Q6_K") {
        (0.97, 0.95)
    } else if q.contains("Q5_K") || q == "Q5_0" || q == "Q5_1" {
        (0.96, 0.94)
    } else if q.contains("IQ4_NL") || q.contains("IQ4_XS") {
        (0.92, 0.88)
    } else if q.contains("Q3_K") || q.contains("Q2_K") {
        (0.90, 0.85)
    } else if q.contains("IQ3") || q.contains("IQ2") || q.contains("IQ1") || q.contains("TQ") {
        (0.84, 0.78)
    } else {
        (1.00, 1.00)
    }
}

/// Relative dequantization/GEMM kernel efficiency factors `(decode_factor, prefill_factor)`
/// normalized to `Q4_K_M = (1.0, 1.0)`.
///
/// Does NOT double-count weight byte size — byte-size impact on memory-bound decode
/// is already captured directly via `active_size_gb` interpolation.
pub fn quant_kernel_factors(quant: &str) -> (f64, f64) {
    let trimmed = quant.trim();
    if trimmed.is_empty() {
        return (1.0, 1.0);
    }
    let raw = trimmed.as_bytes();
    if raw.len() <= 32 && raw.is_ascii() {
        let mut stack_buf = [0u8; 32];
        for (dst, &src) in stack_buf[..raw.len()].iter_mut().zip(raw.iter()) {
            *dst = if src == b'-' {
                b'_'
            } else {
                src.to_ascii_uppercase()
            };
        }
        if let Ok(q) = std::str::from_utf8(&stack_buf[..raw.len()]) {
            return classify_normalized_quant(q);
        }
    }
    let fallback = trimmed.to_ascii_uppercase().replace('-', "_");
    classify_normalized_quant(&fallback)
}

fn interpolate_log_log_in_place(
    points: &mut [(f64, f64)],
    len: usize,
    target_x: f64,
    lo_exp: f64,
    hi_exp: f64,
    single_exp: f64,
    fallback_y: f64,
) -> f64 {
    let mut valid = 0usize;
    for idx in 0..len {
        let (x, y) = points[idx];
        if x.is_finite() && x > 0.0 && y.is_finite() && y > 0.0 {
            points[valid] = (x, y);
            valid += 1;
        }
    }
    let pts = &mut points[..valid];
    if pts.is_empty() {
        return fallback_y;
    }
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    if pts.len() == 1 {
        let (x0, y0) = pts[0];
        return y0 * (x0 / target_x).powf(single_exp);
    }
    if target_x <= pts[0].0 {
        let (x0, y0) = pts[0];
        return y0 * (x0 / target_x).powf(lo_exp);
    }
    let last = pts[pts.len() - 1];
    if target_x >= last.0 {
        return last.1 * (last.0 / target_x).powf(hi_exp);
    }

    let mut lo = pts[0];
    let mut hi = last;
    for win in pts.windows(2) {
        if target_x >= win[0].0 && target_x <= win[1].0 {
            lo = win[0];
            hi = win[1];
            break;
        }
    }
    let span = (hi.0.ln() - lo.0.ln()).max(1e-6);
    let t = ((target_x.ln() - lo.0.ln()) / span).clamp(0.0, 1.0);
    let log_y = lo.1.max(0.1).ln() * (1.0 - t) + hi.1.max(0.1).ln() * t;
    log_y.exp()
}

fn interpolate_on_profile(
    prof: &HardwareBenchmarkProfile,
    active_size_gb: f64,
    active_params_b: f64,
    is_moe: bool,
) -> (f64, f64) {
    if prof.anchors.is_empty() {
        return (10.0, 50.0);
    }
    let target_gb = active_size_gb.max(0.35);
    let target_b = active_params_b.max(0.5);

    // Prefer same architecture family (MoE vs dense) when anchors exist; fall back to all anchors.
    let has_same_kind = prof.anchors.iter().any(|a| a.is_moe == is_moe);
    let has_any_moe = prof.anchors.iter().any(|a| a.is_moe);

    // Separate axes: decode (tg128) is memory-bandwidth bound -> interpolate along active_size_gb;
    // prefill (pp512) is compute bound (GEMM FLOPs) -> interpolate along active_params_b.
    // Stack-allocate anchor coordinate pairs for profiles with <= 16 anchors (all built-in profiles).
    const STACK_ANCHOR_CAP: usize = 16;
    let (mut decode, mut prefill) = if prof.anchors.len() <= STACK_ANCHOR_CAP {
        let mut decode_pts = [(0.0_f64, 0.0_f64); STACK_ANCHOR_CAP];
        let mut prefill_pts = [(0.0_f64, 0.0_f64); STACK_ANCHOR_CAP];
        let mut count = 0usize;
        for a in &prof.anchors {
            if !has_same_kind || a.is_moe == is_moe {
                decode_pts[count] = (a.active_size_gb, a.decode_tok_s);
                prefill_pts[count] = (a.active_params_b, a.prefill_tok_s);
                count += 1;
            }
        }
        if count == 0 {
            return (10.0, 50.0);
        }
        let d = interpolate_log_log_in_place(
            &mut decode_pts,
            count,
            target_gb,
            0.85,
            0.95,
            0.92,
            10.0,
        );
        let p = interpolate_log_log_in_place(
            &mut prefill_pts,
            count,
            target_b,
            0.92,
            0.95,
            0.95,
            50.0,
        );
        (d, p)
    } else {
        let mut decode_pts = Vec::with_capacity(prof.anchors.len());
        let mut prefill_pts = Vec::with_capacity(prof.anchors.len());
        for a in &prof.anchors {
            if !has_same_kind || a.is_moe == is_moe {
                decode_pts.push((a.active_size_gb, a.decode_tok_s));
                prefill_pts.push((a.active_params_b, a.prefill_tok_s));
            }
        }
        if decode_pts.is_empty() {
            return (10.0, 50.0);
        }
        let count = decode_pts.len();
        let d = interpolate_log_log_in_place(
            &mut decode_pts,
            count,
            target_gb,
            0.85,
            0.95,
            0.92,
            10.0,
        );
        let p = interpolate_log_log_in_place(
            &mut prefill_pts,
            count,
            target_b,
            0.92,
            0.95,
            0.95,
            50.0,
        );
        (d, p)
    };

    // If an MoE model had to fall back to dense anchors, apply community-observed routing overhead.
    if is_moe && !has_any_moe {
        decode *= 0.85;
        prefill *= 0.88;
    }
    (decode, prefill)
}

fn match_cpu_profile<'a>(
    hw: &LocalHardwareProfile,
    profiles: &'a [HardwareBenchmarkProfile],
) -> (&'a HardwareBenchmarkProfile, bool) {
    let lower = hw.cpu_model.to_ascii_lowercase();
    for p in profiles.iter().filter(|p| p.kind == "cpu") {
        if pattern_matches(&lower, &p.match_patterns) {
            if p.id == "cpu-desktop-ddr4" && hw.has_avx512 {
                if let Some(ddr5) = profiles.iter().find(|x| x.id == "cpu-ryzen-ddr5") {
                    return (ddr5, false);
                }
            }
            let exact = p.id != "cpu-desktop-ddr4" && p.id != "cpu-arm-neon";
            return (p, exact);
        }
    }
    if hw.has_neon {
        if let Some(arm) = profiles.iter().find(|p| p.id == "cpu-arm-neon") {
            return (arm, false);
        }
    }
    let fallback = profiles
        .iter()
        .find(|p| p.id == "cpu-desktop-ddr4")
        .unwrap_or(&profiles[0]);
    (fallback, false)
}

fn match_gpu_profile<'a>(
    hw: &LocalHardwareProfile,
    profiles: &'a [HardwareBenchmarkProfile],
) -> Option<(&'a HardwareBenchmarkProfile, bool)> {
    let first = hw.gpus.first()?;
    let lower = first.name.to_ascii_lowercase();
    let is_apple_metal = !hw.gpus.is_empty()
        && hw
            .gpus
            .iter()
            .all(|g| g.unified_memory && contains_ascii_case_insensitive(&g.name, b"apple"));
    let target_kind = if is_apple_metal { "apple_metal" } else { "gpu" };

    for p in profiles.iter().filter(|p| p.kind == target_kind) {
        if pattern_matches_word_bounded(&lower, &p.match_patterns) {
            return Some((p, true));
        }
    }

    // Nearest single-card memory-bandwidth match among same GPU kind if unknown SKU.
    let per_card_bw = hw.primary_gpu_bandwidth_gb_s();
    let nearest = profiles
        .iter()
        .filter(|p| p.kind == target_kind)
        .min_by(|a, b| {
            (a.ref_bandwidth_gb_s - per_card_bw)
                .abs()
                .partial_cmp(&(b.ref_bandwidth_gb_s - per_card_bw).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    nearest.map(|p| (p, false))
}

/// Infer realistic single-stream `decode_tok_s` and `prefill_tok_s` for ANY model
/// on the user's detected local hardware using a preloaded slice of benchmark profiles.
pub fn infer_tps_with_profiles(
    hw: &LocalHardwareProfile,
    profiles: &[HardwareBenchmarkProfile],
    active_size_gb: f64,
    active_params_b: f64,
    is_moe: bool,
    quant: &str,
    gpu_offload_pct: u8,
) -> CommunityTpsInference {
    let (q_dec_factor, q_pre_factor) = quant_kernel_factors(quant);

    let (cpu_prof, cpu_exact) = match_cpu_profile(hw, profiles);
    let (mut cpu_dec, mut cpu_pre) =
        interpolate_on_profile(cpu_prof, active_size_gb, active_params_b, is_moe);
    cpu_dec *= q_dec_factor;
    cpu_pre *= q_pre_factor;

    // Adjust CPU prefill proportionally if this user's core count differs from the benchmark reference chip.
    if cpu_prof.ref_cores > 0 {
        let core_ratio = (hw.physical_cores as f64 / cpu_prof.ref_cores as f64).clamp(0.35, 2.2);
        cpu_pre *= core_ratio.powf(0.75);
        // Decode is mostly memory-bandwidth bound, with mild core scaling on small/low-core CPUs.
        cpu_dec *= core_ratio.powf(0.20);
    }
    // SIMD penalty when a chip lacks AVX2 or NEON.
    if !hw.has_avx2 && !hw.has_neon {
        cpu_dec *= 0.65;
        cpu_pre *= 0.55;
    }

    if gpu_offload_pct == 0 || !hw.has_gpu() {
        return CommunityTpsInference {
            decode_tok_s: (cpu_dec.clamp(0.5, 150.0) * 10.0).round() / 10.0,
            prefill_tok_s: (cpu_pre.clamp(2.0, 2_500.0) * 10.0).round() / 10.0,
            matched_profile: cpu_prof.label.clone(),
            source: cpu_prof.source.clone(),
            confidence: if cpu_exact {
                "Community benchmark match".into()
            } else {
                "Interpolated from community CPU benchmarks".into()
            },
        };
    }

    if let Some((gpu_prof, gpu_exact)) = match_gpu_profile(hw, profiles) {
        let (mut gpu_dec, mut gpu_pre) =
            interpolate_on_profile(gpu_prof, active_size_gb, active_params_b, is_moe);
        gpu_dec *= q_dec_factor;
        gpu_pre *= q_pre_factor;

        // If unknown GPU SKU matched by nearest bandwidth, scale by per-card bandwidth ratio (never double-scaled).
        let per_card_bw = hw.primary_gpu_bandwidth_gb_s();
        if !gpu_exact && gpu_prof.ref_bandwidth_gb_s > 0.0 && per_card_bw > 0.0 {
            let bw_ratio = (per_card_bw / gpu_prof.ref_bandwidth_gb_s).clamp(0.35, 2.5);
            gpu_dec *= bw_ratio;
            gpu_pre *= bw_ratio.powf(0.85);
        }

        // Multi-GPU layer-split single-stream execution (`--split-mode layer`, llama.cpp default)
        // runs layers sequentially across cards with a ~5% inter-GPU activation-transfer cost per extra GPU.
        if hw.gpus.len() > 1 {
            let extra = (hw.gpus.len() - 1) as f64;
            gpu_dec *= 0.95_f64.powf(extra);
            gpu_pre *= 0.97_f64.powf(extra);
        }

        if gpu_offload_pct >= 100 {
            return CommunityTpsInference {
                decode_tok_s: (gpu_dec.clamp(2.0, 600.0) * 10.0).round() / 10.0,
                prefill_tok_s: (gpu_pre.clamp(40.0, 30_000.0) * 10.0).round() / 10.0,
                matched_profile: gpu_prof.label.clone(),
                source: gpu_prof.source.clone(),
                confidence: if gpu_exact {
                    "Direct community GPU benchmark".into()
                } else {
                    "Scaled from nearest community GPU benchmark".into()
                },
            };
        }

        // Hybrid GPU + CPU partial offload: layer execution times add -> harmonic mean of tok/s.
        let f = (gpu_offload_pct as f64 / 100.0).clamp(0.05, 0.95);
        let hybrid_dec = 1.0 / ((f / gpu_dec.max(0.5)) + ((1.0 - f) / cpu_dec.max(0.5)));
        let hybrid_pre = 1.0 / ((f / gpu_pre.max(1.0)) + ((1.0 - f) / cpu_pre.max(1.0)));
        return CommunityTpsInference {
            decode_tok_s: (hybrid_dec.clamp(0.8, 300.0) * 10.0).round() / 10.0,
            prefill_tok_s: (hybrid_pre.clamp(5.0, 12_000.0) * 10.0).round() / 10.0,
            matched_profile: format!("Hybrid {} + {}", gpu_prof.label, cpu_prof.label),
            source: gpu_prof.source.clone(),
            confidence: "Hybrid GPU+CPU community model".into(),
        };
    }

    CommunityTpsInference {
        decode_tok_s: (cpu_dec.clamp(0.5, 150.0) * 10.0).round() / 10.0,
        prefill_tok_s: (cpu_pre.clamp(2.0, 2_500.0) * 10.0).round() / 10.0,
        matched_profile: cpu_prof.label.clone(),
        source: cpu_prof.source.clone(),
        confidence: "Community CPU benchmark fallback".into(),
    }
}

/// Infer realistic single-stream `decode_tok_s` and `prefill_tok_s` for ANY model
/// on the user's detected local hardware using the cached community benchmark dataset.
pub fn infer_tps_from_community_benchmarks(
    hw: &LocalHardwareProfile,
    active_size_gb: f64,
    active_params_b: f64,
    is_moe: bool,
    quant: &str,
    gpu_offload_pct: u8,
) -> CommunityTpsInference {
    let profiles = cached_community_benchmarks();
    infer_tps_with_profiles(
        hw,
        &profiles,
        active_size_gb,
        active_params_b,
        is_moe,
        quant,
        gpu_offload_pct,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_benchmark_http_client_reuses_persistent_instance() {
        let c1 = benchmark_http_client().expect("first client init");
        let c2 = benchmark_http_client().expect("second client lookup");
        assert!(std::ptr::eq(c1, c2));
    }

    #[test]
    fn borrowed_sse_chunk_borrows_unescaped_and_handles_escaped_deltas() {
        let raw = r#"{"id":"cmpl-1","choices":[{"index":0,"delta":{"content":"tok_alpha "},"finish_reason":null}]}"#;
        let parsed: BorrowedSseChunk<'_> = serde_json::from_str(raw).expect("parse borrowed chunk");
        let choice = parsed
            .choices
            .and_then(|c| c.0)
            .expect("first choice present");
        let content = choice
            .delta
            .and_then(|d| d.content)
            .expect("content present");
        assert!(matches!(content.0, Cow::Borrowed("tok_alpha ")));

        let escaped = r#"{"choices":[{"delta":{"reasoning_content":"line1\n\"line2\""},"finish_reason":"stop"}],"usage":{"prompt_tokens":24,"completion_tokens":9}}"#;
        let parsed_esc: BorrowedSseChunk<'_> =
            serde_json::from_str(escaped).expect("parse escaped chunk");
        let choice_esc = parsed_esc.choices.and_then(|c| c.0).expect("choice");
        let reasoning = choice_esc
            .delta
            .and_then(|d| d.reasoning_content)
            .expect("reasoning");

        let null_delta = r#"{"choices":[{"index":0,"delta":null,"finish_reason":"stop"}],"timings":{"predicted_n":12,"predicted_per_second":84.5}}"#;
        let parsed_null: BorrowedSseChunk<'_> =
            serde_json::from_str(null_delta).expect("parse null delta chunk");
        assert_eq!(
            parsed_null.timings.and_then(|t| t.predicted_per_second),
            Some(84.5)
        );
        assert_eq!(reasoning.as_str(), "line1\n\"line2\"");
        assert_eq!(
            choice_esc.finish_reason.as_ref().map(BorrowedStr::as_str),
            Some("stop")
        );
        assert_eq!(parsed_esc.usage.and_then(|u| u.completion_tokens), Some(9));
    }

    #[test]
    fn sse_accumulator_retains_preallocated_buffers_across_fragmented_streams() {
        let t0 = Instant::now();
        let mut acc = SseTpsAccumulator::new(t0);
        let init_line_cap = acc.line_buffer_capacity();
        let init_event_cap = acc.event_buffer_capacity();
        assert!(init_line_cap >= DEFAULT_SSE_LINE_BUFFER_CAP);
        assert!(init_event_cap >= DEFAULT_SSE_EVENT_BUFFER_CAP);

        let stream_payload = concat!(
            ": keep-alive\r\n",
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"1 \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"2 \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"3\"}}],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        );

        let bytes = stream_payload.as_bytes();
        let mut offset = 0usize;
        let mut step = 0u64;
        while offset < bytes.len() {
            let end = (offset + 19).min(bytes.len());
            step += 1;
            let done = acc
                .push_chunk(&bytes[offset..end], t0 + Duration::from_millis(step * 5))
                .expect("push fragmented chunk");
            offset = end;
            if done {
                break;
            }
        }

        let metrics = acc
            .finish(t0 + Duration::from_millis((step + 1) * 5))
            .expect("finish metrics");
        assert_eq!(metrics.completion_tokens, 5);
        assert_eq!(metrics.prompt_tokens, Some(16));
        assert_eq!(metrics.delta_events, 3);
        assert_eq!(metrics.output_bytes, 5);
        assert!(metrics.decode_tok_s > 0.0);
        assert!(acc.saw_done());
        assert!(!acc.saw_finish_reason());

        acc.reset(t0 + Duration::from_secs(1));
        assert_eq!(acc.line_buffer_capacity(), init_line_cap);
        assert_eq!(acc.event_buffer_capacity(), init_event_cap);
    }

    #[test]
    fn quant_factors_and_loopback_url_validation_remain_exact() {
        assert_eq!(quant_kernel_factors("q4-k-m"), (1.0, 1.0));
        assert_eq!(quant_kernel_factors("  iq4-xs "), (0.92, 0.88));
        assert_eq!(quant_kernel_factors("bf16"), (1.06, 1.15));
        assert_eq!(
            resolve_loopback_benchmark_url("http://127.0.0.1:18080/v1").unwrap(),
            "http://127.0.0.1:18080/v1/chat/completions"
        );
        assert!(resolve_loopback_benchmark_url("https://api.openai.com/v1").is_err());
    }
}
