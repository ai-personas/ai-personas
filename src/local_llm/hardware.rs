//! Hardware profiler for Local LLM inference (CPU, RAM, SIMD, GPU/VRAM,
//! unexposed host GPU detection, memory bandwidth, accelerator selection,
//! exact KV-cache budgeting, and community-benchmark tok/s estimation).
use super::{
    benchmarks::{
        cached_community_benchmarks, infer_tps_with_profiles, HardwareBenchmarkProfile,
    },
    catalog::LocalModelSpec,
};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicU8, Ordering},
        Once, OnceLock, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(target_os = "linux")]
use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcceleratorKind {
    Cuda { cuda_version: Option<String> },
    Rocm,
    Metal,
    Vulkan,
    Tpu,
    Cpu,
}

impl AcceleratorKind {
    pub fn is_gpu(&self) -> bool {
        !matches!(self, Self::Cpu | Self::Tpu)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Cuda {
                cuda_version: Some(v),
            } => format!("NVIDIA CUDA {v}"),
            Self::Cuda { cuda_version: None } => "NVIDIA CUDA".to_owned(),
            Self::Rocm => "AMD ROCm GPU".to_owned(),
            Self::Metal => "Apple Metal GPU".to_owned(),
            Self::Vulkan => "Vulkan GPU".to_owned(),
            Self::Tpu => "Google Cloud TPU".to_owned(),
            Self::Cpu => "CPU (llama.cpp)".to_owned(),
        }
    }

    pub fn short_tag(&self) -> &'static str {
        match self {
            Self::Cuda { .. } => "CUDA GPU",
            Self::Rocm => "ROCm GPU",
            Self::Metal => "Metal GPU",
            Self::Vulkan => "Vulkan GPU",
            Self::Tpu => "TPU",
            Self::Cpu => "CPU",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedGpu {
    pub name: String,
    pub vram_gb: f64,
    pub tdp_watts: f64,
    pub unified_memory: bool,
    pub detection_source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalHardwareProfile {
    pub cpu_model: String,
    pub physical_cores: usize,
    pub logical_cores: usize,
    pub has_avx2: bool,
    pub has_avx512: bool,
    pub has_neon: bool,
    pub ram_total_gb: f64,
    pub ram_available_gb: f64,
    pub gpus: Vec<DetectedGpu>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexposed_host_gpus: Vec<DetectedGpu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_access_hint: Option<String>,
    pub total_vram_gb: f64,
    pub accelerator: AcceleratorKind,
    pub gpu_bandwidth_gb_s: f64,
    pub cpu_bandwidth_gb_s: f64,
    pub estimated_load_watts: f64,
    pub electricity_usd_per_kwh: f64,
    pub estimated_hourly_power_usd: f64,
    pub recommended_rig_label: String,
    pub runnable_models_note: String,
    pub capability_tier: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionFit {
    /// Fits comfortably 100% in GPU VRAM with KV cache headroom.
    GpuOptimal,
    /// Partially offloads layers to GPU VRAM and spills remaining layers to RAM.
    GpuPartial,
    /// Fits comfortably in system RAM for CPU inference.
    CpuOptimal,
    /// Fits tightly in system RAM (low headroom for large context).
    CpuTight,
    /// Exceeds available system memory / VRAM envelope.
    TooLarge,
}

impl ExecutionFit {
    pub fn runnable(self) -> bool {
        !matches!(self, Self::TooLarge)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GpuOptimal => "GPU 100% VRAM",
            Self::GpuPartial => "Hybrid GPU+CPU",
            Self::CpuOptimal => "CPU RAM",
            Self::CpuTight => "CPU Tight RAM",
            Self::TooLarge => "Too Large",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelHardwareEstimate {
    pub fit: ExecutionFit,
    pub gpu_offload_pct: u8,
    pub estimated_decode_tok_s: f64,
    pub estimated_prefill_tok_s: f64,
    pub required_memory_gb: f64,
    pub recommended_ctx_size: u32,
    pub recommendation_score: f64,
    pub fit_note: String,
    #[serde(default)]
    pub benchmark_source: String,
    #[serde(default)]
    pub matched_profile: String,
    #[serde(default)]
    pub confidence: String,
}

static CACHED_HARDWARE_PROFILE: OnceLock<RwLock<Option<LocalHardwareProfile>>> = OnceLock::new();
/// Lock-free GPU availability cache: 0 = unknown, 1 = false, 2 = true.
static CACHED_HAS_GPU: AtomicU8 = AtomicU8::new(0);
static BACKGROUND_DETECT_ONCE: Once = Once::new();

#[inline]
fn store_cached_has_gpu(has_gpu: bool) {
    CACHED_HAS_GPU.store(if has_gpu { 2 } else { 1 }, Ordering::Release);
}

/// Lock-free check for whether hardware detection has observed an active GPU.
/// Returns `None` until `LocalHardwareProfile::detect()` / `detect_cached()` completes.
pub fn try_cached_has_gpu() -> Option<bool> {
    match CACHED_HAS_GPU.load(Ordering::Acquire) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Spawn a one-shot background thread to warm `LocalHardwareProfile::detect_cached()`
/// without blocking the UI thread.
pub fn spawn_background_detect() {
    BACKGROUND_DETECT_ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("local-llm-hw-detect".into())
            .spawn(|| {
                let _ = LocalHardwareProfile::detect_cached();
            });
    });
}

/// Lightweight point-in-time host CPU/RAM/GPU telemetry snapshot for live UI vitals.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveVitalsSnapshot {
    pub sampled_at_unix: i64,
    pub cpu_percent: Option<f32>,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_available_gb: f32,
    pub gpu_percent: Option<f32>,
    pub vram_used_gb: Option<f32>,
    pub vram_total_gb: Option<f32>,
    pub temp_celsius: Option<f32>,
    pub power_watts: Option<f32>,
}

/// Sample live CPU, memory, and GPU vitals.
/// Uses zero-subprocess `/proc` + `/sys` reads on Linux (falling back to a short 800ms
/// timeout-guarded `nvidia-smi` query only when DRM has no AMD/Intel GPU metrics and an active GPU
/// is detected), zero-subprocess Win32 FFI + NVIDIA `nvidia-smi` fallback on Windows,
/// and timeout-guarded fallbacks on macOS.
pub fn sample_live_vitals(
    prev_cpu: &mut Option<(u64, u64)>,
    hw: Option<&LocalHardwareProfile>,
) -> LiveVitalsSnapshot {
    let sampled_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    #[cfg(target_os = "linux")]
    {
        let cpu_percent = sample_linux_cpu_percent(prev_cpu);
        let (ram_total_f64, ram_avail_f64) = detect_ram_gb();
        let ram_total_gb = ram_total_f64 as f32;
        let ram_available_gb = (ram_avail_f64 as f32).clamp(0.0, ram_total_gb);
        let ram_used_gb = (ram_total_gb - ram_available_gb).max(0.0);
        let DrmHwmonSample {
            mut gpu_percent,
            mut vram_used_gb,
            mut vram_total_gb,
            mut temp_celsius,
            mut power_watts,
        } = sample_linux_drm_hwmon();
        if gpu_percent.is_none()
            && vram_used_gb.is_none()
            && hw.is_some_and(|h| h.has_gpu())
        {
            if let Some(nv) = sample_nvidia_smi_vitals() {
                if nv.gpu_percent.is_some() {
                    gpu_percent = nv.gpu_percent;
                }
                if nv.vram_used_gb.is_some() {
                    vram_used_gb = nv.vram_used_gb;
                }
                if nv.vram_total_gb.is_some() {
                    vram_total_gb = nv.vram_total_gb;
                }
                if nv.temp_celsius.is_some() {
                    temp_celsius = nv.temp_celsius;
                }
                if nv.power_watts.is_some() {
                    power_watts = nv.power_watts;
                }
            }
        }
        if vram_total_gb.is_none() {
            vram_total_gb = hw
                .filter(|h| h.total_vram_gb > 0.0)
                .map(|h| h.total_vram_gb as f32);
        }
        LiveVitalsSnapshot {
            sampled_at_unix,
            cpu_percent,
            ram_used_gb,
            ram_total_gb,
            ram_available_gb,
            gpu_percent,
            vram_used_gb,
            vram_total_gb,
            temp_celsius,
            power_watts,
        }
    }

    #[cfg(target_os = "windows")]
    {
        let cpu_percent = sample_windows_cpu_percent(prev_cpu);
        let (ram_total_f64, ram_avail_f64) = sample_windows_ram_gb_ffi()
            .unwrap_or_else(|| {
                hw.map(|h| (h.ram_total_gb, h.ram_available_gb))
                    .unwrap_or((0.0, 0.0))
            });
        let ram_total_gb = ram_total_f64 as f32;
        let ram_available_gb = (ram_avail_f64 as f32).clamp(0.0, ram_total_gb);
        let ram_used_gb = (ram_total_gb - ram_available_gb).max(0.0);
        let has_nvidia = hw.is_some_and(|h| {
            h.has_gpu()
                && (matches!(h.accelerator, AcceleratorKind::Cuda { .. })
                    || h.gpus.iter().any(|g| {
                        let l = g.name.to_ascii_lowercase();
                        l.contains("nvidia")
                            || l.contains("geforce")
                            || l.contains("rtx")
                            || g.detection_source.contains("nvidia")
                    }))
        });
        let nv = if has_nvidia {
            sample_nvidia_smi_vitals().unwrap_or_default()
        } else {
            NvidiaVitals::default()
        };
        let vram_total_gb = nv.vram_total_gb.or_else(|| {
            hw.filter(|h| h.total_vram_gb > 0.0)
                .map(|h| h.total_vram_gb as f32)
        });
        LiveVitalsSnapshot {
            sampled_at_unix,
            cpu_percent,
            ram_used_gb,
            ram_total_gb,
            ram_available_gb,
            gpu_percent: nv.gpu_percent,
            vram_used_gb: nv.vram_used_gb,
            vram_total_gb,
            temp_celsius: nv.temp_celsius,
            power_watts: nv.power_watts,
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = prev_cpu;
        let (ram_total_f64, ram_avail_f64) = detect_ram_gb();
        let ram_total_gb = ram_total_f64 as f32;
        let ram_available_gb = (ram_avail_f64 as f32).clamp(0.0, ram_total_gb);
        let ram_used_gb = (ram_total_gb - ram_available_gb).max(0.0);
        let cpu_percent = sample_macos_cpu_percent(hw);
        let vram_total_gb = hw
            .filter(|h| h.total_vram_gb > 0.0)
            .map(|h| h.total_vram_gb as f32);
        LiveVitalsSnapshot {
            sampled_at_unix,
            cpu_percent,
            ram_used_gb,
            ram_total_gb,
            ram_available_gb,
            gpu_percent: None,
            vram_used_gb: None,
            vram_total_gb,
            temp_celsius: None,
            power_watts: None,
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = prev_cpu;
        let (ram_total_gb, ram_available_gb) = hw
            .map(|h| (h.ram_total_gb as f32, h.ram_available_gb as f32))
            .unwrap_or((0.0, 0.0));
        LiveVitalsSnapshot {
            sampled_at_unix,
            cpu_percent: None,
            ram_used_gb: (ram_total_gb - ram_available_gb).max(0.0),
            ram_total_gb,
            ram_available_gb,
            gpu_percent: None,
            vram_used_gb: None,
            vram_total_gb: hw
                .filter(|h| h.total_vram_gb > 0.0)
                .map(|h| h.total_vram_gb as f32),
            temp_celsius: None,
            power_watts: None,
        }
    }
}

/// Generic, architecture-agnostic f16 KV-cache bytes/token fallback when a dynamically
/// discovered model does not expose `kv_bytes_per_token_f16`.
///
/// For Mixture-of-Experts models (`active_params_b < 0.75 * total_params_b`), attention
/// dimensions scale primarily with active parameters and GQA head count rather than total
/// expert count, preventing 2–4× KV over-estimation on 30B–671B MoE checkpoints.
pub(crate) fn estimate_fallback_kv_bytes_per_token_f16(
    total_params_b: f64,
    active_params_b: f64,
) -> f64 {
    estimate_fallback_kv_bytes_per_token_f16_for_model(None, total_params_b, active_params_b)
}

/// Architecture-aware f16 KV-cache bytes/token fallback for models missing explicit
/// `kv_bytes_per_token_f16` metadata. Accounts for:
/// - Hybrid recurrent/linear attention (Qwen3.5 Gated DeltaNet, Mamba/Jamba/Bamba/LFM2/Granite-4/Nemotron-H)
/// - Sparse/hybrid GQA (MiniCPM4/MiniCPM5)
/// - Multi-Head Latent Attention (DeepSeek-V2/V3/R1, Kimi-K2, GLM-4.5/4.7/5)
/// - Sliding-Window Attention hybrids (Gemma-3/4, gpt-oss)
/// - Sparse MoE GQA scaling (Qwen3-30B-A3B, Qwen3-235B-A22B, Mixtral, etc.)
pub(crate) fn estimate_fallback_kv_bytes_per_token_f16_for_model(
    model_hint: Option<&str>,
    total_params_b: f64,
    active_params_b: f64,
) -> f64 {
    let total = if total_params_b.is_finite() && total_params_b > 0.0 {
        total_params_b.max(0.5)
    } else {
        7.0
    };
    let mut active = if active_params_b.is_finite() && active_params_b > 0.0 {
        active_params_b.min(total).max(0.3)
    } else {
        total
    };

    let hint_lower = model_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let hint = hint_lower.as_deref().unwrap_or("");

    let hint_is_moe = !hint.is_empty()
        && (contains_word(hint, "moe")
            || hint.contains("olmoe")
            || hint.contains("mixtral")
            || contains_word(hint, "8x7b")
            || contains_word(hint, "8x22b")
            || hint.contains("gpt-oss")
            || contains_word(hint, "a3b")
            || contains_word(hint, "a10b")
            || contains_word(hint, "a14b")
            || contains_word(hint, "a17b")
            || contains_word(hint, "a22b")
            || hint.contains("kimi-k2"));

    let is_moe = (active / total) < 0.75 || hint_is_moe;
    if is_moe && (active / total) >= 0.75 {
        active = if contains_word(hint, "a3b") {
            3.3_f64.min(total)
        } else if contains_word(hint, "a10b") {
            10.0_f64.min(total)
        } else if contains_word(hint, "a14b") {
            14.0_f64.min(total)
        } else if contains_word(hint, "a17b") {
            17.0_f64.min(total)
        } else if contains_word(hint, "a22b") {
            22.0_f64.min(total)
        } else {
            (total * 0.15).max(0.3).min(total)
        };
    }

    let eff_attention_params_b = if is_moe {
        (active.powf(0.78) * total.powf(0.22)).max(active)
    } else {
        total
    };

    // Baseline GQA-aware estimate (tighter for sparse MoE models whose KV heads follow active width).
    let generic_kv = if is_moe {
        (16_384.0 + eff_attention_params_b.sqrt() * 34_000.0).clamp(20_480.0, 262_144.0)
    } else {
        (16_384.0 + total.sqrt() * 36_000.0).clamp(24_576.0, 393_216.0)
    };

    if hint.is_empty() {
        return generic_kv;
    }

    // Qwen3.5 hybrid Gated DeltaNet (~75% fixed-state recurrent layers, ~25% full GQA layers).
    if hint.contains("qwen3.5") || hint.contains("qwen3_5") || hint.contains("qwen-3.5") {
        return if is_moe {
            (12_288.0 + active.sqrt() * 6_144.0).clamp(16_384.0, 49_152.0)
        } else {
            (16_384.0 + total.sqrt() * 8_192.0).clamp(16_384.0, 81_920.0)
        };
    }

    // MiniCPM4 / MiniCPM5 sparse InfLLM / compact-GQA hybrid architectures.
    if hint.contains("minicpm") {
        return if is_moe {
            (generic_kv * 0.40).clamp(16_384.0, 65_536.0)
        } else {
            (generic_kv * 0.45).clamp(20_480.0, 81_920.0)
        };
    }

    // Hybrid Mamba / SSM / Lightning-Attention models (~10–25% full attention layers).
    if hint.contains("nemotron-h")
        || hint.contains("nemotron-3")
        || hint.contains("mamba")
        || hint.contains("jamba")
        || hint.contains("bamba")
        || hint.contains("zamba")
        || hint.contains("lfm2")
        || hint.contains("granite-4")
        || hint.contains("falcon-h1")
        || hint.contains("kimi-linear")
        || hint.contains("minimax-01")
        || hint.contains("minimax-m1")
    {
        return (generic_kv * 0.30).clamp(16_384.0, 81_920.0);
    }

    // Multi-Head Latent Attention (MLA) MoE checkpoints (excluding dense distillates).
    let is_mla_family = !hint.contains("distill")
        && (hint.contains("deepseek-v2")
            || hint.contains("deepseek-v3")
            || hint.contains("deepseek-r1")
            || hint.contains("kimi-k2")
            || hint.contains("glm-4.5")
            || hint.contains("glm-4.7")
            || hint.contains("glm-5"));
    if is_mla_family && (is_moe || total >= 60.0) {
        return (24_576.0 + eff_attention_params_b.sqrt() * 9_000.0).clamp(24_576.0, 98_304.0);
    }

    // gpt-oss alternating full + SWA-128 attention with 64 head_dim.
    if hint.contains("gpt-oss") {
        return (16_384.0 + active.sqrt() * 6_000.0).clamp(20_480.0, 65_536.0);
    }

    // Gemma 3 / Gemma 4 5:1 local SWA to global attention ratio.
    if hint.contains("gemma-3")
        || hint.contains("gemma3")
        || hint.contains("gemma-4")
        || hint.contains("gemma4")
    {
        return (generic_kv * 0.45).clamp(20_480.0, 114_688.0);
    }

    // Qwen2.5 compact GQA (2–4 KV heads on <=8.5B dense checkpoints).
    if (hint.contains("qwen2.5") || hint.contains("qwen2_5")) && !is_moe && total <= 8.5 {
        return (generic_kv * 0.55).clamp(24_576.0, 65_536.0);
    }

    generic_kv
}

/// Resolve exact or architecture-aware fallback f16 KV-cache bytes/token for a `LocalModelSpec`.
pub(crate) fn estimate_spec_kv_bytes_per_token_f16(spec: &LocalModelSpec) -> f64 {
    if spec.kv_bytes_per_token_f16 > 0 {
        f64::from(spec.kv_bytes_per_token_f16)
    } else {
        let hint = format!("{} {} {}", spec.model_id, spec.hf_repo, spec.display_name);
        estimate_fallback_kv_bytes_per_token_f16_for_model(
            Some(&hint),
            spec.total_params_b,
            spec.active_params_b,
        )
    }
}

fn is_safetensors_serving_quant(quant: &str) -> bool {
    let q = quant.trim().to_ascii_uppercase().replace('-', "_");
    matches!(
        q.as_str(),
        "FP8" | "AWQ" | "GPTQ" | "NVFP4" | "INT8" | "W8A8" | "W4A16" | "INT4"
    ) || q.contains("FP8")
        || q.contains("NVFP4")
        || q.contains("AWQ")
        || q.contains("GPTQ")
        || q.contains("W4A16")
}

/// Kernel efficiency adjustment `(decode_mult, prefill_mult)` for safetensors quantization
/// formats that `benchmarks::quant_kernel_factors` leaves at `(1.0, 1.0)`.
/// Does NOT double-adjust `MXFP4`, `BF16`, `FP16`, `F16`, `F32`, or GGUF quants.
fn safetensors_quant_kernel_adjust(quant: &str, gpu_offload_pct: u8) -> (f64, f64) {
    let q = quant.trim().to_ascii_uppercase().replace('-', "_");
    let (gpu_pair, cpu_pair) = if q.contains("FP8") {
        ((1.06, 1.22), (0.96, 0.95))
    } else if q.contains("NVFP4") {
        ((1.05, 1.16), (0.95, 0.92))
    } else if q.contains("AWQ") {
        ((1.02, 1.05), (0.90, 0.88))
    } else if q.contains("GPTQ") {
        ((0.98, 1.00), (0.88, 0.85))
    } else if q.contains("W4A16") || q == "INT4" {
        ((1.00, 1.02), (0.90, 0.88))
    } else if q == "INT8" || q == "W8A8" {
        ((1.05, 1.15), (1.02, 1.04))
    } else {
        return (1.0, 1.0);
    };

    if gpu_offload_pct >= 100 {
        gpu_pair
    } else if gpu_offload_pct == 0 {
        cpu_pair
    } else {
        let f = f64::from(gpu_offload_pct) / 100.0;
        (
            gpu_pair.0 * f + cpu_pair.0 * (1.0 - f),
            gpu_pair.1 * f + cpu_pair.1 * (1.0 - f),
        )
    }
}

impl LocalHardwareProfile {
    /// Lock-free check for whether hardware detection has observed an active GPU.
    pub fn try_cached_has_gpu() -> Option<bool> {
        try_cached_has_gpu()
    }

    /// Spawn a one-shot background thread to warm `detect_cached()` without blocking the UI thread.
    pub fn spawn_background_detect() {
        spawn_background_detect()
    }

    /// Return a cached `LocalHardwareProfile` (populated on first call via `detect()`).
    /// Prefer this on UI paths so subprocess probes (`nvidia-smi`, `sysctl`, PowerShell)
    /// are not re-executed repeatedly; call `detect()` explicitly to force a refresh.
    pub fn detect_cached() -> Self {
        let lock = CACHED_HARDWARE_PROFILE.get_or_init(|| RwLock::new(None));
        if let Ok(guard) = lock.read() {
            if let Some(cached) = guard.as_ref() {
                store_cached_has_gpu(cached.has_gpu());
                return cached.clone();
            }
        }
        Self::detect()
    }

    /// Perform fresh cross-platform hardware detection (also refreshes the cached profile).
    pub fn detect() -> Self {
        #[cfg(target_os = "windows")]
        let win_hw = detect_windows_hardware();
        #[cfg(target_os = "windows")]
        let (cpu_model, physical_cores, logical_cores, has_avx2, has_avx512, has_neon) =
            detect_cpu(win_hw.as_ref());
        #[cfg(not(target_os = "windows"))]
        let (cpu_model, physical_cores, logical_cores, has_avx2, has_avx512, has_neon) =
            detect_cpu();
        #[cfg(target_os = "windows")]
        let (ram_total_gb, ram_available_gb) = detect_ram_gb_with_windows(win_hw.as_ref());
        #[cfg(not(target_os = "windows"))]
        let (ram_total_gb, ram_available_gb) = detect_ram_gb();
        #[cfg(target_os = "windows")]
        let (gpus, unexposed_host_gpus, mut gpu_access_hint, detected_cuda_ver) =
            detect_gpus(&cpu_model, ram_total_gb, win_hw.as_ref());
        #[cfg(not(target_os = "windows"))]
        let (gpus, unexposed_host_gpus, mut gpu_access_hint, detected_cuda_ver) =
            detect_gpus(&cpu_model, ram_total_gb);
        let accelerator = detect_accelerator(&gpus, detected_cuda_ver);

        let active_gpu = !gpus.is_empty() && accelerator.is_gpu();
        if !gpus.is_empty() && !accelerator.is_gpu() && gpu_access_hint.is_none() {
            let names = format_gpu_list(&gpus);
            gpu_access_hint = Some(if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
                format!(
                    "GPU detected ({names}), but macOS x86_64 llama.cpp builds run in CPU mode (Metal disabled on Intel Mac)."
                )
            } else {
                format!(
                    "GPU detected ({names}), but no usable GPU compute backend (CUDA, ROCm, or hardware Vulkan ICD) is available; falling back to CPU."
                )
            });
        }

        let active_gpus: Vec<DetectedGpu> = if active_gpu {
            let filtered: Vec<DetectedGpu> = gpus
                .iter()
                .filter(|g| match accelerator {
                    AcceleratorKind::Cuda { .. } => {
                        let low = g.name.to_ascii_lowercase();
                        low.contains("nvidia")
                            || low.contains("geforce")
                            || low.contains("rtx")
                            || low.contains("gtx")
                            || low.contains("quadro")
                            || low.contains("tesla")
                            || g.detection_source.to_ascii_lowercase().contains("nvidia")
                    }
                    AcceleratorKind::Rocm => {
                        let low = g.name.to_ascii_lowercase();
                        low.contains("amd")
                            || low.contains("radeon")
                            || low.contains("instinct")
                            || g.detection_source.to_ascii_lowercase().contains("rocm")
                    }
                    _ => true,
                })
                .cloned()
                .collect();
            if filtered.is_empty() {
                gpus.clone()
            } else {
                filtered
            }
        } else {
            gpus.clone()
        };

        let total_vram_gb: f64 = active_gpus.iter().map(|g| g.vram_gb).sum();
        let gpu_tdp_sum: f64 = active_gpus.iter().map(|g| g.tdp_watts).sum();
        let cpu_base_watts = estimate_cpu_watts(&cpu_model, logical_cores);

        let gpu_bandwidth_gb_s = estimate_total_gpu_bandwidth_gb_s(&active_gpus);
        let cpu_bandwidth_gb_s =
            estimate_cpu_bandwidth_gb_s(&cpu_model, physical_cores, ram_total_gb);

        // Under sustained LLM inference: GPU near ~85% TDP + CPU/RAM/fans overhead (or CPU-heavy if no active GPU).
        let estimated_load_watts = if active_gpu {
            if gpus.iter().all(|g| g.unified_memory) {
                gpu_tdp_sum.max(28.0)
            } else {
                (gpu_tdp_sum * 0.85 + cpu_base_watts * 0.55 + 45.0).round()
            }
        } else {
            (cpu_base_watts + 45.0).round()
        };

        let electricity_usd_per_kwh = 0.18;
        let estimated_hourly_power_usd =
            (((estimated_load_watts / 1000.0) * electricity_usd_per_kwh) * 10_000.0).round()
                / 10_000.0;

        let effective_gpus = if active_gpu { &gpus[..] } else { &[] };
        let (_, _, capability_tier, runnable_models_note) = synthesize_llm_capability(
            effective_gpus,
            if active_gpu { total_vram_gb } else { 0.0 },
            ram_total_gb,
            physical_cores,
        );

        let recommended_rig_label = if active_gpu && gpus.len() == 1 {
            let g = &gpus[0];
            if g.vram_gb > 0.0 {
                format!("1× {} ({:.0} GB)", short_gpu_name(&g.name), g.vram_gb)
            } else {
                short_gpu_name(&g.name)
            }
        } else if active_gpu && gpus.len() > 1 {
            let first = short_gpu_name(&gpus[0].name);
            format!(
                "{}× {} ({:.0} GB VRAM)",
                gpus.len(),
                first,
                total_vram_gb
            )
        } else {
            format!(
                "CPU-only ({} · {:.0} GB RAM)",
                short_cpu_name(&cpu_model),
                ram_total_gb
            )
        };

        let profile = Self {
            cpu_model,
            physical_cores,
            logical_cores,
            has_avx2,
            has_avx512,
            has_neon,
            ram_total_gb,
            ram_available_gb,
            gpus,
            unexposed_host_gpus,
            gpu_access_hint,
            total_vram_gb,
            accelerator,
            gpu_bandwidth_gb_s,
            cpu_bandwidth_gb_s,
            estimated_load_watts,
            electricity_usd_per_kwh,
            estimated_hourly_power_usd,
            recommended_rig_label,
            runnable_models_note,
            capability_tier,
        };

        store_cached_has_gpu(profile.has_gpu());
        let lock = CACHED_HARDWARE_PROFILE.get_or_init(|| RwLock::new(None));
        if let Ok(mut guard) = lock.write() {
            *guard = Some(profile.clone());
        }
        profile
    }

    pub fn has_gpu(&self) -> bool {
        !self.gpus.is_empty() && self.accelerator.is_gpu()
    }

    /// Single-card memory bandwidth (GB/s) of the primary GPU, used for profile matching
    /// and unknown-SKU scaling without double-counting multi-GPU aggregate bandwidth.
    pub fn primary_gpu_bandwidth_gb_s(&self) -> f64 {
        if self.gpus.is_empty() {
            return 0.0;
        }
        if self.gpus.len() == 1 && self.gpu_bandwidth_gb_s > 0.0 {
            return self.gpu_bandwidth_gb_s;
        }
        if let Some((_, _, _, _, bw)) = lookup_gpu_specs_opt(&self.gpus[0].name) {
            return bw;
        }
        if self.gpu_bandwidth_gb_s > 0.0 {
            self.gpu_bandwidth_gb_s / (1.0 + (self.gpus.len() - 1) as f64 * 0.85)
        } else {
            400.0
        }
    }

    pub fn gpu_headline(&self) -> String {
        if matches!(self.accelerator, AcceleratorKind::Tpu) {
            if let Some(g) = self.gpus.first() {
                return format!(
                    "{} · {:.0} GB HBM (~{:.0}W TDP)",
                    g.name, g.vram_gb, g.tdp_watts
                );
            }
            return format!(
                "{} · {:.0} GB HBM",
                self.accelerator.label(),
                self.total_vram_gb
            );
        }
        if self.gpus.is_empty() {
            if let Some(first) = self.unexposed_host_gpus.first() {
                if self.unexposed_host_gpus.len() == 1 {
                    return format!(
                        "Host GPU not accessible ({}) — CPU inference mode",
                        first.name
                    );
                }
                return format!(
                    "Host GPUs not accessible ({}× {}) — CPU inference mode",
                    self.unexposed_host_gpus.len(),
                    first.name
                );
            }
            "No discrete GPU detected (CPU inference mode)".to_owned()
        } else if !self.accelerator.is_gpu() {
            format!(
                "{} (no active GPU backend — CPU inference mode)",
                self.gpus[0].name
            )
        } else if self.gpus.len() == 1 {
            let g = &self.gpus[0];
            let mem_kind = if g.unified_memory {
                if g.name.to_ascii_lowercase().contains("apple") {
                    "unified Metal"
                } else {
                    "unified memory"
                }
            } else {
                "VRAM"
            };
            format!(
                "{} · {:.0} GB {mem_kind} (~{:.0}W TDP)",
                g.name, g.vram_gb, g.tdp_watts
            )
        } else {
            format!(
                "{}× {} · {:.0} GB total VRAM",
                self.gpus.len(),
                self.gpus[0].name,
                self.total_vram_gb
            )
        }
    }

    pub fn summary_line(&self) -> String {
        if matches!(self.accelerator, AcceleratorKind::Tpu) {
            format!(
                "{} · {:.0} GB HBM · {:.0} GB RAM",
                self.accelerator.label(),
                self.total_vram_gb,
                self.ram_total_gb
            )
        } else if self.has_gpu() {
            format!(
                "{} · {:.0} GB VRAM · {} ({}c/{}t) · {:.0} GB RAM",
                self.accelerator.label(),
                self.total_vram_gb,
                short_cpu_name(&self.cpu_model),
                self.physical_cores,
                self.logical_cores,
                self.ram_total_gb
            )
        } else {
            let simd = if self.has_avx512 {
                "AVX-512"
            } else if self.has_avx2 {
                "AVX2"
            } else if self.has_neon {
                "NEON"
            } else {
                "scalar"
            };
            format!(
                "CPU Mode · {} ({} physical cores / {} threads, {}) · {:.1} GB RAM ({:.1} GB free)",
                short_cpu_name(&self.cpu_model),
                self.physical_cores,
                self.logical_cores,
                simd,
                self.ram_total_gb,
                self.ram_available_gb
            )
        }
    }

    /// Optimal CPU thread count for llama.cpp GEMM prompt prefill (all available logical threads).
    pub fn recommended_cpu_batch_threads(&self) -> usize {
        self.logical_cores.max(self.physical_cores).clamp(1, 64)
    }

    /// KV-headroom-driven `(max_parallel_slots, unified_pool_cap_tokens)` ceiling for this GPU
    /// or unified-memory tier. Launch planning dynamically scales down from `max_parallel_slots`
    /// based on post-weight KV memory headroom.
    ///
    /// Tier envelope (discrete VRAM / Apple Silicon allocatable unified GPU pool):
    /// - >= 60 GB (64–192 GB GPU, 96–192 GB Apple Silicon): up to 10 slots, 327_680 pool cap
    /// - >= 44 GB (48 GB GPU, 64 GB Apple Silicon): up to 8 slots, 327_680 pool cap
    /// - >= 30 GB (32 GB RTX 5090, 40 GB A100, 48 GB Apple Silicon): up to 8 slots, 262_144 pool cap
    /// - >= 21.5 GB (24 GB GPU, 32–36 GB Apple Silicon): up to 6 slots, 196_608 pool cap
    /// - >= 14.5 GB (16 GB GPU, 24 GB Apple Silicon): up to 4 slots, 163_840 pool cap
    /// - >= 10.5 GB (12 GB GPU, 16–18 GB Apple Silicon): up to 4 slots, 131_072 pool cap
    /// - >= 7.5 GB (8–10 GB GPU): up to 3 slots (2–3 when KV headroom allows), 131_072 pool cap
    /// - < 7.5 GB (4–6 GB GPU): 1 slot, 65_536 pool cap
    pub(crate) fn gpu_slot_tier_limits(&self) -> (u32, u32) {
        let v = self.total_vram_gb;
        if v >= 60.0 {
            (10, 327_680)
        } else if v >= 44.0 {
            (8, 327_680)
        } else if v >= 30.0 {
            (8, 262_144)
        } else if v >= 21.5 {
            (6, 196_608)
        } else if v >= 14.5 {
            (4, 163_840)
        } else if v >= 10.5 {
            (4, 131_072)
        } else if v >= 7.5 {
            (3, 131_072)
        } else {
            (1, 65_536)
        }
    }

    /// Ergonomic wrapper that estimates throughput, memory fit, and recommendation score
    /// directly from a `LocalModelSpec`.
    pub fn estimate_spec(&self, spec: &LocalModelSpec) -> ModelHardwareEstimate {
        let profiles = cached_community_benchmarks();
        self.estimate_spec_with_profiles(&profiles, spec)
    }

    /// Same as `estimate_spec`, reusing a preloaded benchmark profile slice.
    pub fn estimate_spec_with_profiles(
        &self,
        profiles: &[HardwareBenchmarkProfile],
        spec: &LocalModelSpec,
    ) -> ModelHardwareEstimate {
        let kv_f16 = if spec.kv_bytes_per_token_f16 > 0 {
            Some(spec.kv_bytes_per_token_f16)
        } else {
            Some(estimate_spec_kv_bytes_per_token_f16(spec).round() as u32)
        };
        self.estimate_model_with_profiles(
            profiles,
            spec.size_bytes,
            spec.total_params_b,
            spec.active_params_b,
            spec.context_length,
            kv_f16,
            &spec.quant,
            spec.quality_tier,
            spec.supports_thinking,
            spec.supports_tools,
        )
    }

    /// Estimate throughput, memory fit, and recommendation score reusing preloaded benchmark profiles.
    #[allow(clippy::too_many_arguments)]
    pub fn estimate_model_with_profiles(
        &self,
        profiles: &[HardwareBenchmarkProfile],
        size_bytes: u64,
        total_params_b: f64,
        active_params_b: f64,
        max_context: u32,
        kv_bytes_per_token_f16: Option<u32>,
        quant: &str,
        quality_tier: u8,
        supports_thinking: bool,
        supports_tools: bool,
    ) -> ModelHardwareEstimate {
        const GIB: f64 = 1_073_741_824.0;
        let eff_total_params_b = if total_params_b.is_finite() && total_params_b > 0.0 {
            total_params_b
        } else {
            7.0
        };
        let eff_active_params_b = if active_params_b.is_finite() && active_params_b > 0.0 {
            active_params_b.min(eff_total_params_b)
        } else {
            eff_total_params_b
        };
        let file_gb = if size_bytes > 0 {
            (size_bytes as f64) / GIB
        } else {
            (eff_total_params_b * 1e9 * super::catalog::bytes_per_param(quant)) / GIB
        };
        let active_ratio = (eff_active_params_b / eff_total_params_b).clamp(0.02, 1.0);
        let is_moe = active_ratio < 0.75;
        let active_gb = (file_gb * active_ratio).max(0.35);

        // Exact unquantized (f16) KV-cache bytes per token.
        // Fallback approximates standard GQA architectures (MoE-aware) when metadata is absent.
        let kv_f16_bytes_per_tok: f64 = kv_bytes_per_token_f16
            .filter(|&b| b > 0)
            .map(f64::from)
            .unwrap_or_else(|| {
                estimate_fallback_kv_bytes_per_token_f16(eff_total_params_b, eff_active_params_b)
            });

        // Full GPU and hybrid GPU+CPU partial offload run with q8_0 KV cache (34 bytes per
        // 32-element block vs 64 bytes for f16). Pure CPU prefers f16 KV for tiled Flash Attention.
        let kv_bytes_gpu_q8 = kv_f16_bytes_per_tok * (34.0 / 64.0);
        let kv_bytes_cpu_f16 = kv_f16_bytes_per_tok;

        // Deduplicated descending candidate context sizes clamped to the model's native max_context.
        let ctx_ceiling = max_context.max(2_048);
        let mut candidates: Vec<u32> = Vec::with_capacity(4);
        for &c in &[65_536_u32, 49_152, 32_768, 16_384] {
            let clamped = c.min(ctx_ceiling);
            if !candidates.contains(&clamped) {
                candidates.push(clamped);
            }
        }
        let smallest_ctx = *candidates.last().unwrap_or(&ctx_ceiling);

        // Weight footprint plus runtime compute graph & scratch buffers.
        let weight_overhead_gb = if is_safetensors_serving_quant(quant) {
            (file_gb * 1.12) + 0.85
        } else {
            (file_gb * 1.08) + 0.45
        };
        let mem_for = |ctx: u32, kv_bytes_per_tok: f64, slots: u32| -> f64 {
            let kv_gb = (kv_bytes_per_tok * (ctx as f64) * (slots as f64)) / GIB;
            weight_overhead_gb + kv_gb
        };

        let effective_avail_ram = if self.ram_available_gb > 0.5 {
            self.ram_available_gb
        } else {
            self.ram_total_gb * 0.75
        };
        let cpu_optimal_limit = (self.ram_total_gb * 0.72).min(effective_avail_ram * 0.85);
        let cpu_tight_limit = (self.ram_total_gb * 0.86).min(effective_avail_ram * 0.95);

        let is_unified = !self.gpus.is_empty() && self.gpus.iter().all(|g| g.unified_memory);
        // Unified-memory vram_gb already encodes the OS-allocatable GPU pool; do not double-discount 0.75 * 0.90.
        let usable_vram = if is_unified {
            self.total_vram_gb * 0.95
        } else {
            self.total_vram_gb * 0.90
        };

        let (
            fit,
            gpu_offload_pct,
            decode_tok_s,
            prefill_tok_s,
            required_memory_gb,
            recommended_ctx_size,
            fit_note,
            benchmark_source,
            matched_profile,
            confidence,
        ) = if self.has_gpu() && self.total_vram_gb >= 4.0 {
            // Budget dynamically for multi-slot unified KV across all >=8 GB GPU / unified-memory
            // tiers at >=32K (or native ceiling when <32K) within the tier's unified KV pool cap,
            // then try 1-slot >=32K before falling back to 16K (1 slot) or downgrading to
            // GpuPartial / TooLarge.
            let (tier_max_slots, tier_pool_cap) = self.gpu_slot_tier_limits();
            let gpu_fit = if tier_max_slots > 1 {
                candidates
                    .iter()
                    .copied()
                    .filter(|&c| c >= 32_768 || c == ctx_ceiling)
                    .find_map(|c| {
                        (2..=tier_max_slots).rev().find_map(|slots| {
                            if u64::from(c).saturating_mul(u64::from(slots))
                                > u64::from(tier_pool_cap)
                            {
                                return None;
                            }
                            let r = mem_for(c, kv_bytes_gpu_q8, slots);
                            (r <= usable_vram).then_some((c, r, slots))
                        })
                    })
                    .or_else(|| {
                        candidates
                            .iter()
                            .copied()
                            .filter(|&c| c >= 32_768)
                            .find_map(|c| {
                                let r = mem_for(c, kv_bytes_gpu_q8, 1);
                                (r <= usable_vram).then_some((c, r, 1u32))
                            })
                    })
                    .or_else(|| {
                        candidates.iter().find_map(|&c| {
                            let r = mem_for(c, kv_bytes_gpu_q8, 1);
                            (r <= usable_vram).then_some((c, r, 1u32))
                        })
                    })
            } else {
                candidates.iter().find_map(|&c| {
                    let r = mem_for(c, kv_bytes_gpu_q8, 1);
                    (r <= usable_vram).then_some((c, r, 1u32))
                })
            };

            if let Some((ctx, req, gpu_slots)) = gpu_fit {
                let inf = infer_tps_with_profiles(
                    self,
                    profiles,
                    active_gb,
                    eff_active_params_b,
                    is_moe,
                    quant,
                    100,
                );
                let (q_dec, q_pre) = safetensors_quant_kernel_adjust(quant, 100);
                let dec = (inf.decode_tok_s * q_dec).clamp(2.0, 600.0);
                let pre = (inf.prefill_tok_s * q_pre).clamp(40.0, 30_000.0);
                let slot_note = if gpu_slots > 1 {
                    format!("{}K×{} q8 KV", ctx / 1024, gpu_slots)
                } else {
                    format!("{}K q8 KV", ctx / 1024)
                };
                let mem_label = if is_unified { "unified GPU memory" } else { "VRAM" };
                (
                    ExecutionFit::GpuOptimal,
                    100,
                    dec,
                    pre,
                    req,
                    ctx,
                    format!(
                        "Fits 100% in {:.0} GB {mem_label} ({req:.1} GB needed incl. {slot_note})",
                        self.total_vram_gb
                    ),
                    inf.source,
                    inf.matched_profile,
                    inf.confidence,
                )
            } else if !is_unified {
                // Discrete GPU + separate system RAM: check hybrid partial GPU offload (q8_0 KV).
                let max_hybrid_mem = usable_vram + cpu_tight_limit;
                if let Some((ctx, req)) = candidates.iter().find_map(|&c| {
                    let r = mem_for(c, kv_bytes_gpu_q8, 1);
                    (r <= max_hybrid_mem).then_some((c, r))
                }) {
                    let offload = ((usable_vram / req).clamp(0.15, 0.90) * 100.0).round() as u8;
                    let inf = infer_tps_with_profiles(
                        self,
                        profiles,
                        active_gb,
                        eff_active_params_b,
                        is_moe,
                        quant,
                        offload,
                    );
                    let (q_dec, q_pre) = safetensors_quant_kernel_adjust(quant, offload);
                    let dec = (inf.decode_tok_s * q_dec).clamp(0.8, 300.0);
                    let pre = (inf.prefill_tok_s * q_pre).clamp(5.0, 12_000.0);
                    (
                        ExecutionFit::GpuPartial,
                        offload,
                        dec,
                        pre,
                        req,
                        ctx,
                        format!(
                            "Hybrid {offload}% GPU + {}% CPU RAM ({req:.1} GB needed at {}K q8 KV)",
                            100 - offload,
                            ctx / 1024
                        ),
                        inf.source,
                        inf.matched_profile,
                        inf.confidence,
                    )
                } else {
                    let min_req = mem_for(smallest_ctx, kv_bytes_gpu_q8, 1);
                    (
                        ExecutionFit::TooLarge,
                        0,
                        0.0,
                        0.0,
                        min_req,
                        smallest_ctx,
                        format!(
                            "Requires {min_req:.1} GB at {}K ctx; exceeds {:.0} GB VRAM + {:.0} GB RAM",
                            smallest_ctx / 1024,
                            self.total_vram_gb,
                            self.ram_total_gb
                        ),
                        String::new(),
                        String::new(),
                        "Exceeds memory envelope".to_owned(),
                    )
                }
            } else {
                // Unified memory shares one physical pool with system RAM — do NOT double-count VRAM + RAM.
                let min_req = mem_for(smallest_ctx, kv_bytes_gpu_q8, 1);
                (
                    ExecutionFit::TooLarge,
                    0,
                    0.0,
                    0.0,
                    min_req,
                    smallest_ctx,
                    format!(
                        "Requires {min_req:.1} GB at {}K ctx; exceeds {:.0} GB unified GPU memory budget",
                        smallest_ctx / 1024,
                        self.total_vram_gb
                    ),
                    String::new(),
                    String::new(),
                    "Exceeds unified memory budget".to_owned(),
                )
            }
        } else {
            // Pure CPU inference with f16 KV cache (for tiled Flash Attention).
            // Check comfortable RAM budget across descending candidate contexts first;
            // then fall back to tight RAM budget at <=32K then 16K before TooLarge.
            if let Some((ctx, req)) = candidates.iter().find_map(|&c| {
                let r = mem_for(c, kv_bytes_cpu_f16, 1);
                (r <= cpu_optimal_limit).then_some((c, r))
            }) {
                let inf = infer_tps_with_profiles(
                    self,
                    profiles,
                    active_gb,
                    eff_active_params_b,
                    is_moe,
                    quant,
                    0,
                );
                let (q_dec, q_pre) = safetensors_quant_kernel_adjust(quant, 0);
                let dec = (inf.decode_tok_s * q_dec).clamp(0.5, 150.0);
                let pre = (inf.prefill_tok_s * q_pre).clamp(2.0, 2_500.0);
                (
                    ExecutionFit::CpuOptimal,
                    0,
                    dec,
                    pre,
                    req,
                    ctx,
                    format!(
                        "Fits comfortably in {:.0} GB RAM ({req:.1} GB needed incl. {}K f16 KV)",
                        self.ram_total_gb,
                        ctx / 1024
                    ),
                    inf.source,
                    inf.matched_profile,
                    inf.confidence,
                )
            } else if let Some((ctx, req)) = candidates
                .iter()
                .copied()
                .filter(|&c| c <= 32_768 || candidates.len() == 1)
                .find_map(|c| {
                    let r = mem_for(c, kv_bytes_cpu_f16, 1);
                    (r <= cpu_tight_limit).then_some((c, r))
                })
            {
                let inf = infer_tps_with_profiles(
                    self,
                    profiles,
                    active_gb,
                    eff_active_params_b,
                    is_moe,
                    quant,
                    0,
                );
                let (q_dec, q_pre) = safetensors_quant_kernel_adjust(quant, 0);
                let dec = ((inf.decode_tok_s * q_dec).clamp(0.5, 150.0) * 0.95 * 10.0).round() / 10.0;
                let pre = ((inf.prefill_tok_s * q_pre).clamp(2.0, 2_500.0) * 0.95 * 10.0).round() / 10.0;
                (
                    ExecutionFit::CpuTight,
                    0,
                    dec,
                    pre,
                    req,
                    ctx,
                    format!(
                        "Fits in {:.0} GB RAM with tight headroom ({req:.1} GB needed at {}K f16 KV)",
                        self.ram_total_gb,
                        ctx / 1024
                    ),
                    inf.source,
                    inf.matched_profile,
                    inf.confidence,
                )
            } else {
                let min_req = mem_for(smallest_ctx, kv_bytes_cpu_f16, 1);
                (
                    ExecutionFit::TooLarge,
                    0,
                    0.0,
                    0.0,
                    min_req,
                    smallest_ctx,
                    format!(
                        "Needs {min_req:.1} GB RAM at {}K ctx (exceeds safe limit for {:.0} GB RAM / {:.1} GB free)",
                        smallest_ctx / 1024,
                        self.ram_total_gb,
                        effective_avail_ram
                    ),
                    String::new(),
                    String::new(),
                    "Exceeds safe RAM limit".to_owned(),
                )
            }
        };

        let recommendation_score = self.compute_recommendation_score(
            fit,
            decode_tok_s,
            prefill_tok_s,
            required_memory_gb,
            recommended_ctx_size,
            file_gb,
            eff_total_params_b,
            eff_active_params_b,
            kv_f16_bytes_per_tok,
            quality_tier,
            supports_thinking,
            supports_tools,
        );

        ModelHardwareEstimate {
            fit,
            gpu_offload_pct,
            estimated_decode_tok_s: (decode_tok_s * 10.0).round() / 10.0,
            estimated_prefill_tok_s: (prefill_tok_s * 10.0).round() / 10.0,
            required_memory_gb: (required_memory_gb * 10.0).round() / 10.0,
            recommended_ctx_size,
            recommendation_score: (recommendation_score * 10.0).round() / 10.0,
            fit_note,
            benchmark_source,
            matched_profile,
            confidence,
        }
    }

    /// Recompute the composite recommendation score using an observed local decode tok/s
    /// measurement when available (used by `rank_models_for_hardware`).
    #[allow(clippy::too_many_arguments)]
    pub fn recompute_score_with_measured_tps(
        &self,
        est: &ModelHardwareEstimate,
        spec: &LocalModelSpec,
        measured_decode_tok_s: f64,
    ) -> f64 {
        let kv_f16_bytes_per_tok = estimate_spec_kv_bytes_per_token_f16(spec);
        let score = self.compute_recommendation_score(
            est.fit,
            measured_decode_tok_s,
            est.estimated_prefill_tok_s,
            est.required_memory_gb,
            est.recommended_ctx_size,
            spec.size_gb(),
            spec.total_params_b,
            spec.active_params_b,
            kv_f16_bytes_per_tok,
            spec.quality_tier,
            spec.supports_thinking,
            spec.supports_tools,
        );
        (score * 10.0).round() / 10.0
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_recommendation_score(
        &self,
        fit: ExecutionFit,
        decode_tok_s: f64,
        prefill_tok_s: f64,
        required_memory_gb: f64,
        recommended_ctx_size: u32,
        file_gb: f64,
        total_params_b: f64,
        active_params_b: f64,
        kv_f16_bytes_per_tok: f64,
        quality_tier: u8,
        supports_thinking: bool,
        supports_tools: bool,
    ) -> f64 {
        if !fit.runnable() {
            return -1000.0;
        }
        let is_moe = total_params_b > 0.0 && (active_params_b / total_params_b) < 0.75;
        let effective_avail_ram = if self.ram_available_gb > 0.5 {
            self.ram_available_gb
        } else {
            self.ram_total_gb * 0.75
        };

        // Diminishing returns above 50 tok/s so 8B-14B models beat 4B on 12-16 GB GPUs.
        let base_speed = (decode_tok_s.min(50.0) / 8.0).ln_1p() * 21.0;
        let extra_speed = (decode_tok_s - 50.0).clamp(0.0, 150.0) / 50.0;
        let speed_score = base_speed + extra_speed;

        let prefill_score = (prefill_tok_s.min(2000.0) / 40.0).ln_1p() * 10.0;

        // Finer quality differentiation combining quality_tier and log(effective_params).
        let effective_params_b = if is_moe {
            (total_params_b * 0.72).max(active_params_b)
        } else {
            total_params_b
        };
        let quality_score =
            (quality_tier as f64) * 14.0 + effective_params_b.max(1.0).ln() * 11.5;

        // Active multi-persona agent prompts with core_tool_schemas use ~28-30K tokens;
        // 48K-64K context gives comfortable multi-turn web/tool headroom whereas 32K is tight.
        let ctx_bonus = if recommended_ctx_size >= 49_152 {
            16.0
        } else if recommended_ctx_size >= 32_768 {
            4.0
        } else {
            -16.0
        };

        let fit_bonus = match fit {
            ExecutionFit::GpuOptimal => 24.0,
            ExecutionFit::CpuOptimal => 14.0,
            ExecutionFit::GpuPartial => 2.0,
            ExecutionFit::CpuTight => -10.0,
            ExecutionFit::TooLarge => -1000.0,
        };

        // Prefer tool-calling models for agentic persona loops.
        let tool_bonus = if supports_tools { 8.0 } else { -4.0 };

        let slow_penalty = if decode_tok_s < 4.5 {
            -28.0
        } else if decode_tok_s < 8.0 {
            -10.0
        } else {
            0.0
        };

        let tiny_penalty = if total_params_b < 2.5 { -24.0 } else { 0.0 };

        // Default effort disables invisible <think> chains on Local LLM, so thinking-capable
        // models carry only a tiny complexity adjustment unless the user opts into medium/high.
        let thinking_adjust = if supports_thinking { -2.0 } else { 0.0 };

        // On CPU-only rigs, multi-turn agent contexts (12K-32K tokens) stream KV cache from
        // RAM on every decode token. Reward low-KV-per-token architectures (e.g., hybrid linear
        // attention / DeltaNet at ~32 KiB/tok vs full attention at ~144 KiB/tok) based on the
        // actual 16K-token KV bandwidth fraction relative to active weights.
        let cpu_kv_efficiency = if !self.has_gpu() {
            const GIB: f64 = 1_073_741_824.0;
            let active_ratio = if total_params_b > 0.0 {
                (active_params_b / total_params_b).clamp(0.02, 1.0)
            } else {
                1.0
            };
            let active_gb = (file_gb * active_ratio).max(0.5);
            let kv_16k_gb = (kv_f16_bytes_per_tok * 16_384.0) / GIB;
            let kv_frac = kv_16k_gb / (active_gb + kv_16k_gb);
            // Low KV fraction (~0.15) gets +5; high KV fraction (~0.45+) gets -6.
            ((0.30 - kv_frac) * 32.0).clamp(-8.0, 6.0)
        } else {
            0.0
        };

        // Practical download-size & RAM-pressure penalty on CPU-only rigs:
        // keeps 16-core 31-32 GB CPU machines recommending fast, practical 4B instruct models
        // as #1 while larger MoE models remain runnable & surface as HIGHEST QUALITY.
        let cpu_size_penalty = if !self.has_gpu() {
            let mut pen = 0.0;
            if file_gb > 8.0 && effective_avail_ram < 36.0 {
                pen -= (8.0 + (file_gb - 8.0) * 2.0).min(24.0);
            }
            let ram_frac = required_memory_gb / self.ram_total_gb.max(1.0);
            if ram_frac > 0.55 {
                pen -= ((ram_frac - 0.55) * 45.0).min(16.0);
            }
            pen
        } else {
            0.0
        };

        speed_score
            + prefill_score
            + quality_score
            + ctx_bonus
            + fit_bonus
            + tool_bonus
            + slow_penalty
            + tiny_penalty
            + thinking_adjust
            + cpu_kv_efficiency
            + cpu_size_penalty
    }
}

#[cfg(target_os = "windows")]
fn detect_cpu(win_hw: Option<&WindowsHwSnapshot>) -> (String, usize, usize, bool, bool, bool) {
    detect_cpu_inner(win_hw)
}

#[cfg(not(target_os = "windows"))]
fn detect_cpu() -> (String, usize, usize, bool, bool, bool) {
    detect_cpu_inner()
}

#[cfg(target_os = "windows")]
fn detect_cpu_inner(win_hw: Option<&WindowsHwSnapshot>) -> (String, usize, usize, bool, bool, bool) {
    let mut logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut model = format!("{} ({logical} threads)", std::env::consts::ARCH);
    let mut physical = if cfg!(target_arch = "aarch64") {
        logical
    } else {
        (logical / 2).max(1)
    };
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let (has_avx2, has_avx512) = (
        std::arch::is_x86_feature_detected!("avx2"),
        std::arch::is_x86_feature_detected!("avx512f"),
    );
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let (has_avx2, has_avx512) = (false, false);
    let has_neon = cfg!(target_arch = "aarch64");

    if let Some(hw) = win_hw {
        if !hw.cpu_name.is_empty() {
            model = hw.cpu_name.clone();
        }
        if hw.physical_cores > 0 {
            physical = hw.physical_cores;
        }
        if hw.logical_cores > 0 {
            logical = hw.logical_cores;
        }
    } else if let Ok(id) = std::env::var("PROCESSOR_IDENTIFIER") {
        if !id.trim().is_empty() {
            model = id.trim().to_owned();
        }
    }

    (
        model,
        physical.min(logical).max(1),
        logical,
        has_avx2,
        has_avx512,
        has_neon,
    )
}

#[cfg(not(target_os = "windows"))]
fn detect_cpu_inner() -> (String, usize, usize, bool, bool, bool) {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut model = format!("{} ({logical} threads)", std::env::consts::ARCH);
    let mut physical = if cfg!(target_arch = "aarch64") {
        logical
    } else {
        (logical / 2).max(1)
    };
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let (has_avx2, has_avx512) = (
        std::arch::is_x86_feature_detected!("avx2"),
        std::arch::is_x86_feature_detected!("avx512f"),
    );
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let (has_avx2, has_avx512) = (false, false);
    let has_neon = cfg!(target_arch = "aarch64");

    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
            let mut found_model = false;
            let mut core_pairs = BTreeSet::new();
            let mut cur_phys = None::<usize>;
            let mut cur_core = None::<usize>;
            let mut reported_cpu_cores = None::<usize>;

            for line in text.lines() {
                if line.trim().is_empty() {
                    if let (Some(p), Some(c)) = (cur_phys.take(), cur_core.take()) {
                        core_pairs.insert((p, c));
                    }
                    continue;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if !found_model
                        && (key == "model name" || key == "Hardware" || key == "Model")
                        && !val.is_empty()
                    {
                        model = val.to_owned();
                        found_model = true;
                    } else if key == "physical id" {
                        cur_phys = val.parse::<usize>().ok();
                    } else if key == "core id" {
                        cur_core = val.parse::<usize>().ok();
                    } else if key == "cpu cores" && reported_cpu_cores.is_none() {
                        reported_cpu_cores = val.parse::<usize>().ok();
                    }
                }
            }
            if let (Some(p), Some(c)) = (cur_phys, cur_core) {
                core_pairs.insert((p, c));
            }
            if !core_pairs.is_empty() {
                physical = core_pairs.len();
            } else if let Some(sysfs_cores) = detect_linux_sysfs_physical_cores() {
                physical = sysfs_cores;
            } else if let Some(c) = reported_cpu_cores.filter(|&c| c > 0) {
                physical = c;
            } else if cfg!(target_arch = "aarch64") {
                physical = logical;
            }
        } else if let Some(sysfs_cores) = detect_linux_sysfs_physical_cores() {
            physical = sysfs_cores;
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(brand) = run_cmd_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]) {
            if !brand.is_empty() {
                model = brand;
            }
        }
        if let Some(p) = run_cmd_stdout("sysctl", &["-n", "hw.physicalcpu"])
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            physical = p;
        }
    }

    (
        model,
        physical.min(logical).max(1),
        logical,
        has_avx2,
        has_avx512,
        has_neon,
    )
}

#[cfg(target_os = "linux")]
fn detect_linux_sysfs_physical_cores() -> Option<usize> {
    let entries = fs::read_dir("/sys/devices/system/cpu").ok()?;
    let mut sibling_groups = BTreeSet::new();
    let mut pkg_core_pairs = BTreeSet::new();

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name
            .strip_prefix("cpu")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let topo = entry.path().join("topology");
        if let Ok(siblings) = fs::read_to_string(topo.join("thread_siblings_list"))
            .or_else(|_| fs::read_to_string(topo.join("core_cpus_list")))
        {
            let trimmed = siblings.trim();
            if !trimmed.is_empty() {
                sibling_groups.insert(trimmed.to_owned());
                continue;
            }
        }
        if let (Ok(pkg), Ok(core)) = (
            fs::read_to_string(topo.join("physical_package_id")),
            fs::read_to_string(topo.join("core_id")),
        ) {
            if let (Ok(p), Ok(c)) = (pkg.trim().parse::<i32>(), core.trim().parse::<i32>()) {
                if c >= 0 {
                    pkg_core_pairs.insert((p, c));
                }
            }
        }
    }

    if !sibling_groups.is_empty() {
        Some(sibling_groups.len())
    } else if !pkg_core_pairs.is_empty() {
        Some(pkg_core_pairs.len())
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn read_linux_cgroup_memory_limit() -> Option<(u64, Option<u64>)> {
    let parse_limit = |raw: &str| -> Option<u64> {
        let t = raw.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("max") {
            return None;
        }
        let val = t.parse::<u64>().ok()?;
        // Ignore kernel sentinel "unlimited" values (e.g. 2^63 - 4096 in cgroup v1).
        if val == 0 || val >= (1u64 << 60) {
            return None;
        }
        Some(val)
    };
    let read_u64 = |p: &Path| -> Option<u64> { fs::read_to_string(p).ok()?.trim().parse().ok() };

    let mut v2_dirs = Vec::new();
    let mut v1_dirs = Vec::new();
    if let Ok(cg) = fs::read_to_string("/proc/self/cgroup") {
        for line in cg.lines() {
            let mut parts = line.splitn(3, ':');
            let _hier = parts.next();
            let controllers = parts.next().unwrap_or("");
            let rel = parts.next().unwrap_or("").trim().trim_start_matches('/');
            if controllers.is_empty() && !rel.is_empty() {
                v2_dirs.push(Path::new("/sys/fs/cgroup").join(rel));
            } else if controllers.split(',').any(|c| c == "memory") && !rel.is_empty() {
                v1_dirs.push(Path::new("/sys/fs/cgroup/memory").join(rel));
            }
        }
    }
    v2_dirs.push(PathBuf::from("/sys/fs/cgroup"));
    v1_dirs.push(PathBuf::from("/sys/fs/cgroup/memory"));

    // Walk cgroup v2 hierarchy (and root fallback) taking the tightest active limit.
    let mut best_limit = None::<(u64, Option<u64>)>;
    for dir in v2_dirs {
        let mut cur_dir = Some(dir.as_path());
        while let Some(d) = cur_dir {
            if let Ok(raw) = fs::read_to_string(d.join("memory.max")) {
                if let Some(lim) = parse_limit(&raw) {
                    let cur = read_u64(&d.join("memory.current"));
                    if best_limit.is_none_or(|(prev, _)| lim < prev) {
                        best_limit = Some((lim, cur));
                    }
                }
            }
            if d == Path::new("/sys/fs/cgroup") {
                break;
            }
            cur_dir = d.parent().filter(|p| p.starts_with("/sys/fs/cgroup"));
        }
    }
    if best_limit.is_some() {
        return best_limit;
    }

    // Fallback to cgroup v1 memory controller.
    for dir in v1_dirs {
        let mut cur_dir = Some(dir.as_path());
        while let Some(d) = cur_dir {
            if let Ok(raw) = fs::read_to_string(d.join("memory.limit_in_bytes")) {
                if let Some(lim) = parse_limit(&raw) {
                    let cur = read_u64(&d.join("memory.usage_in_bytes"));
                    if best_limit.is_none_or(|(prev, _)| lim < prev) {
                        best_limit = Some((lim, cur));
                    }
                }
            }
            if d == Path::new("/sys/fs/cgroup/memory") {
                break;
            }
            cur_dir = d.parent().filter(|p| p.starts_with("/sys/fs/cgroup/memory"));
        }
    }
    best_limit
}

#[cfg(target_os = "macos")]
fn detect_macos_available_ram_bytes(total_bytes: u64) -> Option<u64> {
    let out = run_cmd_stdout("vm_stat", &[])?;
    let mut page_size: u64 = 4096;
    let mut avail_pages: u64 = 0;
    for line in out.lines() {
        if let Some(idx) = line.find("page size of ") {
            let rest = &line[idx + "page size of ".len()..];
            let parsed = parse_first_u64(rest);
            if parsed >= 4096 {
                page_size = parsed;
            }
            continue;
        }
        if let Some((key, val)) = line.split_once(':') {
            let key_lower = key.trim().to_ascii_lowercase();
            if matches!(
                key_lower.as_str(),
                "pages free" | "pages inactive" | "pages speculative" | "pages purgeable"
            ) {
                let digits = val.trim().trim_end_matches('.');
                if let Ok(n) = digits.parse::<u64>() {
                    avail_pages = avail_pages.saturating_add(n);
                }
            }
        }
    }
    if avail_pages == 0 {
        return None;
    }
    Some(avail_pages.saturating_mul(page_size).min(total_bytes))
}

#[cfg(target_os = "windows")]
fn detect_ram_gb_with_windows(win_hw: Option<&WindowsHwSnapshot>) -> (f64, f64) {
    if let Some((total, avail)) = sample_windows_ram_gb_ffi() {
        return (total, avail);
    }
    if let Some(hw) = win_hw {
        if let (Some(total), Some(avail)) = (hw.ram_total_gb, hw.ram_available_gb) {
            return (total, avail);
        }
    }
    (16.0, 8.0)
}

#[cfg(not(target_os = "windows"))]
fn detect_ram_gb() -> (f64, f64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = fs::read_to_string("/proc/meminfo") {
            let mut total_kb = 0_u64;
            let mut avail_kb = 0_u64;
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total_kb = parse_first_u64(rest);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = parse_first_u64(rest);
                }
            }
            if total_kb > 0 {
                let mut total_bytes = total_kb.saturating_mul(1024);
                let mut avail_bytes = avail_kb.saturating_mul(1024).min(total_bytes);
                if let Some((cg_limit, cg_used)) = read_linux_cgroup_memory_limit() {
                    if cg_limit < total_bytes {
                        total_bytes = cg_limit;
                        avail_bytes = match cg_used {
                            Some(used) => cg_limit.saturating_sub(used).min(avail_bytes),
                            None => avail_bytes.min(cg_limit),
                        };
                    }
                }
                const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
                return (total_bytes as f64 / GIB, avail_bytes as f64 / GIB);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(bytes_str) = run_cmd_stdout("sysctl", &["-n", "hw.memsize"]) {
            let bytes = parse_first_u64(&bytes_str);
            if bytes > 0 {
                const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
                let total_gb = bytes as f64 / GIB;
                let avail_gb = detect_macos_available_ram_bytes(bytes)
                    .map(|b| b as f64 / GIB)
                    .unwrap_or(total_gb * 0.65);
                return (total_gb, avail_gb);
            }
        }
    }

    (16.0, 8.0)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum DevAccess {
    Accessible,
    PermissionDenied,
    Missing,
}

#[cfg(target_os = "linux")]
fn check_dev_access(path: &Path) -> DevAccess {
    use std::os::unix::fs::OpenOptionsExt;
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(_) => DevAccess::Accessible,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => DevAccess::PermissionDenied,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DevAccess::Missing,
        Err(_) => DevAccess::Missing,
    }
}

#[cfg(target_os = "linux")]
fn any_dri_render_accessible() -> bool {
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("renderD") && check_dev_access(&entry.path()) == DevAccess::Accessible {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn has_linux_rocm_support() -> bool {
    if check_dev_access(Path::new("/dev/kfd")) != DevAccess::Accessible {
        return false;
    }
    // Check standard ROCm HIP runtime library locations.
    for lib in [
        "/opt/rocm/lib/libamdhip64.so",
        "/usr/lib/x86_64-linux-gnu/libamdhip64.so",
        "/usr/lib64/libamdhip64.so",
        "/usr/lib/libamdhip64.so",
    ] {
        if Path::new(lib).exists() {
            return true;
        }
    }
    if let Ok(entries) = fs::read_dir("/opt/rocm/lib") {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("libamdhip64.so")
            {
                return true;
            }
        }
    }
    // Check ROCm userspace tools in /opt/rocm/bin or PATH.
    for tool in ["rocm-smi", "amd-smi", "rocminfo"] {
        if Path::new("/opt/rocm/bin").join(tool).is_file() || executable_in_path(tool) {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn has_linux_hardware_vulkan_icd() -> bool {
    if !any_dri_render_accessible() {
        return false;
    }

    let is_hardware_icd_file = |path: &Path| -> bool {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            return false;
        }
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if fname.contains("lvp")
            || fname.contains("llvmpipe")
            || fname.contains("lavapipe")
            || fname.contains("swiftshader")
        {
            return false;
        }
        let Ok(content) = fs::read_to_string(path) else {
            return false;
        };
        let lower = content.to_ascii_lowercase();
        if lower.contains("libvulkan_lvp")
            || lower.contains("llvmpipe")
            || lower.contains("lavapipe")
            || lower.contains("swiftshader")
        {
            return false;
        }
        lower.contains("library_path")
    };

    // Per Vulkan Loader spec, VK_DRIVER_FILES / VK_ICD_FILENAMES override default ICD search paths
    // rather than augmenting them; short-circuit immediately when set and non-empty.
    for var in ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return std::env::split_paths(&val).any(|p| is_hardware_icd_file(&p));
            }
        }
    }

    for dir in [
        "/usr/share/vulkan/icd.d",
        "/etc/vulkan/icd.d",
        "/usr/local/share/vulkan/icd.d",
    ] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if is_hardware_icd_file(&entry.path()) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn executable_in_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(name).is_file() {
            return true;
        }
    }
    false
}

fn detect_accelerator(
    gpus: &[DetectedGpu],
    detected_cuda_version: Option<String>,
) -> AcceleratorKind {
    if gpus.is_empty() {
        return AcceleratorKind::Cpu;
    }

    // b13033 macOS x64 builds compile with GGML_METAL=OFF.
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return AcceleratorKind::Cpu;
    }

    // Only classify Apple Silicon unified GPUs as Metal (never AMD Strix Halo!).
    if gpus
        .iter()
        .all(|g| g.unified_memory && g.name.to_ascii_lowercase().contains("apple"))
    {
        return AcceleratorKind::Metal;
    }

    let first_lower = gpus[0].name.to_ascii_lowercase();
    if first_lower.contains("nvidia")
        || first_lower.contains("geforce")
        || first_lower.contains("rtx")
        || first_lower.contains("quadro")
        || first_lower.contains("tesla")
        || first_lower.contains("a100")
        || first_lower.contains("h100")
        || first_lower.contains("h200")
        || first_lower.contains("b200")
        || first_lower.contains("l40")
        || gpus[0].detection_source.contains("nvidia")
    {
        return AcceleratorKind::Cuda {
            cuda_version: detected_cuda_version,
        };
    }

    if first_lower.contains("amd")
        || first_lower.contains("radeon")
        || first_lower.contains("mi300")
        || first_lower.contains("instinct")
        || first_lower.contains("strix halo")
        || first_lower.contains("8060s")
        || first_lower.contains("8050s")
    {
        #[cfg(target_os = "linux")]
        {
            if has_linux_rocm_support() {
                return AcceleratorKind::Rocm;
            }
            if has_linux_hardware_vulkan_icd() {
                return AcceleratorKind::Vulkan;
            }
            return AcceleratorKind::Cpu;
        }
        #[cfg(target_os = "windows")]
        {
            let has_hip = std::env::var_os("HIP_PATH").is_some()
                || executable_in_path("hipinfo.exe")
                || Path::new(r"C:\Windows\System32\amdhip64.dll").exists();
            return if has_hip {
                AcceleratorKind::Rocm
            } else {
                AcceleratorKind::Vulkan
            };
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            return AcceleratorKind::Vulkan;
        }
    }

    // Intel Arc or other discrete GPUs.
    #[cfg(target_os = "linux")]
    {
        if has_linux_hardware_vulkan_icd() {
            AcceleratorKind::Vulkan
        } else {
            AcceleratorKind::Cpu
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        AcceleratorKind::Vulkan
    }
}

fn sort_gpus_discrete_first(gpus: &mut [DetectedGpu]) {
    gpus.sort_by(|a, b| {
        a.unified_memory.cmp(&b.unified_memory).then_with(|| {
            b.vram_gb
                .partial_cmp(&a.vram_gb)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
}

fn parse_leading_f64(s: &str) -> Option<f64> {
    s.split_whitespace().next()?.trim().parse::<f64>().ok()
}

/// Parse single `nvidia-smi -q` output for BOTH CUDA version and all GPUs (name, VRAM, power limit).
fn parse_nvidia_smi_query(out: &str) -> (Vec<DetectedGpu>, Option<String>) {
    let mut cuda_version = None::<String>;
    let mut gpus = Vec::new();

    struct PendingGpu {
        name: Option<String>,
        vram_gb: Option<f64>,
        power_limit_w: Option<f64>,
        default_power_limit_w: Option<f64>,
    }
    let flush = |pending: &mut Option<PendingGpu>, gpus: &mut Vec<DetectedGpu>| {
        if let Some(p) = pending.take() {
            if let Some(name) = p.name.filter(|s| !s.is_empty()) {
                let vram_gb = p.vram_gb.unwrap_or_else(|| lookup_gpu_specs(&name).0);
                let tdp_w = p
                    .power_limit_w
                    .or(p.default_power_limit_w)
                    .filter(|&w| w > 10.0)
                    .unwrap_or_else(|| lookup_gpu_specs(&name).1);
                gpus.push(DetectedGpu {
                    name,
                    vram_gb,
                    tdp_watts: tdp_w,
                    unified_memory: false,
                    detection_source: "nvidia-smi".to_owned(),
                });
            }
        }
    };

    let mut current: Option<PendingGpu> = None;
    let mut section = String::new();

    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if indent == 0 && trimmed.starts_with("GPU ") {
            flush(&mut current, &mut gpus);
            current = Some(PendingGpu {
                name: None,
                vram_gb: None,
                power_limit_w: None,
                default_power_limit_w: None,
            });
            section.clear();
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key == "CUDA Version" && cuda_version.is_none() {
                let ver = val.split_whitespace().next().unwrap_or("");
                if !ver.is_empty() && ver.chars().all(|c| c.is_ascii_digit() || c == '.') {
                    cuda_version = Some(ver.to_owned());
                }
                continue;
            }
            if let Some(cur) = current.as_mut() {
                if key == "Product Name" && !val.is_empty() && val != "N/A" {
                    cur.name = Some(val.to_owned());
                } else if section == "FB Memory Usage" && key == "Total" {
                    if let Some(num) = parse_leading_f64(val) {
                        let lower_val = val.to_ascii_lowercase();
                        let gb = if lower_val.contains("gib") || lower_val.contains("gb") {
                            num.round()
                        } else {
                            (num / 1024.0).round()
                        };
                        if gb > 0.0 {
                            cur.vram_gb = Some(gb);
                        }
                    }
                } else if section.contains("Power Readings") {
                    if matches!(
                        key,
                        "Current Power Limit" | "Power Limit" | "Enforced Power Limit"
                    ) {
                        if let Some(w) = parse_leading_f64(val).filter(|&w| w > 10.0) {
                            cur.power_limit_w = Some(w);
                        }
                    } else if key == "Default Power Limit" {
                        if let Some(w) = parse_leading_f64(val).filter(|&w| w > 10.0) {
                            cur.default_power_limit_w = Some(w);
                        }
                    }
                }
            }
        } else if current.is_some() && indent <= 4 {
            section = trimmed.to_owned();
        }
    }
    flush(&mut current, &mut gpus);
    sort_gpus_discrete_first(&mut gpus);
    (gpus, cuda_version)
}

fn apple_unified_vram_gb(ram_total_gb: f64) -> f64 {
    let vram = if ram_total_gb >= 32.0 {
        (ram_total_gb * 0.75).min((ram_total_gb - 6.0).max(20.0))
    } else {
        (ram_total_gb * 0.67).min((ram_total_gb - 2.0).max(4.0))
    };
    (vram * 10.0).round() / 10.0
}

fn format_gpu_list(gpus: &[DetectedGpu]) -> String {
    if gpus.is_empty() {
        return String::new();
    }
    if gpus.len() == 1 {
        return gpus[0].name.clone();
    }
    let all_same = gpus.iter().all(|g| g.name == gpus[0].name);
    if all_same {
        format!("{}× {}", gpus.len(), gpus[0].name)
    } else {
        gpus.iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinuxGpuVendor {
    Nvidia,
    Amd,
    Intel,
}

#[cfg(target_os = "linux")]
fn build_unexposed_gpu_hint(
    unexposed: &[DetectedGpu],
    vendor: Option<LinuxGpuVendor>,
    had_permission_denied: bool,
) -> String {
    let names = format_gpu_list(unexposed);
    match (vendor, had_permission_denied) {
        (Some(LinuxGpuVendor::Nvidia), true) => format!(
            "Host GPU detected ({names}) but permission was denied accessing /dev/nvidia* (EACCES); falling back to CPU. Check device permissions or run Docker with --gpus all to enable GPU acceleration."
        ),
        (Some(LinuxGpuVendor::Nvidia), false) => format!(
            "Host GPU detected ({names}) but not accessible in this container/environment (missing /dev/nvidia*); falling back to CPU. Run Docker with --gpus all to enable GPU acceleration."
        ),
        (Some(LinuxGpuVendor::Amd), true) => format!(
            "Host GPU detected ({names}) but permission was denied accessing /dev/kfd or /dev/dri (EACCES); falling back to CPU. Add your user to the 'render'/'video' groups or run Docker with --device=/dev/kfd --device=/dev/dri."
        ),
        (Some(LinuxGpuVendor::Amd), false) => format!(
            "Host GPU detected ({names}) but not accessible in this container/environment (missing /dev/kfd and /dev/dri); falling back to CPU. Run Docker with --device=/dev/kfd --device=/dev/dri to enable GPU acceleration."
        ),
        (Some(LinuxGpuVendor::Intel), true) => format!(
            "Host GPU detected ({names}) but permission was denied accessing /dev/dri (EACCES); falling back to CPU. Add your user to the 'render'/'video' groups or run Docker with --device=/dev/dri."
        ),
        (Some(LinuxGpuVendor::Intel), false) => format!(
            "Host GPU detected ({names}) but not accessible in this container/environment (missing /dev/dri); falling back to CPU. Run Docker with --device=/dev/dri to enable GPU acceleration."
        ),
        (None, _) => format!(
            "Host GPU detected ({names}) but not accessible in this container/environment; falling back to CPU."
        ),
    }
}

#[cfg(target_os = "windows")]
fn detect_gpus(
    cpu_model: &str,
    ram_total_gb: f64,
    win_hw: Option<&WindowsHwSnapshot>,
) -> (Vec<DetectedGpu>, Vec<DetectedGpu>, Option<String>, Option<String>) {
    detect_gpus_inner(cpu_model, ram_total_gb, win_hw)
}

#[cfg(not(target_os = "windows"))]
fn detect_gpus(
    cpu_model: &str,
    ram_total_gb: f64,
) -> (Vec<DetectedGpu>, Vec<DetectedGpu>, Option<String>, Option<String>) {
    detect_gpus_inner(cpu_model, ram_total_gb)
}

fn detect_gpus_inner(
    cpu_model: &str,
    ram_total_gb: f64,
    #[cfg(target_os = "windows")] win_hw: Option<&WindowsHwSnapshot>,
) -> (Vec<DetectedGpu>, Vec<DetectedGpu>, Option<String>, Option<String>) {
    // 1. Single `nvidia-smi -q` call extracts CUDA version, exact GPU names, VRAM, and power limits.
    if let Some(out) = run_cmd_stdout("nvidia-smi", &["-q"]) {
        let (gpus, cuda_ver) = parse_nvidia_smi_query(&out);
        if !gpus.is_empty() {
            return (gpus, Vec::new(), None, cuda_ver);
        }
        // Fallback CSV query only if `-q` ran cleanly yet reported no GPUs in standard section layout.
        if let Some(csv) = run_cmd_stdout(
            "nvidia-smi",
            &[
                "--query-gpu=name,memory.total,power.limit",
                "--format=csv,noheader,nounits",
            ],
        ) {
            let mut csv_gpus = Vec::new();
            for line in csv.lines() {
                let cols: Vec<&str> = line.split(',').map(str::trim).collect();
                if let Some(name) = cols.first().filter(|s| !s.is_empty()) {
                    let vram_gb = cols
                        .get(1)
                        .and_then(|s| s.parse::<f64>().ok())
                        .map(|mib| (mib / 1024.0).round())
                        .unwrap_or_else(|| lookup_gpu_specs(name).0);
                    let tdp_w = cols
                        .get(2)
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|&w| w > 10.0)
                        .unwrap_or_else(|| lookup_gpu_specs(name).1);
                    csv_gpus.push(DetectedGpu {
                        name: (*name).to_owned(),
                        vram_gb,
                        tdp_watts: tdp_w,
                        unified_memory: false,
                        detection_source: "nvidia-smi".to_owned(),
                    });
                }
            }
            if !csv_gpus.is_empty() {
                sort_gpus_discrete_first(&mut csv_gpus);
                return (csv_gpus, Vec::new(), None, cuda_ver);
            }
        }
    }

    // 2. Linux NVIDIA kernel procfs + DRM sysfs with per-device openability checks
    // and unexposed host GPU reporting (deduplicated by PCI slot name).
    #[cfg(target_os = "linux")]
    {
        let mut accessible = Vec::new();
        let mut unexposed = Vec::new();
        let mut seen_slots = BTreeSet::new();
        let mut unexposed_vendor = None::<LinuxGpuVendor>;
        let mut unexposed_eacces = false;

        let nv_dir = Path::new("/proc/driver/nvidia/gpus");
        if let Ok(entries) = fs::read_dir(nv_dir) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            let ctl_access = check_dev_access(Path::new("/dev/nvidiactl"));

            for (idx, dir) in dirs.into_iter().enumerate() {
                let info_path = dir.join("information");
                let Ok(text) = fs::read_to_string(&info_path) else {
                    continue;
                };
                let mut model_name = None::<String>;
                let mut minor = None::<u32>;
                let mut bus_loc = None::<String>;
                for line in text.lines() {
                    if let Some(rest) = line.strip_prefix("Model:") {
                        let s = rest.trim();
                        if !s.is_empty() {
                            model_name = Some(s.to_owned());
                        }
                    } else if let Some(rest) = line.strip_prefix("Device Minor:") {
                        minor = rest.trim().parse::<u32>().ok();
                    } else if let Some(rest) = line.strip_prefix("Bus Location:") {
                        let s = rest.trim();
                        if !s.is_empty() {
                            bus_loc = Some(s.to_owned());
                        }
                    }
                }
                let Some(name) = model_name else {
                    continue;
                };
                let slot = bus_loc
                    .or_else(|| {
                        dir.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                    })
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !slot.is_empty() {
                    seen_slots.insert(slot);
                }

                let dev_minor = minor.unwrap_or(idx as u32);
                let gpu_dev_path = PathBuf::from(format!("/dev/nvidia{dev_minor}"));
                let dev_access = check_dev_access(&gpu_dev_path);
                let (vram_gb, tdp_watts, _, _, _) = lookup_gpu_specs(&name);

                if ctl_access == DevAccess::Accessible && dev_access == DevAccess::Accessible {
                    accessible.push(DetectedGpu {
                        name,
                        vram_gb,
                        tdp_watts,
                        unified_memory: false,
                        detection_source: "/proc/driver/nvidia".to_owned(),
                    });
                } else {
                    if unexposed_vendor.is_none() {
                        unexposed_vendor = Some(LinuxGpuVendor::Nvidia);
                    }
                    if ctl_access == DevAccess::PermissionDenied
                        || dev_access == DevAccess::PermissionDenied
                    {
                        unexposed_eacces = true;
                    }
                    unexposed.push(DetectedGpu {
                        name,
                        vram_gb,
                        tdp_watts,
                        unified_memory: false,
                        detection_source: "/proc/driver/nvidia (unexposed host GPU)".to_owned(),
                    });
                }
            }
        }

        // 3. Linux DRM sysfs scan (AMD ROCm/amdgpu, Intel Arc xe/i915, NVIDIA fallback).
        let drm_dir = Path::new("/sys/class/drm");
        if let Ok(entries) = fs::read_dir(drm_dir) {
            let mut card_entries: Vec<(u32, String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().into_owned();
                if let Some(rest) = fname.strip_prefix("card") {
                    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                        let num = rest.parse::<u32>().unwrap_or(u32::MAX);
                        card_entries.push((num, fname, entry.path()));
                    }
                }
            }
            card_entries.sort_by_key(|(num, _, _)| *num);

            for (_, fname, card_path) in card_entries {
                let dev = card_path.join("device");
                let Ok(uevent) = fs::read_to_string(dev.join("uevent")) else {
                    continue;
                };
                let mut pci_id = String::new();
                let mut slot = String::new();
                let mut driver = String::new();
                for line in uevent.lines() {
                    if let Some(v) = line.strip_prefix("PCI_ID=") {
                        pci_id = v.trim().to_ascii_uppercase();
                    } else if let Some(v) = line.strip_prefix("PCI_SLOT_NAME=") {
                        slot = v.trim().to_ascii_lowercase();
                    } else if let Some(v) = line.strip_prefix("DRIVER=") {
                        driver = v.trim().to_ascii_lowercase();
                    }
                }
                if !slot.is_empty() && !seen_slots.insert(slot) {
                    continue;
                }
                if pci_id.is_empty() {
                    continue;
                }
                // Skip virtual / display-only framebuffer drivers.
                if matches!(
                    driver.as_str(),
                    "simpledrm"
                        | "vkms"
                        | "virtio-pci"
                        | "virtio_gpu"
                        | "qxl"
                        | "bochs-drm"
                        | "cirrus"
                        | "mgag200"
                        | "ast"
                        | "hyperv_drm"
                        | "vmwgfx"
                        | "udl"
                        | "evdi"
                ) {
                    continue;
                }

                let sys_vram_gb = fs::read_to_string(dev.join("mem_info_vram_total"))
                    .or_else(|_| fs::read_to_string(dev.join("lmem_total")))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|b| (b as f64 / (1024.0 * 1024.0 * 1024.0)).round());
                let prod_name = fs::read_to_string(dev.join("product_name"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());

                let vendor = if pci_id.starts_with("10DE:") {
                    LinuxGpuVendor::Nvidia
                } else if pci_id.starts_with("1002:") {
                    LinuxGpuVendor::Amd
                } else if pci_id.starts_with("8086:") {
                    LinuxGpuVendor::Intel
                } else {
                    continue;
                };

                let known_pci = lookup_pci_gpu(&pci_id);

                // For Intel, allow `xe` driver OR `i915` with VRAM >= 4 GB or known Arc PCI ID.
                if vendor == LinuxGpuVendor::Intel {
                    let is_arc_i915 = driver == "i915"
                        && (known_pci.is_some() || sys_vram_gb.unwrap_or(0.0) >= 4.0);
                    if driver != "xe" && !is_arc_i915 {
                        continue;
                    }
                }

                let (name, default_vram, tdp_w) = if let Some(p) = prod_name {
                    let (v, w, _, _, _) = lookup_gpu_specs(&p);
                    (p, v, w)
                } else if let Some((n, v, w)) = known_pci {
                    (n.to_owned(), v, w)
                } else if vendor == LinuxGpuVendor::Nvidia {
                    (format!("NVIDIA GPU ({pci_id})"), 12.0, 250.0)
                } else if vendor == LinuxGpuVendor::Amd {
                    (format!("AMD Radeon GPU ({pci_id})"), 16.0, 250.0)
                } else {
                    (format!("Intel Arc GPU ({pci_id})"), 12.0, 180.0)
                };

                let name_lower = name.to_ascii_lowercase();
                let is_strix_halo = pci_id == "1002:1586"
                    || name_lower.contains("strix halo")
                    || name_lower.contains("8060s")
                    || name_lower.contains("8050s")
                    || name_lower.contains("ai max");

                // Skip tiny display-only AMD iGPUs (< 2 GB VRAM) regardless of whether sysfs
                // exposed a product_name or PCI match, except Strix Halo unified-memory APUs.
                if vendor == LinuxGpuVendor::Amd
                    && !is_strix_halo
                    && sys_vram_gb.is_some_and(|v| v < 2.0)
                {
                    continue;
                }

                let vram_gb = if is_strix_halo {
                    sys_vram_gb
                        .filter(|&v| v >= 8.0)
                        .unwrap_or_else(|| (ram_total_gb * 0.75).round().max(16.0))
                } else {
                    sys_vram_gb.filter(|&v| v > 0.0).unwrap_or(default_vram)
                };

                // Per-card render node check in /sys/class/drm/<card>/device/drm/renderD*
                let render_node = fs::read_dir(dev.join("drm"))
                    .ok()
                    .and_then(|entries| {
                        entries
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .find(|n| n.starts_with("renderD"))
                    });
                let dri_dev_path = match &render_node {
                    Some(r) => Path::new("/dev/dri").join(r),
                    None => Path::new("/dev/dri").join(&fname),
                };
                let render_access = check_dev_access(&dri_dev_path);

                let (is_accessible, had_eacces) = match vendor {
                    LinuxGpuVendor::Nvidia => {
                        let ctl = check_dev_access(Path::new("/dev/nvidiactl"));
                        let ok =
                            ctl == DevAccess::Accessible || render_access == DevAccess::Accessible;
                        let eacces = ctl == DevAccess::PermissionDenied
                            || render_access == DevAccess::PermissionDenied;
                        (ok, eacces)
                    }
                    LinuxGpuVendor::Amd => {
                        let kfd = check_dev_access(Path::new("/dev/kfd"));
                        let ok =
                            kfd == DevAccess::Accessible || render_access == DevAccess::Accessible;
                        let eacces = kfd == DevAccess::PermissionDenied
                            || render_access == DevAccess::PermissionDenied;
                        (ok, eacces)
                    }
                    LinuxGpuVendor::Intel => (
                        render_access == DevAccess::Accessible,
                        render_access == DevAccess::PermissionDenied,
                    ),
                };

                if is_accessible {
                    accessible.push(DetectedGpu {
                        name,
                        vram_gb,
                        tdp_watts: tdp_w,
                        unified_memory: is_strix_halo,
                        detection_source: "/sys/class/drm".to_owned(),
                    });
                } else {
                    if unexposed_vendor.is_none() {
                        unexposed_vendor = Some(vendor);
                    }
                    if had_eacces {
                        unexposed_eacces = true;
                    }
                    unexposed.push(DetectedGpu {
                        name,
                        vram_gb,
                        tdp_watts: tdp_w,
                        unified_memory: is_strix_halo,
                        detection_source: "/sys/class/drm (unexposed host GPU)".to_owned(),
                    });
                }
            }
        }

        sort_gpus_discrete_first(&mut accessible);
        sort_gpus_discrete_first(&mut unexposed);
        if !accessible.is_empty() {
            return (accessible, unexposed, None, None);
        }
        if !unexposed.is_empty() {
            let hint = build_unexposed_gpu_hint(&unexposed, unexposed_vendor, unexposed_eacces);
            return (Vec::new(), unexposed, Some(hint), None);
        }
    }

    // 4. macOS GPU detection via system_profiler SPDisplaysDataType -json.
    #[cfg(target_os = "macos")]
    {
        if let Some(mac_gpus) = detect_macos_gpus(cpu_model, ram_total_gb) {
            if !mac_gpus.is_empty() {
                return (mac_gpus, Vec::new(), None, None);
            }
        }
    }

    // 5. Windows GPU fallback from the single combined PowerShell CIM + registry probe.
    #[cfg(target_os = "windows")]
    {
        if let Some(hw) = win_hw {
            if !hw.gpus.is_empty() {
                return (hw.gpus.clone(), Vec::new(), None, None);
            }
        }
    }

    // 6. Apple Silicon unified memory fallback (if system_profiler unavailable).
    let lower_cpu = cpu_model.to_ascii_lowercase();
    if lower_cpu.contains("apple m") {
        let usable_vram = apple_unified_vram_gb(ram_total_gb);
        let (_, tdp, _, _, _) = lookup_gpu_specs(cpu_model);
        return (
            vec![DetectedGpu {
                name: format!("{} Integrated Metal GPU", cpu_model.trim()),
                vram_gb: usable_vram,
                tdp_watts: tdp,
                unified_memory: true,
                detection_source: "Apple Silicon unified memory".to_owned(),
            }],
            Vec::new(),
            None,
            None,
        );
    }

    (Vec::new(), Vec::new(), None, None)
}

#[cfg(target_os = "macos")]
fn detect_macos_gpus(cpu_model: &str, ram_total_gb: f64) -> Option<Vec<DetectedGpu>> {
    let raw = run_cmd_stdout("system_profiler", &["SPDisplaysDataType", "-json"])?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let displays = val["SPDisplaysDataType"].as_array()?;
    let mut gpus = Vec::new();
    let mut added_apple_unified = false;

    for item in displays {
        let Some(model) = item["sppci_model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let lower = model.to_ascii_lowercase();
        if lower.contains("apple") || cpu_model.to_ascii_lowercase().contains("apple m") {
            if added_apple_unified {
                continue;
            }
            added_apple_unified = true;
            let gpu_label = if lower.contains("apple m") {
                format!("{model} Metal GPU")
            } else {
                format!("{} Integrated Metal GPU", cpu_model.trim())
            };
            let (_, tdp, _, _, _) = lookup_gpu_specs(&gpu_label);
            gpus.push(DetectedGpu {
                name: gpu_label,
                vram_gb: apple_unified_vram_gb(ram_total_gb),
                tdp_watts: tdp,
                unified_memory: true,
                detection_source: "system_profiler".to_owned(),
            });
        } else {
            let parsed_vram = item["spdisplays_vram"]
                .as_str()
                .or_else(|| item["_spdisplays_vram"].as_str())
                .or_else(|| item["spdisplays_vram_shared"].as_str())
                .and_then(parse_human_vram_gb);
            let (spec_vram, spec_tdp, _, _, _) = lookup_gpu_specs(model);
            let vram = parsed_vram.unwrap_or(spec_vram);
            if vram < 3.5 {
                continue;
            }
            gpus.push(DetectedGpu {
                name: model.to_owned(),
                vram_gb: vram,
                tdp_watts: spec_tdp,
                unified_memory: false,
                detection_source: "system_profiler".to_owned(),
            });
        }
    }
    sort_gpus_discrete_first(&mut gpus);
    Some(gpus)
}

#[cfg(target_os = "macos")]
fn parse_human_vram_gb(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    let num = parts.first()?.parse::<f64>().ok()?;
    let unit = parts.get(1).copied().unwrap_or("GB").to_ascii_uppercase();
    if unit.starts_with("MB") {
        Some((num / 1024.0 * 10.0).round() / 10.0)
    } else if unit.starts_with("GB") {
        Some(num)
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
struct WindowsHwSnapshot {
    cpu_name: String,
    physical_cores: usize,
    logical_cores: usize,
    ram_total_gb: Option<f64>,
    ram_available_gb: Option<f64>,
    gpus: Vec<DetectedGpu>,
}

#[cfg(target_os = "windows")]
fn run_powershell_json(script: &str) -> Option<serde_json::Value> {
    let out = run_cmd_stdout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )?;
    if out.is_empty() {
        return None;
    }
    serde_json::from_str(&out).ok()
}

/// Single combined PowerShell hardware probe on Windows (CPU + OS RAM + GPU/CurrentControlSet registry),
/// handling both `REG_QWORD` and `REG_BINARY` `HardwareInformation.qwMemorySize`.
#[cfg(target_os = "windows")]
fn detect_windows_hardware() -> Option<WindowsHwSnapshot> {
    const SCRIPT: &str = r#"
$cpus = @(Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors);
$os = Get-CimInstance Win32_OperatingSystem | Select-Object TotalVisibleMemorySize,FreePhysicalMemory;
$reg = @{};
Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0*' -ErrorAction SilentlyContinue | ForEach-Object {
    if ($_.DriverDesc) {
        $v = $_.'HardwareInformation.qwMemorySize';
        if ($null -ne $v) {
            $bytes = [uint64]0;
            if ($v -is [byte[]]) {
                if ($v.Length -ge 8) { $bytes = [BitConverter]::ToUInt64($v, 0) }
                elseif ($v.Length -ge 4) { $bytes = [uint64][BitConverter]::ToUInt32($v, 0) }
            } else {
                try { $bytes = [uint64]$v } catch { $bytes = [uint64]0 }
            }
            if ($bytes -gt 0) {
                $reg[$_.DriverDesc.ToLowerInvariant()] = $bytes
            }
        }
    }
};
$gpus = @(Get-CimInstance Win32_VideoController | ForEach-Object {
    $k = if ($_.Name) { $_.Name.ToLowerInvariant() } else { '' };
    [PSCustomObject]@{
        Name = $_.Name
        AdapterRAM = [uint64]($_.AdapterRAM)
        QwMem = if ($reg.ContainsKey($k)) { $reg[$k] } else { [uint64]0 }
    }
});
[PSCustomObject]@{ Cpus = $cpus; Os = $os; Gpus = $gpus } | ConvertTo-Json -Depth 4 -Compress
"#;
    let val = run_powershell_json(SCRIPT)?;

    let cpu_items: Vec<&serde_json::Value> = match &val["Cpus"] {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        obj if obj.is_object() => vec![obj],
        _ => Vec::new(),
    };
    let cpu_name = cpu_items
        .first()
        .and_then(|v| v["Name"].as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let physical_cores: usize = cpu_items
        .iter()
        .filter_map(|v| v["NumberOfCores"].as_u64())
        .map(|n| n as usize)
        .sum();
    let logical_cores: usize = cpu_items
        .iter()
        .filter_map(|v| v["NumberOfLogicalProcessors"].as_u64())
        .map(|n| n as usize)
        .sum();

    let total_kb = val["Os"]["TotalVisibleMemorySize"].as_u64().filter(|&k| k > 0);
    let ram_total_gb = total_kb.map(|k| k as f64 / (1024.0 * 1024.0));
    let ram_available_gb = total_kb.map(|t| {
        let free_kb = val["Os"]["FreePhysicalMemory"].as_u64().unwrap_or(t / 2);
        free_kb as f64 / (1024.0 * 1024.0)
    });
    let effective_ram_gb = ram_total_gb.unwrap_or(16.0);

    let gpu_items: Vec<&serde_json::Value> = match &val["Gpus"] {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        obj if obj.is_object() => vec![obj],
        _ => Vec::new(),
    };
    let mut gpus = Vec::new();
    for item in gpu_items {
        let Some(name) = item["Name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.contains("microsoft basic")
            || lower.contains("virtual")
            || lower.contains("remote")
            || lower.contains("parsec")
            || lower.contains("citrix")
        {
            continue;
        }
        let is_strix_halo = lower.contains("8060s")
            || lower.contains("8050s")
            || lower.contains("strix halo")
            || lower.contains("ai max");
        let qw_gb = item["QwMem"]
            .as_u64()
            .filter(|&b| b >= 1_073_741_824)
            .map(|b| (b as f64 / 1_073_741_824.0).round());
        let adapter_gb = item["AdapterRAM"]
            .as_u64()
            .filter(|&b| b >= 1_073_741_824 && b < 4_290_000_000)
            .map(|b| (b as f64 / 1_073_741_824.0).round());

        let spec = lookup_gpu_specs_opt(name);
        let vram_gb = if is_strix_halo {
            qw_gb
                .filter(|&v| v >= 8.0)
                .unwrap_or_else(|| (effective_ram_gb * 0.75).round().max(16.0))
        } else {
            qw_gb
                .or_else(|| spec.map(|s| s.0))
                .or(adapter_gb)
                .unwrap_or(0.0)
        };
        if vram_gb < 4.0 && spec.is_none() {
            continue;
        }
        let tdp_watts = spec.map(|s| s.1).unwrap_or(200.0);
        gpus.push(DetectedGpu {
            name: name.to_owned(),
            vram_gb,
            tdp_watts,
            unified_memory: is_strix_halo,
            detection_source: "Win32_VideoController".to_owned(),
        });
    }
    sort_gpus_discrete_first(&mut gpus);
    Some(WindowsHwSnapshot {
        cpu_name,
        physical_cores,
        logical_cores,
        ram_total_gb,
        ram_available_gb,
        gpus,
    })
}

/// Match `needle` inside lowercase `haystack` on ASCII alphanumeric word boundaries
/// so short SKU tokens (`m4`, `a10`, `a40`, `t4`, `l4`) never match substrings like `sxm4` or `a4000`.
pub(super) fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + nb.len();
        let left_ok = idx == 0 || !hb[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == hb.len() || !hb[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

/// DNF table matching: any group matches; all tokens within a group must match on word boundaries.
/// Returns `Some((vram_gb, tdp_watts, est_8b_decode_tok_s, est_rig_usd, vram_bandwidth_gb_s))`.
fn lookup_gpu_specs_opt(name: &str) -> Option<(f64, f64, f64, f64, f64)> {
    let l = name.to_ascii_lowercase();
    #[allow(clippy::type_complexity)]
    const TABLE: &[(&[&[&str]], f64, f64, f64, f64, f64)] = &[
        // ---- NVIDIA Laptop GPUs (MUST precede desktop entries) ----
        (
            &[
                &["5090", "laptop"],
                &["5090", "mobile"],
                &["5090", "max-q"],
            ],
            24.0,
            175.0,
            118.0,
            3800.0,
            896.0,
        ),
        (
            &[
                &["5080", "laptop"],
                &["5080", "mobile"],
                &["5080", "max-q"],
            ],
            16.0,
            175.0,
            108.0,
            3000.0,
            896.0,
        ),
        (
            &[
                &["4090", "laptop"],
                &["4090", "mobile"],
                &["4090", "max-q"],
            ],
            16.0,
            175.0,
            82.0,
            3200.0,
            576.0,
        ),
        (
            &[
                &["4080", "laptop"],
                &["4080", "mobile"],
                &["4080", "max-q"],
            ],
            12.0,
            175.0,
            64.0,
            2400.0,
            432.0,
        ),
        (
            &[
                &["4070", "laptop"],
                &["4070", "mobile"],
                &["4070", "max-q"],
                &["4060", "laptop"],
                &["4060", "mobile"],
                &["4060", "max-q"],
            ],
            8.0,
            115.0,
            39.0,
            1500.0,
            256.0,
        ),
        (
            &[
                &["3080", "laptop"],
                &["3080", "mobile"],
                &["3080", "max-q"],
            ],
            16.0,
            150.0,
            60.0,
            1800.0,
            448.0,
        ),
        (
            &[
                &["3070", "laptop"],
                &["3070", "mobile"],
                &["3070", "max-q"],
            ],
            8.0,
            140.0,
            58.0,
            1500.0,
            448.0,
        ),
        (
            &[
                &["3060", "laptop"],
                &["3060", "mobile"],
                &["3060", "max-q"],
                &["4050", "laptop"],
                &["3050", "laptop"],
            ],
            6.0,
            115.0,
            44.0,
            1100.0,
            336.0,
        ),
        // ---- NVIDIA Datacenter & Workstation ----
        (&[&["b200"]], 192.0, 1000.0, 250.0, 35000.0, 8000.0),
        (&[&["h200"]], 141.0, 700.0, 200.0, 32000.0, 4800.0),
        (&[&["h100"]], 80.0, 700.0, 172.0, 28000.0, 3350.0),
        (
            &[&["a100", "80gb"], &["a100", "80g"], &["a100", "80"]],
            80.0,
            400.0,
            140.0,
            14000.0,
            2039.0,
        ),
        (&[&["a100"]], 40.0, 400.0, 118.0, 9000.0, 1555.0),
        (
            &[&["rtx pro 6000"], &["colab g4"], &["pro 6000", "blackwell"]],
            96.0,
            300.0,
            130.0,
            8500.0,
            1792.0,
        ),
        (
            &[&["rtx 6000 ada"], &["6000 ada"]],
            48.0,
            300.0,
            126.0,
            6800.0,
            960.0,
        ),
        (&[&["l40s"]], 48.0, 350.0, 120.0, 8500.0, 864.0),
        (&[&["l40"]], 48.0, 300.0, 115.0, 7800.0, 864.0),
        (&[&["a6000"]], 48.0, 300.0, 105.0, 4500.0, 768.0),
        (&[&["a40"]], 48.0, 300.0, 96.0, 4800.0, 696.0),
        (
            &[&["a10g"], &["nvidia a10"], &["tesla a10"], &["a10"]],
            24.0,
            150.0,
            84.0,
            2500.0,
            600.0,
        ),
        (&[&["nvidia l4"], &["tesla l4"], &["l4"]], 24.0, 72.0, 46.0, 2200.0, 300.0),
        (&[&["tesla t4"], &["nvidia t4"], &["t4"]], 16.0, 70.0, 39.0, 900.0, 300.0),
        // ---- NVIDIA Consumer Desktop ----
        (&[&["5090"]], 32.0, 575.0, 215.0, 2900.0, 1792.0),
        (&[&["5080"]], 16.0, 360.0, 130.0, 1400.0, 960.0),
        (&[&["5070 ti"]], 16.0, 300.0, 122.0, 1000.0, 896.0),
        (&[&["5070"]], 12.0, 250.0, 96.0, 750.0, 672.0),
        (&[&["5060 ti"]], 16.0, 180.0, 66.0, 550.0, 448.0),
        (&[&["5060"]], 8.0, 145.0, 64.0, 400.0, 448.0),
        (&[&["4090"]], 24.0, 450.0, 132.0, 2200.0, 1008.0),
        (&[&["4080 super"]], 16.0, 320.0, 105.0, 1300.0, 736.0),
        (&[&["4080"]], 16.0, 320.0, 102.0, 1400.0, 717.0),
        (&[&["4070 ti super"]], 16.0, 285.0, 96.0, 1050.0, 672.0),
        (&[&["4070 ti"]], 12.0, 285.0, 82.0, 900.0, 504.0),
        (&[&["4070 super"]], 12.0, 220.0, 76.0, 800.0, 504.0),
        (&[&["4070"]], 12.0, 200.0, 72.0, 700.0, 504.0),
        (&[&["4060 ti"]], 16.0, 165.0, 46.0, 550.0, 288.0),
        (&[&["4060"]], 8.0, 115.0, 43.0, 400.0, 272.0),
        (&[&["3090 ti"]], 24.0, 450.0, 124.0, 1500.0, 1008.0),
        (&[&["3090"]], 24.0, 350.0, 115.0, 1100.0, 936.0),
        (&[&["3080 ti"]], 12.0, 350.0, 112.0, 950.0, 912.0),
        (&[&["3080"]], 10.0, 320.0, 102.0, 750.0, 760.0),
        (&[&["3070 ti"]], 8.0, 290.0, 84.0, 600.0, 608.0),
        (&[&["3070"]], 8.0, 220.0, 66.0, 500.0, 448.0),
        (&[&["3060 ti"]], 8.0, 200.0, 63.0, 450.0, 448.0),
        (&[&["3060"]], 12.0, 170.0, 54.0, 400.0, 360.0),
        (&[&["3050"], &["gtx 1660"]], 8.0, 130.0, 32.0, 300.0, 224.0),
        (&[&["2080 ti"]], 11.0, 250.0, 75.0, 500.0, 616.0),
        (&[&["2080"]], 8.0, 225.0, 60.0, 400.0, 496.0),
        (&[&["2070"]], 8.0, 185.0, 55.0, 350.0, 448.0),
        (&[&["2060"]], 6.0, 160.0, 48.0, 280.0, 336.0),
        // ---- AMD Radeon / Instinct / Strix Halo ----
        (&[&["mi300x"]], 192.0, 750.0, 195.0, 18000.0, 5300.0),
        (&[&["7900 xtx"]], 24.0, 355.0, 122.0, 1100.0, 960.0),
        (&[&["7900 xt"]], 20.0, 315.0, 102.0, 900.0, 800.0),
        (&[&["9070 xt"]], 16.0, 304.0, 84.0, 800.0, 640.0),
        (&[&["9070"]], 16.0, 220.0, 80.0, 700.0, 640.0),
        (&[&["7900 gre"]], 16.0, 260.0, 78.0, 700.0, 576.0),
        (&[&["7800 xt"]], 16.0, 263.0, 80.0, 650.0, 624.0),
        (&[&["7700 xt"]], 12.0, 245.0, 58.0, 550.0, 432.0),
        (&[&["7600 xt"]], 16.0, 190.0, 38.0, 420.0, 288.0),
        (&[&["7600"]], 8.0, 165.0, 38.0, 350.0, 288.0),
        (
            &[&["6950 xt"], &["6900 xt"], &["6800 xt"], &["rx 6800"]],
            16.0,
            300.0,
            78.0,
            600.0,
            512.0,
        ),
        (
            &[&["6750 xt"], &["6700 xt"], &["rx 6700"]],
            12.0,
            230.0,
            56.0,
            420.0,
            384.0,
        ),
        (
            &[&["6650 xt"], &["6600 xt"], &["rx 6600"]],
            8.0,
            160.0,
            34.0,
            300.0,
            256.0,
        ),
        (
            &[
                &["strix halo"],
                &["8060s"],
                &["8050s"],
                &["ai max+ 395"],
                &["ai max 395"],
                &["ai max+ 390"],
                &["ai max 390"],
            ],
            64.0,
            120.0,
            42.0,
            2200.0,
            256.0,
        ),
        // ---- Intel Arc Discrete ----
        (&[&["b580"]], 12.0, 190.0, 44.0, 350.0, 456.0),
        (&[&["b570"]], 10.0, 150.0, 36.0, 300.0, 380.0),
        (&[&["a770"]], 16.0, 225.0, 36.0, 400.0, 560.0),
        (&[&["a750"]], 8.0, 225.0, 35.0, 320.0, 512.0),
        // ---- Google Cloud TPUs (Colab) ----
        (
            &[&["tpu v6e"], &["v6e1"], &["trillium"]],
            31.25,
            200.0,
            140.0,
            0.0,
            1600.0,
        ),
        (&[&["tpu v5e"], &["v5e1"]], 16.0, 150.0, 95.0, 0.0, 819.0),
        // ---- Apple Silicon (gated on "apple") ----
        (&[&["apple", "m3 ultra"]], 96.0, 140.0, 112.0, 5000.0, 800.0),
        (
            &[
                &["apple", "m2 ultra"],
                &["apple", "m1 ultra"],
                &["apple", "ultra"],
            ],
            96.0,
            135.0,
            98.0,
            4500.0,
            800.0,
        ),
        (&[&["apple", "m4 max"]], 48.0, 85.0, 82.0, 3800.0, 546.0),
        (
            &[
                &["apple", "m3 max"],
                &["apple", "m2 max"],
                &["apple", "m1 max"],
                &["apple", "max"],
            ],
            48.0,
            85.0,
            64.0,
            3400.0,
            400.0,
        ),
        (&[&["apple", "m4 pro"]], 24.0, 55.0, 42.0, 2400.0, 273.0),
        (
            &[&["apple", "m2 pro"], &["apple", "m1 pro"]],
            24.0,
            55.0,
            32.0,
            2000.0,
            200.0,
        ),
        (
            &[&["apple", "m3 pro"], &["apple", "pro"]],
            18.0,
            50.0,
            24.0,
            2100.0,
            150.0,
        ),
        (&[&["apple", "m4"]], 16.0, 32.0, 19.5, 1500.0, 120.0),
        (
            &[&["apple", "m3"], &["apple", "m2"]],
            16.0,
            30.0,
            16.5,
            1300.0,
            100.0,
        ),
        (&[&["apple", "m1"]], 16.0, 28.0, 11.5, 1100.0, 68.0),
    ];

    for &(groups, vram, tdp, tok_s, rig_usd, bw) in TABLE {
        if groups
            .iter()
            .any(|group| !group.is_empty() && group.iter().all(|tok| contains_word(&l, tok)))
        {
            return Some((vram, tdp, tok_s, rig_usd, bw));
        }
    }
    if l.contains("apple m") {
        return Some((16.0, 28.0, 11.5, 1100.0, 68.0));
    }
    None
}

/// Returns `(vram_gb, tdp_watts, est_8b_decode_tok_s, est_rig_usd, vram_bandwidth_gb_s)` for common GPUs.
fn lookup_gpu_specs(name: &str) -> (f64, f64, f64, f64, f64) {
    lookup_gpu_specs_opt(name).unwrap_or((12.0, 220.0, 45.0, 1400.0, 400.0))
}

fn estimate_total_gpu_bandwidth_gb_s(gpus: &[DetectedGpu]) -> f64 {
    if gpus.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for (i, g) in gpus.iter().enumerate() {
        let (_, _, _, _, bw) = lookup_gpu_specs(&g.name);
        total += if i == 0 { bw } else { bw * 0.85 };
    }
    total
}

fn estimate_cpu_bandwidth_gb_s(cpu_model: &str, physical_cores: usize, ram_total_gb: f64) -> f64 {
    let l = cpu_model.to_ascii_lowercase();
    if l.contains("epyc") {
        if l.contains(" 9") || l.contains("9654") || l.contains("9554") || l.contains("9354") {
            360.0
        } else {
            180.0
        }
    } else if l.contains("threadripper") {
        if (l.contains("79") || l.contains("99")) && l.contains("wx") {
            280.0
        } else if l.contains("79") || l.contains("99") {
            160.0
        } else if (l.contains("39") || l.contains("59")) && l.contains("wx") {
            140.0
        } else {
            68.0
        }
    } else if l.contains("xeon") {
        if physical_cores >= 24 {
            150.0
        } else {
            110.0
        }
    } else if l.contains("apple m") {
        if l.contains("ultra") {
            800.0
        } else if l.contains("m4 max") {
            546.0
        } else if l.contains("max") {
            400.0
        } else if l.contains("m4 pro") {
            273.0
        } else if l.contains("m3 pro") {
            150.0
        } else if l.contains("pro") {
            200.0
        } else if l.contains("m4") {
            120.0
        } else if l.contains("m2") || l.contains("m3") {
            100.0
        } else {
            68.0
        }
    } else if l.contains("snapdragon") || l.contains("oryon") || l.contains("x1e") || l.contains("x1p") {
        135.0
    } else if l.contains("neoverse") || l.contains("graviton") || l.contains("ampere") || l.contains("altra") {
        220.0
    } else if l.contains("ryzen 9") || l.contains("i9") || l.contains("ultra 9") {
        75.0
    } else if physical_cores >= 8 || ram_total_gb >= 32.0 {
        50.0
    } else {
        38.0
    }
}

#[cfg(target_os = "linux")]
fn lookup_pci_gpu(pci_id: &str) -> Option<(&'static str, f64, f64)> {
    match pci_id {
        // NVIDIA RTX 50 series
        "10DE:2B85" => Some(("NVIDIA GeForce RTX 5090", 32.0, 575.0)),
        "10DE:2C02" => Some(("NVIDIA GeForce RTX 5080", 16.0, 360.0)),
        "10DE:2C05" => Some(("NVIDIA GeForce RTX 5070 Ti", 16.0, 300.0)),
        "10DE:2F04" => Some(("NVIDIA GeForce RTX 5070", 12.0, 250.0)),
        // NVIDIA RTX 40 series Desktop & Laptop
        "10DE:2684" => Some(("NVIDIA GeForce RTX 4090", 24.0, 450.0)),
        "10DE:2704" => Some(("NVIDIA GeForce RTX 4080", 16.0, 320.0)),
        "10DE:2702" => Some(("NVIDIA GeForce RTX 4080 Super", 16.0, 320.0)),
        "10DE:2705" => Some(("NVIDIA GeForce RTX 4070 Ti Super", 16.0, 285.0)),
        "10DE:2782" => Some(("NVIDIA GeForce RTX 4070 Ti", 12.0, 285.0)),
        "10DE:2783" => Some(("NVIDIA GeForce RTX 4070 Super", 12.0, 220.0)),
        "10DE:2786" => Some(("NVIDIA GeForce RTX 4070", 12.0, 200.0)),
        "10DE:2803" | "10DE:2805" => Some(("NVIDIA GeForce RTX 4060 Ti", 8.0, 165.0)),
        "10DE:2882" => Some(("NVIDIA GeForce RTX 4060", 8.0, 115.0)),
        "10DE:2757" => Some(("NVIDIA GeForce RTX 4090 Laptop GPU", 16.0, 175.0)),
        "10DE:27E0" => Some(("NVIDIA GeForce RTX 4080 Laptop GPU", 12.0, 175.0)),
        "10DE:2860" => Some(("NVIDIA GeForce RTX 4070 Laptop GPU", 8.0, 115.0)),
        "10DE:28E0" => Some(("NVIDIA GeForce RTX 4060 Laptop GPU", 8.0, 115.0)),
        // NVIDIA RTX 30 series
        "10DE:2203" => Some(("NVIDIA GeForce RTX 3090 Ti", 24.0, 450.0)),
        "10DE:2204" => Some(("NVIDIA GeForce RTX 3090", 24.0, 350.0)),
        "10DE:2208" => Some(("NVIDIA GeForce RTX 3080 Ti", 12.0, 350.0)),
        "10DE:2206" | "10DE:2216" => Some(("NVIDIA GeForce RTX 3080", 10.0, 320.0)),
        "10DE:2482" => Some(("NVIDIA GeForce RTX 3070 Ti", 8.0, 290.0)),
        "10DE:2484" | "10DE:2488" => Some(("NVIDIA GeForce RTX 3070", 8.0, 220.0)),
        "10DE:2486" | "10DE:2489" => Some(("NVIDIA GeForce RTX 3060 Ti", 8.0, 200.0)),
        "10DE:2503" | "10DE:2504" => Some(("NVIDIA GeForce RTX 3060", 12.0, 170.0)),
        // NVIDIA Datacenter & Workstation
        "10DE:2901" | "10DE:2941" => Some(("NVIDIA B200", 192.0, 1000.0)),
        "10DE:2335" => Some(("NVIDIA H200", 141.0, 700.0)),
        "10DE:2330" | "10DE:2331" | "10DE:2324" => Some(("NVIDIA H100 80GB", 80.0, 700.0)),
        "10DE:20B2" | "10DE:20B5" => Some(("NVIDIA A100 80GB", 80.0, 400.0)),
        "10DE:20B0" | "10DE:20F1" => Some(("NVIDIA A100 40GB", 40.0, 400.0)),
        "10DE:26B1" => Some(("NVIDIA RTX 6000 Ada", 48.0, 300.0)),
        "10DE:26B9" => Some(("NVIDIA L40S 48GB", 48.0, 350.0)),
        "10DE:26B5" => Some(("NVIDIA L40 48GB", 48.0, 300.0)),
        "10DE:2230" => Some(("NVIDIA RTX A6000", 48.0, 300.0)),
        "10DE:2235" => Some(("NVIDIA A40", 48.0, 300.0)),
        "10DE:2236" | "10DE:2237" => Some(("NVIDIA A10", 24.0, 150.0)),
        "10DE:27B8" => Some(("NVIDIA L4", 24.0, 72.0)),
        "10DE:1EB8" => Some(("NVIDIA Tesla T4", 16.0, 70.0)),
        // AMD Radeon / Instinct / Strix Halo
        "1002:74A1" => Some(("AMD Instinct MI300X", 192.0, 750.0)),
        "1002:744C" => Some(("AMD Radeon RX 7900 XTX", 24.0, 355.0)),
        "1002:7550" => Some(("AMD Radeon RX 9070 XT", 16.0, 304.0)),
        "1002:747E" => Some(("AMD Radeon RX 7800 XT", 16.0, 263.0)),
        "1002:7480" => Some(("AMD Radeon RX 7600", 8.0, 165.0)),
        "1002:73BF" => Some(("AMD Radeon RX 6900 XT", 16.0, 300.0)),
        "1002:73DF" => Some(("AMD Radeon RX 6700 XT", 12.0, 230.0)),
        "1002:1586" => Some(("AMD Radeon 8060S Strix Halo", 64.0, 120.0)),
        // Intel Arc
        "8086:E20B" => Some(("Intel Arc B580", 12.0, 190.0)),
        "8086:E20C" => Some(("Intel Arc B570", 10.0, 150.0)),
        "8086:56A0" => Some(("Intel Arc A770", 16.0, 225.0)),
        "8086:56A1" => Some(("Intel Arc A750", 8.0, 225.0)),
        _ => None,
    }
}

fn synthesize_llm_capability(
    gpus: &[DetectedGpu],
    total_vram_gb: f64,
    ram_total_gb: f64,
    physical_cores: usize,
) -> (f64, f64, String, String) {
    if gpus.is_empty() {
        let tok_s = ((physical_cores as f64) * 1.0).clamp(5.0, 24.0).round();
        let tier = "CPU-Only Inference".to_owned();
        let note = if ram_total_gb >= 64.0 {
            format!("CPU-only ({ram_total_gb:.0} GB RAM) · Fits 4B–30B-A3B MoE Q4 in RAM (~{tok_s:.0} out/s via llama.cpp)")
        } else if ram_total_gb >= 24.0 {
            format!("CPU-only ({ram_total_gb:.0} GB RAM) · Fits 3B–14B dense or 30B-A3B MoE Q4 in RAM (~{tok_s:.0} out/s via llama.cpp)")
        } else {
            format!("CPU-only ({ram_total_gb:.0} GB RAM) · Fits 1.5B–8B Q4 models (~{tok_s:.0} out/s)")
        };
        return (tok_s, 1200.0, tier, note);
    }

    let (_, _, base_tok, _, _) = lookup_gpu_specs(&gpus[0].name);
    let extra = gpus.len().saturating_sub(1) as f64;
    let total_tok_s = base_tok * 0.95_f64.powf(extra);
    let mut total_rig_usd = 0.0_f64;
    for (i, g) in gpus.iter().enumerate() {
        let (_, _, _, base_usd, _) = lookup_gpu_specs(&g.name);
        total_rig_usd += if i == 0 { base_usd } else { base_usd * 0.72 };
    }

    let (tier, note) = if total_vram_gb >= 80.0 {
        (
            "Datacenter / Heavy Local".to_owned(),
            format!(
                "{total_vram_gb:.0} GB VRAM · Fits 70B Q4/Q8 or 30B-A3B MoE 100% in GPU memory (~{total_tok_s:.0} out/s on 8B)"
            ),
        )
    } else if total_vram_gb >= 44.0 {
        (
            "Workstation Pro Local".to_owned(),
            format!(
                "{total_vram_gb:.0} GB VRAM · Fits 70B Q4 or 32B Q8 fully in GPU memory (~{total_tok_s:.0} out/s on 8B)"
            ),
        )
    } else if total_vram_gb >= 22.0 {
        (
            "Enthusiast 24GB+ GPU".to_owned(),
            format!(
                "{total_vram_gb:.0} GB VRAM · Fits 14B–30B MoE Q4 100% in VRAM (~{total_tok_s:.0} out/s on 8B)"
            ),
        )
    } else if total_vram_gb >= 14.0 {
        (
            "Mid-High 16GB GPU".to_owned(),
            format!(
                "{total_vram_gb:.0} GB VRAM · Fits 8B–20B MoE Q4 fully in VRAM (~{total_tok_s:.0} out/s on 8B)"
            ),
        )
    } else {
        (
            "Entry Local GPU".to_owned(),
            format!(
                "{total_vram_gb:.0} GB VRAM · Fits 3B–9B Q4 models in VRAM (~{total_tok_s:.0} out/s on 8B)"
            ),
        )
    };

    (total_tok_s.round(), total_rig_usd.round(), tier, note)
}

fn estimate_cpu_watts(cpu_model: &str, logical_cores: usize) -> f64 {
    let l = cpu_model.to_ascii_lowercase();
    if l.contains("threadripper") || l.contains("epyc") || l.contains("xeon") {
        180.0
    } else if l.contains("ryzen 9") || l.contains("i9") || l.contains("ultra 9") {
        125.0
    } else if l.contains("apple m") {
        35.0
    } else {
        ((logical_cores as f64) * 5.0).clamp(35.0, 140.0)
    }
}

fn short_gpu_name(s: &str) -> String {
    s.replace("NVIDIA GeForce ", "")
        .replace("NVIDIA ", "")
        .replace("AMD Radeon ", "RX ")
        .trim()
        .to_owned()
}

fn short_cpu_name(s: &str) -> String {
    s.replace(" Processor", "")
        .replace(" 16-Core", "")
        .replace(" 32-Core", "")
        .trim()
        .to_owned()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_first_u64(s: &str) -> u64 {
    s.split_whitespace()
        .find_map(|w| w.parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn strip_sensitive_env_vars(cmd: &mut Command) {
    for (k, v) in std::env::vars_os() {
        let key = k.to_string_lossy();
        if crate::secret_hygiene::is_secret_env_key(&key)
            || crate::secret_hygiene::env_value_contains_secret(&key, &v.to_string_lossy())
        {
            cmd.env_remove(&k);
        }
    }
    cmd.env_remove("LLAMA_API_KEY")
        .env_remove("LLAMA_ARG_API_KEY_FILE");
}

pub(crate) fn run_cmd_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    strip_sensitive_env_vars(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::configure_no_window(cmd);
    crate::platform::configure_process_group(cmd);
    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    let _stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        let _ = stdout_tx.send(buf);
    });
    let _stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        let _ = stderr_tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    crate::platform::kill_process_tree(&mut child);
                    let reap_deadline = Instant::now() + Duration::from_millis(250);
                    while matches!(child.try_wait(), Ok(None)) && Instant::now() < reap_deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // Do not join reader threads after killing a stuck process: a grandchild
                    // holding stdio open would otherwise hang this caller indefinitely.
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                crate::platform::kill_process_tree(&mut child);
                let reap_deadline = Instant::now() + Duration::from_millis(250);
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < reap_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return None;
            }
        }
    };
    let status = status?;
    let drain_deadline = Instant::now() + Duration::from_millis(500);
    let stdout = stdout_rx
        .recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    let stderr = stderr_rx
        .recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    Some(Output {
        status,
        stdout,
        stderr,
    })
}

fn run_cmd_stdout(bin: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    let out = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5))?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(target_os = "linux")]
fn sample_linux_cpu_percent(prev_cpu: &mut Option<(u64, u64)>) -> Option<f32> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let first = stat.lines().next()?;
    let rest = first.strip_prefix("cpu ")?;
    let vals: Vec<u64> = rest
        .split_whitespace()
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let total: u64 = vals.iter().copied().sum();
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let pct = prev_cpu.and_then(|(prev_total, prev_idle)| {
        let dt = total.saturating_sub(prev_total);
        if dt == 0 {
            return None;
        }
        let di = idle.saturating_sub(prev_idle);
        let busy = dt.saturating_sub(di);
        Some(((busy as f64 / dt as f64) * 100.0).clamp(0.0, 100.0) as f32)
    });
    *prev_cpu = Some((total, idle));
    pct
}

#[cfg(target_os = "linux")]
fn read_hwmon_temp_and_power(hwmon_dir: &Path) -> (Option<f32>, Option<f32>) {
    let mut temp = None::<f32>;
    let mut power = None::<f32>;
    if let Ok(entries) = fs::read_dir(hwmon_dir) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if temp.is_none() {
                if let Ok(raw) = fs::read_to_string(p.join("temp1_input")) {
                    if let Ok(mc) = raw.trim().parse::<f32>() {
                        let c = mc / 1000.0;
                        if (-20.0..=150.0).contains(&c) {
                            temp = Some(c);
                        }
                    }
                }
            }
            if power.is_none() {
                let raw = fs::read_to_string(p.join("power1_average"))
                    .or_else(|_| fs::read_to_string(p.join("power1_input")))
                    .ok();
                if let Some(raw) = raw {
                    if let Ok(uw) = raw.trim().parse::<f32>() {
                        let w = uw / 1_000_000.0;
                        if (0.0..=2000.0).contains(&w) {
                            power = Some(w);
                        }
                    }
                }
            }
        }
    }
    (temp, power)
}

#[cfg(target_os = "linux")]
struct DrmHwmonSample {
    gpu_percent: Option<f32>,
    vram_used_gb: Option<f32>,
    vram_total_gb: Option<f32>,
    temp_celsius: Option<f32>,
    power_watts: Option<f32>,
}

#[cfg(target_os = "linux")]
fn sample_linux_drm_hwmon() -> DrmHwmonSample {
    let mut gpu_percent = None::<f32>;
    let mut vram_used_gb = None::<f32>;
    let mut vram_total_gb = None::<f32>;
    let mut temp_celsius = None::<f32>;
    let mut power_watts = None::<f32>;

    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        let mut cards: Vec<(u32, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = fname.strip_prefix("card") {
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(num) = rest.parse::<u32>() {
                        cards.push((num, entry.path().join("device")));
                    }
                }
            }
        }
        cards.sort_by_key(|(n, _)| *n);
        const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;
        let mut best_vram_total = 0u64;
        for (_, dev) in cards {
            let card_vram_total = fs::read_to_string(dev.join("mem_info_vram_total"))
                .or_else(|_| fs::read_to_string(dev.join("lmem_total")))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let card_busy = fs::read_to_string(dev.join("gpu_busy_percent"))
                .ok()
                .and_then(|s| s.trim().parse::<f32>().ok())
                .filter(|v| (0.0..=100.0).contains(v));
            let card_vram_used = fs::read_to_string(dev.join("mem_info_vram_used"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            if card_vram_total > best_vram_total || (best_vram_total == 0 && card_busy.is_some()) {
                best_vram_total = card_vram_total;
                if card_busy.is_some() {
                    gpu_percent = card_busy;
                }
                if card_vram_total > 0 {
                    vram_total_gb = Some((card_vram_total as f64 / GIB_F64) as f32);
                }
                if let Some(used) = card_vram_used {
                    vram_used_gb = Some((used as f64 / GIB_F64) as f32);
                }
                let (t, p) = read_hwmon_temp_and_power(&dev.join("hwmon"));
                if t.is_some() {
                    temp_celsius = t;
                }
                if p.is_some() {
                    power_watts = p;
                }
            }
        }
    }

    if temp_celsius.is_none() || power_watts.is_none() {
        if let Ok(entries) = fs::read_dir("/sys/class/hwmon") {
            let mut hwmons: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            hwmons.sort();
            for hwmon in hwmons {
                let name = fs::read_to_string(hwmon.join("name"))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let is_relevant = matches!(
                    name.as_str(),
                    "amdgpu" | "nouveau" | "xe" | "i915" | "k10temp" | "coretemp" | "zenpower"
                );
                if !is_relevant {
                    continue;
                }
                if temp_celsius.is_none() {
                    if let Ok(raw) = fs::read_to_string(hwmon.join("temp1_input")) {
                        if let Ok(mc) = raw.trim().parse::<f32>() {
                            let c = mc / 1000.0;
                            if (-20.0..=150.0).contains(&c) {
                                temp_celsius = Some(c);
                            }
                        }
                    }
                }
                if power_watts.is_none() {
                    let raw = fs::read_to_string(hwmon.join("power1_average"))
                        .or_else(|_| fs::read_to_string(hwmon.join("power1_input")))
                        .ok();
                    if let Some(raw) = raw {
                        if let Ok(uw) = raw.trim().parse::<f32>() {
                            let w = uw / 1_000_000.0;
                            if (0.0..=2000.0).contains(&w) {
                                power_watts = Some(w);
                            }
                        }
                    }
                }
                if temp_celsius.is_some() && power_watts.is_some() {
                    break;
                }
            }
        }
    }

    DrmHwmonSample {
        gpu_percent,
        vram_used_gb,
        vram_total_gb,
        temp_celsius,
        power_watts,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Default)]
struct NvidiaVitals {
    gpu_percent: Option<f32>,
    vram_used_gb: Option<f32>,
    vram_total_gb: Option<f32>,
    temp_celsius: Option<f32>,
    power_watts: Option<f32>,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn parse_nvidia_smi_vitals_csv(text: &str) -> Option<NvidiaVitals> {
    let parse_f32 = |s: &str| -> Option<f32> {
        let t = s.trim();
        if t.is_empty() {
            return None;
        }
        t.parse::<f32>().ok().filter(|v| v.is_finite())
    };

    let mut util_sum = 0.0_f32;
    let mut util_count = 0_u32;
    let mut vram_used_mib = 0.0_f64;
    let mut has_vram_used = false;
    let mut vram_total_mib = 0.0_f64;
    let mut has_vram_total = false;
    let mut max_temp = None::<f32>;
    let mut power_sum = 0.0_f32;
    let mut has_power = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').collect();
        if cols.len() < 3 {
            continue;
        }
        if let Some(u) = parse_f32(cols[0]).filter(|v| (0.0..=100.0).contains(v)) {
            util_sum += u;
            util_count += 1;
        }
        if let Some(used) = parse_f32(cols[1]).filter(|v| *v >= 0.0) {
            vram_used_mib += f64::from(used);
            has_vram_used = true;
        }
        if let Some(total) = parse_f32(cols[2]).filter(|v| *v > 0.0) {
            vram_total_mib += f64::from(total);
            has_vram_total = true;
        }
        if let Some(t) = cols
            .get(3)
            .and_then(|s| parse_f32(s))
            .filter(|v| (-20.0..=150.0).contains(v))
        {
            max_temp = Some(max_temp.map_or(t, |prev| prev.max(t)));
        }
        if let Some(w) = cols
            .get(4)
            .and_then(|s| parse_f32(s))
            .filter(|v| (0.0..=2000.0).contains(v))
        {
            power_sum += w;
            has_power = true;
        }
    }

    let vitals = NvidiaVitals {
        gpu_percent: (util_count > 0).then(|| (util_sum / util_count as f32).clamp(0.0, 100.0)),
        vram_used_gb: has_vram_used.then_some((vram_used_mib / 1024.0) as f32),
        vram_total_gb: has_vram_total.then_some((vram_total_mib / 1024.0) as f32),
        temp_celsius: max_temp,
        power_watts: has_power.then_some(power_sum),
    };
    if vitals.gpu_percent.is_none()
        && vitals.vram_used_gb.is_none()
        && vitals.vram_total_gb.is_none()
        && vitals.temp_celsius.is_none()
        && vitals.power_watts.is_none()
    {
        return None;
    }
    Some(vitals)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn sample_nvidia_smi_vitals() -> Option<NvidiaVitals> {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
        "--format=csv,noheader,nounits",
    ]);
    let out = run_cmd_with_timeout(&mut cmd, Duration::from_millis(800))?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_nvidia_smi_vitals_csv(&text)
}

#[cfg(target_os = "windows")]
fn sample_windows_ram_gb_ffi() -> Option<(f64, f64)> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 || status.ull_total_phys == 0 {
        return None;
    }
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    Some((
        status.ull_total_phys as f64 / GIB,
        status.ull_avail_phys as f64 / GIB,
    ))
}

#[cfg(target_os = "windows")]
fn sample_windows_cpu_percent(prev_cpu: &mut Option<(u64, u64)>) -> Option<f32> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }
    impl FileTime {
        fn as_u64(&self) -> u64 {
            ((self.dw_high_date_time as u64) << 32) | (self.dw_low_date_time as u64)
        }
    }
    extern "system" {
        fn GetSystemTimes(
            lp_idle_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
    }
    let mut idle = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let idle_u = idle.as_u64();
    // On Windows, kernel time includes idle time.
    let total_u = kernel.as_u64().saturating_add(user.as_u64());
    let pct = prev_cpu.and_then(|(prev_total, prev_idle)| {
        let dt = total_u.saturating_sub(prev_total);
        if dt == 0 {
            return None;
        }
        let di = idle_u.saturating_sub(prev_idle);
        let busy = dt.saturating_sub(di);
        Some(((busy as f64 / dt as f64) * 100.0).clamp(0.0, 100.0) as f32)
    });
    *prev_cpu = Some((total_u, idle_u));
    pct
}

#[cfg(target_os = "macos")]
fn sample_macos_cpu_percent(hw: Option<&LocalHardwareProfile>) -> Option<f32> {
    let mut cmd = Command::new("ps");
    cmd.args(["-A", "-o", "%cpu"]);
    let out = run_cmd_with_timeout(&mut cmd, Duration::from_secs(2))?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let sum: f64 = text
        .lines()
        .skip(1)
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .sum();
    let logical = hw
        .map(|h| h.logical_cores)
        .filter(|&c| c > 0)
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .unwrap_or(1) as f64;
    Some(((sum / logical).clamp(0.0, 100.0)) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_word_respects_boundaries() {
        assert!(contains_word("nvidia rtx 4090 gpu", "4090"));
        assert!(!contains_word("nvidia rtx 40900 gpu", "4090"));
    }

    #[cfg(unix)]
    #[test]
    fn run_cmd_with_timeout_does_not_hang_after_kill() {
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        // Spawn a background sleep inheriting stdio so killing only the parent
        // would hang an unbounded thread join.
        cmd.args(["-c", "(sleep 5) & sleep 5"]);
        let out = run_cmd_with_timeout(&mut cmd, Duration::from_millis(80));
        assert!(out.is_none(), "stuck probe should time out and return None");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "post-kill cleanup must return promptly without thread-join hang"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_cmd_with_timeout_succeeds_and_strips_llama_api_key() {
        let mut cmd = Command::new("sh");
        cmd.env("LLAMA_API_KEY", "should-be-stripped");
        cmd.args(["-c", "printf '%s' \"$LLAMA_API_KEY\""]);
        let out = run_cmd_with_timeout(&mut cmd, Duration::from_secs(2))
            .expect("probe command succeeds");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }
}

