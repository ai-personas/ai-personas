//! Google Colab hardware accelerator definitions (GPU, Cloud TPU, CPU),
//! serving engine resolution, authentication/bridge descriptors, synthetic
//! hardware profiles, and Colab-aware model ranking.
use crate::local_llm::{
    benchmarks::cached_community_benchmarks,
    catalog::{
        curated_catalog, load_cached_dynamic_gguf, load_cached_dynamic_safetensors,
        rank_models_for_hardware, HfSafetensorsSpec,
    },
    AcceleratorKind, DetectedGpu, LocalHardwareProfile, LocalModelSpec, RankedLocalModel,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

/// Supported Google Colab accelerator tiers exposed via the official `colab` CLI.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ColabAccelerator {
    #[default]
    T4,
    L4,
    G4,
    A100,
    H100,
    TpuV5e1,
    TpuV6e1,
    Cpu,
}

impl ColabAccelerator {
    pub const ALL: [Self; 8] = [
        Self::T4,
        Self::L4,
        Self::G4,
        Self::A100,
        Self::H100,
        Self::TpuV5e1,
        Self::TpuV6e1,
        Self::Cpu,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "t4" | "tesla_t4" | "nvidia_t4" => Some(Self::T4),
            "l4" | "nvidia_l4" => Some(Self::L4),
            "g4" | "rtx_pro_6000" | "rtx_6000_pro" => Some(Self::G4),
            "a100" | "nvidia_a100" | "a100_40" | "a100_40gb" | "a100_80" | "a100_80gb" => {
                Some(Self::A100)
            }
            "h100" | "nvidia_h100" | "h100_80" | "h100_80gb" => Some(Self::H100),
            "v5e1" | "v5e_1" | "tpu_v5e1" | "tpu_v5e_1" | "v5e" | "tpu_v5e" => {
                Some(Self::TpuV5e1)
            }
            "v6e1" | "v6e_1" | "tpu_v6e1" | "tpu_v6e_1" | "v6e" | "tpu_v6e" => {
                Some(Self::TpuV6e1)
            }
            "cpu" | "none" | "default" => Some(Self::Cpu),
            _ => None,
        }
    }

    pub fn cli_flag_pair(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::T4 => Some(("--gpu", "T4")),
            Self::L4 => Some(("--gpu", "L4")),
            Self::G4 => Some(("--gpu", "G4")),
            Self::A100 => Some(("--gpu", "A100")),
            Self::H100 => Some(("--gpu", "H100")),
            Self::TpuV5e1 => Some(("--tpu", "v5e1")),
            Self::TpuV6e1 => Some(("--tpu", "v6e1")),
            Self::Cpu => None,
        }
    }

    pub fn colab_name(self) -> &'static str {
        match self {
            Self::T4 => "T4",
            Self::L4 => "L4",
            Self::G4 => "G4",
            Self::A100 => "A100",
            Self::H100 => "H100",
            Self::TpuV5e1 => "V5E1",
            Self::TpuV6e1 => "V6E1",
            Self::Cpu => "CPU",
        }
    }

    pub fn variant_str(self) -> &'static str {
        match self {
            Self::T4 | Self::L4 | Self::G4 | Self::A100 | Self::H100 => "GPU",
            Self::TpuV5e1 | Self::TpuV6e1 => "TPU",
            Self::Cpu => "DEFAULT",
        }
    }

    pub fn is_gpu(self) -> bool {
        matches!(self, Self::T4 | Self::L4 | Self::G4 | Self::A100 | Self::H100)
    }

    pub fn is_tpu(self) -> bool {
        matches!(self, Self::TpuV5e1 | Self::TpuV6e1)
    }

    pub fn is_cpu(self) -> bool {
        matches!(self, Self::Cpu)
    }

    pub fn supports_high_mem(self) -> bool {
        matches!(self, Self::Cpu | Self::T4 | Self::A100)
    }

    /// Whether this Colab accelerator tier supports native FP8 weights in vLLM / SGLang /
    /// vLLM-TPU / SGLang-JAX (excludes NVIDIA T4 Turing `sm_75`, NVIDIA A100 Ampere `sm_80`
    /// which lacks native FP8 Tensor Cores, Cloud TPU v5e-1 which lacks native FP8 MXU and
    /// OOMs 16 GB HBM when blockwise FP8 is widened to BF16, and CPU).
    pub fn supports_fp8(self) -> bool {
        matches!(self, Self::L4 | Self::G4 | Self::H100 | Self::TpuV6e1)
    }

    /// Whether this Colab accelerator tier supports native NVFP4 weights (Blackwell `sm_100`/`sm_120`, i.e. G4).
    pub fn supports_nvfp4(self) -> bool {
        matches!(self, Self::G4)
    }

    /// Whether this Colab accelerator tier supports MXFP4 weights in vLLM / SGLang
    /// (Ampere/Ada/Hopper/Blackwell GPUs; excludes T4 Turing, Cloud TPUs, and CPU).
    pub fn supports_mxfp4(self) -> bool {
        matches!(self, Self::L4 | Self::G4 | Self::A100 | Self::H100)
    }

    /// Whether this Colab tier is a high-end GPU/TPU accelerator (above entry T4 / CPU).
    pub fn is_high_end(self) -> bool {
        matches!(
            self,
            Self::L4 | Self::G4 | Self::A100 | Self::H100 | Self::TpuV5e1 | Self::TpuV6e1
        )
    }

    /// Ordered model-aware fallback `(accelerator, high_mem)` tiers when the
    /// requested accelerator times out on Google Colab's assign endpoint or
    /// lacks capacity.
    ///
    /// When `allow_low_tier_fallback` is `false`, high-end GPU/TPU launches stay
    /// within peer high-end accelerators and never silently downgrade to T4 or CPU.
    pub fn fallback_candidates_for_model_with_policy(
        self,
        high_mem: bool,
        is_gguf: bool,
        allow_low_tier_fallback: bool,
    ) -> Vec<(Self, bool)> {
        let hm = high_mem && self.supports_high_mem();
        let mut candidates = match (self, hm) {
            (Self::H100, _) => {
                let mut v = vec![
                    (Self::G4, false),
                    (Self::A100, true),
                    (Self::A100, false),
                    (Self::L4, false),
                    (Self::TpuV6e1, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::G4, _) => {
                let mut v = vec![
                    (Self::H100, false),
                    (Self::A100, true),
                    (Self::A100, false),
                    (Self::L4, false),
                    (Self::TpuV6e1, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::A100, true) => {
                let mut v = vec![
                    (Self::H100, false),
                    (Self::G4, false),
                    (Self::A100, false),
                    (Self::L4, false),
                    (Self::TpuV6e1, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::A100, false) => {
                let mut v = vec![
                    (Self::A100, true),
                    (Self::G4, false),
                    (Self::H100, false),
                    (Self::L4, false),
                    (Self::TpuV6e1, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::L4, _) => {
                let mut v = vec![
                    (Self::A100, false),
                    (Self::G4, false),
                    (Self::TpuV6e1, false),
                    (Self::A100, true),
                    (Self::H100, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([
                        (Self::T4, true),
                        (Self::T4, false),
                        (Self::Cpu, true),
                        (Self::Cpu, false),
                    ]);
                }
                v
            }
            (Self::TpuV6e1, _) if is_gguf => {
                let mut v = vec![
                    (Self::L4, false),
                    (Self::A100, false),
                    (Self::G4, false),
                    (Self::A100, true),
                    (Self::H100, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::TpuV6e1, _) => {
                let mut v = vec![
                    (Self::TpuV5e1, false),
                    (Self::L4, false),
                    (Self::A100, false),
                    (Self::G4, false),
                    (Self::A100, true),
                    (Self::H100, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::TpuV5e1, _) if is_gguf => {
                let mut v = vec![
                    (Self::L4, false),
                    (Self::A100, false),
                    (Self::A100, true),
                    (Self::H100, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::TpuV5e1, _) => {
                let mut v = vec![
                    (Self::TpuV6e1, false),
                    (Self::L4, false),
                    (Self::A100, false),
                    (Self::A100, true),
                    (Self::H100, false),
                ];
                if allow_low_tier_fallback {
                    v.extend([(Self::T4, true), (Self::T4, false), (Self::Cpu, true)]);
                }
                v
            }
            (Self::T4, true) => vec![
                (Self::T4, false),
                (Self::L4, false),
                (Self::Cpu, true),
                (Self::Cpu, false),
            ],
            (Self::T4, false) => vec![
                (Self::L4, false),
                (Self::Cpu, true),
                (Self::Cpu, false),
            ],
            (Self::Cpu, true) => vec![(Self::Cpu, false)],
            (Self::Cpu, false) => Vec::new(),
        };
        if is_gguf {
            candidates.retain(|(accel, _)| !accel.is_tpu());
        }
        candidates
    }

    pub fn display_label(self, high_mem: bool) -> &'static str {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, false) => "NVIDIA T4 GPU (16 GB VRAM · 12.7 GB RAM)",
            (Self::T4, true) => "NVIDIA T4 GPU (16 GB VRAM · High-RAM 51 GB)",
            (Self::L4, _) => "NVIDIA L4 GPU (24 GB VRAM · 53 GB RAM)",
            (Self::G4, _) => "NVIDIA RTX PRO 6000 G4 GPU (96 GB VRAM · 96 GB RAM)",
            (Self::A100, false) => "NVIDIA A100 GPU (40 GB HBM2 · 83.5 GB RAM)",
            (Self::A100, true) => "NVIDIA A100 GPU (80 GB HBM2e · High-RAM 167 GB)",
            (Self::H100, _) => "NVIDIA H100 GPU (80 GB HBM3 · 167 GB RAM)",
            (Self::TpuV5e1, _) => "Google Cloud TPU v5e-1 (16 GB HBM · 48 GB RAM)",
            (Self::TpuV6e1, _) => "Google Cloud TPU v6e-1 Trillium (31.25 GB HBM · 172 GB RAM)",
            (Self::Cpu, false) => "Colab CPU Standard (12.7 GB RAM · 2 vCPU)",
            (Self::Cpu, true) => "Colab CPU High-RAM (51 GB RAM · 8 vCPU)",
        }
    }

    pub fn short_label(self, high_mem: bool) -> &'static str {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, false) => "T4 16GB",
            (Self::T4, true) => "T4 16GB (High-RAM)",
            (Self::L4, _) => "L4 24GB",
            (Self::G4, _) => "G4 96GB",
            (Self::A100, false) => "A100 40GB",
            (Self::A100, true) => "A100 80GB",
            (Self::H100, _) => "H100 80GB",
            (Self::TpuV5e1, _) => "TPU v5e-1 (16GB)",
            (Self::TpuV6e1, _) => "TPU v6e-1 (31GB)",
            (Self::Cpu, false) => "CPU 13GB",
            (Self::Cpu, true) => "CPU 51GB High-RAM",
        }
    }

    pub fn accelerator_memory_gb(self, high_mem: bool) -> f64 {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, _) => 16.0,
            (Self::L4, _) => 24.0,
            (Self::G4, _) => 96.0,
            (Self::A100, false) => 40.0,
            (Self::A100, true) => 80.0,
            (Self::H100, _) => 80.0,
            (Self::TpuV5e1, _) => 16.0,
            (Self::TpuV6e1, _) => 31.25,
            (Self::Cpu, _) => 0.0,
        }
    }

    /// Post-ECC usable accelerator memory in GiB available to inference engines.
    pub fn usable_accelerator_memory_gb(self, high_mem: bool) -> f64 {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, _) => 15.0,
            (Self::L4, _) => 22.5,
            (Self::A100, false) => 39.5,
            (Self::A100, true) => 79.2,
            (Self::H100, _) => 79.2,
            (Self::G4, _) => 95.5,
            (Self::TpuV5e1, _) => 16.0,
            (Self::TpuV6e1, _) => 31.25,
            (Self::Cpu, _) => 0.0,
        }
    }

    pub fn system_ram_gb(self, high_mem: bool) -> f64 {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, false) => 12.7,
            (Self::T4, true) => 51.0,
            (Self::L4, _) => 53.0,
            (Self::G4, _) => 96.0,
            (Self::A100, false) => 83.5,
            (Self::A100, true) => 167.0,
            (Self::H100, _) => 167.0,
            (Self::TpuV5e1, _) => 48.0,
            (Self::TpuV6e1, _) => 172.0,
            (Self::Cpu, false) => 12.7,
            (Self::Cpu, true) => 51.0,
        }
    }

    /// Reference Compute Unit (CU/hr) consumption rate on Google Colab Pro / Pay-As-You-Go.
    /// Live runtime burn rates come from `colab usage` whenever available.
    pub fn ref_cu_per_hour(self, high_mem: bool) -> f64 {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, false) => 1.96,
            (Self::T4, true) => 2.51,
            (Self::L4, _) => 4.82,
            (Self::G4, _) => 7.00,
            (Self::A100, false) => 11.77,
            (Self::A100, true) => 13.08,
            (Self::H100, _) => 15.50,
            (Self::TpuV5e1, _) => 2.15,
            (Self::TpuV6e1, _) => 4.50,
            (Self::Cpu, false) => 0.07,
            (Self::Cpu, true) => 0.11,
        }
    }

    pub fn capability_tier(self, high_mem: bool) -> &'static str {
        let hm = high_mem && self.supports_high_mem();
        match (self, hm) {
            (Self::T4, false) => "Colab Mid-Tier 16GB GPU",
            (Self::T4, true) => "Colab 16GB GPU + High-RAM",
            (Self::L4, _) => "Colab Enthusiast 24GB GPU",
            (Self::G4, _) => "Colab Flagship 96GB Blackwell GPU",
            (Self::A100, false) => "Colab Datacenter 40GB GPU",
            (Self::A100, true) => "Colab Datacenter 80GB GPU",
            (Self::H100, _) => "Colab Flagship 80GB H100 GPU",
            (Self::TpuV5e1, _) => "Colab Cloud TPU v5e-1 (16GB HBM)",
            (Self::TpuV6e1, _) => "Colab Cloud TPU v6e-1 Trillium (31GB HBM)",
            (Self::Cpu, false) => "Colab Standard CPU",
            (Self::Cpu, true) => "Colab High-RAM CPU",
        }
    }

    /// Construct a synthetic `LocalHardwareProfile` accurately representing the
    /// remote Google Colab VM's accelerator, VRAM/HBM bandwidth, host RAM, and vCPUs
    /// so the local benchmark & ranking engine produces realistic tok/s and fit estimates.
    pub fn synthetic_hardware_profile(self, high_mem: bool) -> LocalHardwareProfile {
        let hm = high_mem && self.supports_high_mem();
        let ram_total_gb = self.system_ram_gb(hm);
        let ram_available_gb = ((ram_total_gb * 0.86) * 10.0).round() / 10.0;
        let total_vram_gb = self.usable_accelerator_memory_gb(hm);

        let (
            cpu_model,
            physical_cores,
            logical_cores,
            has_avx512,
            cpu_bandwidth_gb_s,
            gpus,
            accelerator,
            gpu_bandwidth_gb_s,
            runnable_models_note,
        ) = match (self, hm) {
            (Self::T4, false) => (
                "Intel (Google Colab 2-vCPU VM)",
                1usize,
                2usize,
                false,
                45.0,
                vec![DetectedGpu {
                    name: "NVIDIA Tesla T4".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 70.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                300.0,
                "16 GB VRAM (300 GB/s) · Fits 4B–14B Q4 or GPT-OSS 20B MoE 100% in VRAM via llama-server or vLLM.",
            ),
            (Self::T4, true) => (
                "Intel Xeon (Google Colab High-RAM VM)",
                4usize,
                8usize,
                false,
                85.0,
                vec![DetectedGpu {
                    name: "NVIDIA Tesla T4".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 70.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                300.0,
                "16 GB VRAM + 51 GB High-RAM · Fits 4B–14B Q4 100% in VRAM; hybrid offload up to 30B-A3B MoE.",
            ),
            (Self::L4, _) => (
                "Intel Xeon (Google Colab L4 VM)",
                6usize,
                12usize,
                true,
                130.0,
                vec![DetectedGpu {
                    name: "NVIDIA L4".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 72.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                300.0,
                "24 GB VRAM (300 GB/s) · Fits 14B–27B dense or 30B-A3B MoE Q4 100% in VRAM via llama-server or vLLM.",
            ),
            (Self::G4, _) => (
                "Intel Xeon (Google Colab G4 VM)",
                6usize,
                12usize,
                true,
                130.0,
                vec![DetectedGpu {
                    name: "NVIDIA RTX PRO 6000 Blackwell (Colab G4)".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 300.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.8".into()),
                },
                1792.0,
                "96 GB GDDR7 VRAM (1792 GB/s) · Fits 70B Q4/Q8 or 35B-A3B MoE with 64K+ context at workstation/datacenter speed.",
            ),
            (Self::A100, false) => (
                "Intel Xeon (Google Colab A100 VM)",
                6usize,
                12usize,
                true,
                130.0,
                vec![DetectedGpu {
                    name: "NVIDIA A100 40GB".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 400.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                1555.0,
                "40 GB HBM2 VRAM (1555 GB/s) · Fits 32B dense or 35B-A3B MoE 100% in HBM at high throughput.",
            ),
            (Self::A100, true) => (
                "Intel Xeon (Google Colab A100 High-RAM VM)",
                6usize,
                12usize,
                true,
                130.0,
                vec![DetectedGpu {
                    name: "NVIDIA A100 80GB".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 400.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                2039.0,
                "80 GB HBM2e VRAM (2039 GB/s) · Fits 70B Q4 or 32B Q8 100% in HBM with generous multi-slot KV cache.",
            ),
            (Self::H100, _) => (
                "Intel Xeon (Google Colab H100 VM)",
                13usize,
                26usize,
                true,
                180.0,
                vec![DetectedGpu {
                    name: "NVIDIA H100 80GB".into(),
                    vram_gb: total_vram_gb,
                    tdp_watts: 700.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Cuda {
                    cuda_version: Some("12.4".into()),
                },
                3350.0,
                "80 GB HBM3 VRAM (3350 GB/s) · Fastest Colab tier; fits 70B Q4/FP8 or 32B dense with ultra-fast prefill.",
            ),
            (Self::TpuV5e1, _) => (
                "Intel Xeon (Google Cloud TPU v5e-1 Host)",
                12usize,
                24usize,
                true,
                160.0,
                vec![DetectedGpu {
                    name: "Google Cloud TPU v5e-1 (v5e1)".into(),
                    vram_gb: 16.0,
                    tdp_watts: 150.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Tpu,
                819.0,
                "16 GB TPU HBM (819 GB/s) + 48 GB host RAM (24 vCPU) · Serves 4B BF16 open-weights via vLLM-TPU / SGLang-JAX or GGUF host-CPU fallback.",
            ),
            (Self::TpuV6e1, _) => (
                "Intel Xeon (Google Cloud TPU v6e-1 Host)",
                22usize,
                44usize,
                true,
                220.0,
                vec![DetectedGpu {
                    name: "Google Cloud TPU v6e-1 Trillium (v6e1)".into(),
                    vram_gb: 31.25,
                    tdp_watts: 200.0,
                    unified_memory: false,
                    detection_source: "colab_synthetic".into(),
                }],
                AcceleratorKind::Tpu,
                1600.0,
                "31.25 GB TPU HBM (1600 GB/s) + 172 GB host RAM (44 vCPU) · Serves 4B–14B BF16/FP8 open-weights via vLLM-TPU / SGLang-JAX or GGUF host-CPU fallback.",
            ),
            (Self::Cpu, false) => (
                "Intel (Google Colab 2-vCPU VM)",
                1usize,
                2usize,
                false,
                45.0,
                Vec::new(),
                AcceleratorKind::Cpu,
                0.0,
                "12.7 GB RAM (2 vCPU) · Fits 1.5B–8B Q4 GGUF models on CPU via llama-server.",
            ),
            (Self::Cpu, true) => (
                "Intel Xeon (Google Colab High-RAM CPU VM)",
                4usize,
                8usize,
                false,
                85.0,
                Vec::new(),
                AcceleratorKind::Cpu,
                0.0,
                "51 GB High-RAM (8 vCPU) · Fits 4B–14B dense or 30B-A3B MoE Q4 GGUF models in RAM via llama-server.",
            ),
        };

        LocalHardwareProfile {
            cpu_model: cpu_model.to_owned(),
            physical_cores,
            logical_cores,
            has_avx2: true,
            has_avx512,
            has_neon: false,
            ram_total_gb,
            ram_available_gb,
            gpus,
            unexposed_host_gpus: Vec::new(),
            gpu_access_hint: None,
            total_vram_gb,
            accelerator,
            gpu_bandwidth_gb_s,
            cpu_bandwidth_gb_s,
            estimated_load_watts: 0.0,
            electricity_usd_per_kwh: 0.0,
            estimated_hourly_power_usd: 0.0,
            recommended_rig_label: self.display_label(hm).to_owned(),
            runnable_models_note: runnable_models_note.to_owned(),
            capability_tier: self.capability_tier(hm).to_owned(),
        }
    }
}

impl fmt::Display for ColabAccelerator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_label(false))
    }
}

/// Remote inference serving backend bootstrapped inside the Google Colab VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColabServingEngine {
    #[default]
    Auto,
    LlamaServer,
    Vllm,
    Sglang,
    VllmTpu,
    SglangJax,
    Ollama,
}

impl ColabServingEngine {
    pub const ALL: [Self; 7] = [
        Self::Auto,
        Self::LlamaServer,
        Self::Vllm,
        Self::Sglang,
        Self::VllmTpu,
        Self::SglangJax,
        Self::Ollama,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "auto" => Some(Self::Auto),
            "llama_server" | "llamaserver" | "llama" | "llama.cpp" | "llama_cpp" => {
                Some(Self::LlamaServer)
            }
            "vllm" => Some(Self::Vllm),
            "sglang" | "sgl" => Some(Self::Sglang),
            "vllm_tpu" | "vllmtpu" | "tpu_vllm" | "tpu" => Some(Self::VllmTpu),
            "sglang_jax" | "sglangjax" | "sgl_jax" => Some(Self::SglangJax),
            "ollama" => Some(Self::Ollama),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LlamaServer => "llama_server",
            Self::Vllm => "vllm",
            Self::Sglang => "sglang",
            Self::VllmTpu => "vllm_tpu",
            Self::SglangJax => "sglang_jax",
            Self::Ollama => "ollama",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Recommended)",
            Self::LlamaServer => "llama-server (GGUF / CUDA+CPU)",
            Self::Vllm => "vLLM (NVIDIA GPU)",
            Self::Sglang => "SGLang (NVIDIA GPU · RadixAttention)",
            Self::VllmTpu => "vLLM-TPU (Cloud TPU XLA)",
            Self::SglangJax => "SGLang-JAX (Cloud TPU · RadixAttention)",
            Self::Ollama => "Ollama",
        }
    }

    pub fn supports_accelerator(self, accelerator: ColabAccelerator) -> bool {
        match self {
            Self::Auto => true,
            Self::LlamaServer => true,
            Self::Vllm | Self::Sglang => accelerator.is_gpu(),
            Self::VllmTpu | Self::SglangJax => accelerator.is_tpu(),
            Self::Ollama => true,
        }
    }

    pub fn is_vllm_or_sglang(self) -> bool {
        matches!(
            self,
            Self::Vllm | Self::Sglang | Self::VllmTpu | Self::SglangJax
        )
    }

    pub fn is_tpu_native(self) -> bool {
        matches!(self, Self::VllmTpu | Self::SglangJax)
    }

    /// Whether `self` on `accelerator` defaults to a curated safetensors preset
    /// (`vLLM` / `SGLang` / `vLLM-TPU` / `SGLang-JAX`) rather than a GGUF (`llama-server`).
    ///
    /// - `T4 + Auto` -> `false` (`llama-server` + 4-slot `Qwen3.5-9B-GGUF:Q4_K_M`)
    /// - `L4 / A100 / H100 / G4 + Auto` -> `true` (`vLLM`, 8–16 slots)
    /// - `TPU v5e-1 / TPU v6e-1 + Auto` -> `true` (`vLLM-TPU`, 4–8 slots)
    pub fn auto_prefers_safetensors_preset(self, accelerator: ColabAccelerator) -> bool {
        if self.is_vllm_or_sglang() {
            return self.supports_accelerator(accelerator);
        }
        self == Self::Auto
            && (accelerator.is_tpu()
                || (accelerator.is_gpu() && accelerator != ColabAccelerator::T4))
    }

    /// Resolve an engine selection into a concrete non-`Auto` serving engine that
    /// matches the chosen Colab accelerator and model format.
    pub fn resolve(
        self,
        accelerator: ColabAccelerator,
        has_gguf_file: bool,
        model_id: &str,
    ) -> Self {
        let is_ollama_tag = if has_gguf_file {
            has_explicit_ollama_prefix(model_id)
        } else {
            looks_like_ollama_tag(model_id)
        };
        let is_gguf = has_gguf_file || looks_like_gguf_selector(model_id);

        match self {
            Self::Auto => {
                if is_ollama_tag {
                    Self::Ollama
                } else if accelerator.is_tpu() {
                    if is_gguf {
                        Self::LlamaServer
                    } else {
                        Self::VllmTpu
                    }
                } else if accelerator.is_cpu() || is_gguf {
                    Self::LlamaServer
                } else if accelerator == ColabAccelerator::T4 {
                    let trimmed = model_id.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
                        Self::LlamaServer
                    } else {
                        Self::Vllm
                    }
                } else {
                    Self::Vllm
                }
            }
            concrete if concrete.supports_accelerator(accelerator) => concrete,
            Self::Vllm if accelerator.is_tpu() => {
                if is_ollama_tag {
                    Self::Ollama
                } else if is_gguf {
                    Self::LlamaServer
                } else {
                    Self::VllmTpu
                }
            }
            Self::Sglang if accelerator.is_tpu() => {
                if is_ollama_tag {
                    Self::Ollama
                } else if is_gguf {
                    Self::LlamaServer
                } else {
                    Self::SglangJax
                }
            }
            Self::VllmTpu if accelerator.is_gpu() => {
                if is_ollama_tag {
                    Self::Ollama
                } else if is_gguf {
                    Self::LlamaServer
                } else {
                    Self::Vllm
                }
            }
            Self::SglangJax if accelerator.is_gpu() => {
                if is_ollama_tag {
                    Self::Ollama
                } else if is_gguf {
                    Self::LlamaServer
                } else {
                    Self::Sglang
                }
            }
            _ => {
                if is_ollama_tag {
                    Self::Ollama
                } else {
                    Self::LlamaServer
                }
            }
        }
    }
}

impl fmt::Display for ColabServingEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Official authentication mode passed to the `colab` CLI (`--auth`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColabAuthMode {
    #[default]
    #[serde(rename = "oauth2")]
    OAuth2,
    Adc,
}

impl ColabAuthMode {
    pub fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "oauth2" | "oauth" | "colab" | "default" => Some(Self::OAuth2),
            "adc" | "gcloud" | "application_default" => Some(Self::Adc),
            _ => None,
        }
    }

    pub fn cli_value(self) -> &'static str {
        match self {
            Self::OAuth2 => "oauth2",
            Self::Adc => "adc",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OAuth2 => "Google OAuth2 (colab login)",
            Self::Adc => "Google Cloud ADC (gcloud)",
        }
    }
}

impl fmt::Display for ColabAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.cli_value())
    }
}

/// Local-to-Colab loopback transport bridge strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColabBridgeKind {
    SshTunnel,
    KernelProxy,
}

impl ColabBridgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SshTunnel => "ssh_tunnel",
            Self::KernelProxy => "kernel_proxy",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SshTunnel => "SSH Port-Forward Tunnel",
            Self::KernelProxy => "Jupyter Kernel HTTP Proxy",
        }
    }
}

impl fmt::Display for ColabBridgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Curated or dynamically discovered Hugging Face preset model suited for native
/// `vLLM` / `SGLang` / `vLLM-TPU` / `SGLang-JAX` serving on Colab.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabPresetModel {
    pub model_id: String,
    pub display_name: String,
    pub hf_repo: String,
    pub hf_file: Option<String>,
    pub quant: String,
    pub size_gb: f64,
    pub params_b: f64,
    pub recommended_engine: ColabServingEngine,
    pub min_memory_gb: f64,
    pub supports_tpu: bool,
    pub supports_gpu: bool,
    pub notes: String,
    #[serde(default)]
    pub context_length: u32,
    #[serde(default)]
    pub active_params_b: f64,
    #[serde(default)]
    pub gated: bool,
    #[serde(default)]
    pub dynamic: bool,
}

/// Curated open-weights Hugging Face safetensors models optimized for Google Colab GPUs
/// (`vLLM` / `SGLang`) and Cloud TPUs (`vLLM-TPU` / `SGLang-JAX`), spanning 16 GB T4 /
/// TPU v5e-1 through 96 GB G4 / 80 GB H100.
pub fn curated_tpu_vllm_models() -> Vec<ColabPresetModel> {
    vec![
        ColabPresetModel {
            model_id: "Qwen/Qwen3-4B-Instruct-2507".into(),
            display_name: "Qwen3 4B Instruct (2507 · BF16)".into(),
            hf_repo: "Qwen/Qwen3-4B-Instruct-2507".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 8.0,
            params_b: 4.0,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 12.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Fast ungated 4B instruct model (256K ctx, tool calling) — default for TPU v5e-1 (16 GB HBM) and T4 (16 GB).".into(),
            context_length: 262_144,
            active_params_b: 4.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-8B-FP8".into(),
            display_name: "Qwen3 8B (FP8)".into(),
            hf_repo: "Qwen/Qwen3-8B-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 8.6,
            params_b: 8.2,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 14.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Ungated 8.2B FP8 model (40K ctx, strong structured JSON & tool calling) — default for TPU v6e-1 Trillium (31.25 GB HBM, fast XLA compile) and fits L4/G4/H100 GPUs.".into(),
            context_length: 40_960,
            active_params_b: 8.2,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "google/gemma-3-4b-it".into(),
            display_name: "Gemma 3 4B Instruct (BF16)".into(),
            hf_repo: "google/gemma-3-4b-it".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 8.0,
            params_b: 4.0,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 12.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Google Gemma 3 4B Instruct with native TPU XLA support on TPU v5e-1 and T4/L4 (requires HF_TOKEN license acceptance).".into(),
            context_length: 131_072,
            active_params_b: 4.0,
            gated: true,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-14B-AWQ".into(),
            display_name: "Qwen3 14B (AWQ)".into(),
            hf_repo: "Qwen/Qwen3-14B-AWQ".into(),
            hf_file: None,
            quant: "AWQ".into(),
            size_gb: 10.0,
            params_b: 14.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 14.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Official ungated 4-bit AWQ Qwen3 14B (~10 GB) — leaves 12+ GB KV headroom on L4 (24 GB) for high-concurrency vLLM/SGLang and fits T4 (16 GB).".into(),
            context_length: 40_960,
            active_params_b: 14.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "RedHatAI/Qwen3.5-9B-FP8-dynamic".into(),
            display_name: "Qwen3.5 9B (FP8)".into(),
            hf_repo: "RedHatAI/Qwen3.5-9B-FP8-dynamic".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 14.0,
            params_b: 9.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 19.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated FP8-quantized Qwen3.5 9B (~14 GB) with hybrid linear/GQA attention — fits L4 (24 GB), H100 (80 GB), and G4 (96 GB) cleanly via vLLM.".into(),
            context_length: 262_144,
            active_params_b: 9.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen2.5-7B-Instruct".into(),
            display_name: "Qwen2.5 7B Instruct (BF16)".into(),
            hf_repo: "Qwen/Qwen2.5-7B-Instruct".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 15.2,
            params_b: 7.6,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 20.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Reliable structured JSON and tool-calling 7B model for L4 (24 GB) and TPU v6e-1 (31.25 GB HBM).".into(),
            context_length: 32_768,
            active_params_b: 7.6,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-14B-FP8".into(),
            display_name: "Qwen3 14B (FP8)".into(),
            hf_repo: "Qwen/Qwen3-14B-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 16.3,
            params_b: 14.8,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 21.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Native FP8-quantized Qwen3 14B (~16.3 GB) for TPU v6e-1 Trillium (31.25 GB HBM) and Ada/Hopper/Blackwell Colab GPUs (L4, H100, G4).".into(),
            context_length: 40_960,
            active_params_b: 14.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-8B".into(),
            display_name: "Qwen3 8B (BF16)".into(),
            hf_repo: "Qwen/Qwen3-8B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 16.4,
            params_b: 8.2,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 22.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Strong 8B reasoning and coding model for L4 (24 GB) and TPU v6e-1 Trillium (31.25 GB HBM).".into(),
            context_length: 40_960,
            active_params_b: 8.2,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "nvidia/Qwen3-30B-A3B-NVFP4".into(),
            display_name: "Qwen3 30B-A3B MoE (NVFP4)".into(),
            hf_repo: "nvidia/Qwen3-30B-A3B-NVFP4".into(),
            hf_file: None,
            quant: "NVFP4".into(),
            size_gb: 18.1,
            params_b: 30.5,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 26.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated NVFP4-quantized 30.5B MoE (3.3B active, ~18.1 GB) — requires Blackwell G4 (96 GB) via vLLM.".into(),
            context_length: 131_072,
            active_params_b: 3.3,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3.5-9B".into(),
            display_name: "Qwen3.5 9B (BF16)".into(),
            hf_repo: "Qwen/Qwen3.5-9B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 19.3,
            params_b: 9.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 26.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "High-capability 9B BF16 multimodal model (~19.3 GB weights) — fits A100/H100/G4 via vLLM (use RedHatAI/Qwen3.5-9B-FP8-dynamic on L4).".into(),
            context_length: 262_144,
            active_params_b: 9.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-32B-AWQ".into(),
            display_name: "Qwen3 32B (AWQ)".into(),
            hf_repo: "Qwen/Qwen3-32B-AWQ".into(),
            hf_file: None,
            quant: "AWQ".into(),
            size_gb: 19.3,
            params_b: 32.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 25.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated 4-bit AWQ dense 32B powerhouse (~19.3 GB weights) — fits A100 40GB/80GB, H100, and G4 GPUs via CUDA Marlin.".into(),
            context_length: 40_960,
            active_params_b: 32.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3.5-27B-FP8".into(),
            display_name: "Qwen3.5 27B (FP8)".into(),
            hf_repo: "Qwen/Qwen3.5-27B-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 30.9,
            params_b: 27.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 38.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Official ungated FP8-quantized Qwen3.5 27B (~30.9 GB) — fits H100 80GB and G4 96GB.".into(),
            context_length: 262_144,
            active_params_b: 27.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "google/gemma-3-12b-it".into(),
            display_name: "Gemma 3 12B Instruct (BF16)".into(),
            hf_repo: "google/gemma-3-12b-it".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 24.4,
            params_b: 12.2,
            recommended_engine: ColabServingEngine::VllmTpu,
            min_memory_gb: 28.0,
            supports_tpu: true,
            supports_gpu: true,
            notes: "Strong 12B general instruct model for TPU v6e-1 (31.25 GB HBM) and A100/H100/G4 (requires HF_TOKEN).".into(),
            context_length: 131_072,
            active_params_b: 12.2,
            gated: true,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-14B".into(),
            display_name: "Qwen3 14B (BF16)".into(),
            hf_repo: "Qwen/Qwen3-14B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 29.6,
            params_b: 14.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 36.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "High-accuracy 14B reasoning & tool-calling model — runs BF16 on A100 40GB/80GB, H100 80GB, and G4 96GB.".into(),
            context_length: 40_960,
            active_params_b: 14.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-30B-A3B-Instruct-2507-FP8".into(),
            display_name: "Qwen3 30B-A3B Instruct MoE (FP8)".into(),
            hf_repo: "Qwen/Qwen3-30B-A3B-Instruct-2507-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 31.0,
            params_b: 30.5,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 38.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated FP8 30.5B MoE (3.3B active, 256K ctx) — ultra-fast high-throughput serving on H100 80GB and G4 96GB.".into(),
            context_length: 262_144,
            active_params_b: 3.3,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-32B-FP8".into(),
            display_name: "Qwen3 32B (FP8)".into(),
            hf_repo: "Qwen/Qwen3-32B-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 34.0,
            params_b: 32.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 42.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Pre-quantized ungated FP8 32B powerhouse with abundant KV cache headroom on H100 80GB and G4 96GB.".into(),
            context_length: 40_960,
            active_params_b: 32.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3.5-35B-A3B-FP8".into(),
            display_name: "Qwen3.5 35B-A3B MoE (FP8)".into(),
            hf_repo: "Qwen/Qwen3.5-35B-A3B-FP8".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 36.0,
            params_b: 35.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 44.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated FP8 35B MoE (3B active, 256K ctx, hybrid KV) — huge KV headroom on H100 80GB and G4 96GB.".into(),
            context_length: 262_144,
            active_params_b: 3.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "casperhansen/llama-3.3-70b-instruct-awq".into(),
            display_name: "Llama 3.3 70B Instruct (AWQ)".into(),
            hf_repo: "casperhansen/llama-3.3-70b-instruct-awq".into(),
            hf_file: None,
            quant: "AWQ".into(),
            size_gb: 39.5,
            params_b: 70.6,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 48.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated 4-bit AWQ Llama 3.3 70B Instruct (~39.5 GB weights) — fits A100 80GB, H100 80GB, and G4 96GB with 30+ GB KV headroom.".into(),
            context_length: 131_072,
            active_params_b: 70.6,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3.5-27B".into(),
            display_name: "Qwen3.5 27B (BF16)".into(),
            hf_repo: "Qwen/Qwen3.5-27B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 54.0,
            params_b: 27.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 64.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Dense 27B Qwen3.5 model with compact hybrid KV cache — fits A100 80GB, H100 80GB, and G4 96GB.".into(),
            context_length: 262_144,
            active_params_b: 27.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "google/gemma-3-27b-it".into(),
            display_name: "Gemma 3 27B Instruct (BF16)".into(),
            hf_repo: "google/gemma-3-27b-it".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 54.0,
            params_b: 27.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 64.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Flagship Gemma 3 27B BF16 for A100 80GB, H100 80GB, and G4 96GB (requires HF_TOKEN license acceptance).".into(),
            context_length: 131_072,
            active_params_b: 27.0,
            gated: true,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-30B-A3B-Instruct-2507".into(),
            display_name: "Qwen3 30B-A3B Instruct MoE (BF16)".into(),
            hf_repo: "Qwen/Qwen3-30B-A3B-Instruct-2507".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 61.0,
            params_b: 30.5,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 72.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "30.5B MoE (3.3B active) with 256K context and very fast single-stream decode on A100 80GB, H100, and G4 96GB.".into(),
            context_length: 262_144,
            active_params_b: 3.3,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "openai/gpt-oss-120b".into(),
            display_name: "GPT-OSS 120B MoE (MXFP4)".into(),
            hf_repo: "openai/gpt-oss-120b".into(),
            hf_file: None,
            quant: "MXFP4".into(),
            size_gb: 63.0,
            params_b: 116.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 74.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Open-weight 116.8B MoE (5.1B active, native MXFP4) with reasoning & tool calling — fits A100 80GB, H100 80GB, and G4 96GB.".into(),
            context_length: 131_072,
            active_params_b: 5.1,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3-32B".into(),
            display_name: "Qwen3 32B (BF16)".into(),
            hf_repo: "Qwen/Qwen3-32B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 65.6,
            params_b: 32.8,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 74.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Full-precision BF16 dense 32B model with strong reasoning and tool calling on A100 80GB, H100 80GB, and G4 96GB.".into(),
            context_length: 40_960,
            active_params_b: 32.8,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "Qwen/Qwen3.5-35B-A3B".into(),
            display_name: "Qwen3.5 35B-A3B MoE (BF16)".into(),
            hf_repo: "Qwen/Qwen3.5-35B-A3B".into(),
            hf_file: None,
            quant: "BF16".into(),
            size_gb: 70.0,
            params_b: 35.0,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 82.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "35B MoE (3B active) with ultra-low hybrid KV footprint for G4 96GB (exceeds 80 GB GPU vLLM 0.90 cap).".into(),
            context_length: 262_144,
            active_params_b: 3.0,
            gated: false,
            dynamic: false,
        },
        ColabPresetModel {
            model_id: "RedHatAI/Llama-3.3-70B-Instruct-FP8-dynamic".into(),
            display_name: "Llama 3.3 70B Instruct (FP8)".into(),
            hf_repo: "RedHatAI/Llama-3.3-70B-Instruct-FP8-dynamic".into(),
            hf_file: None,
            quant: "FP8".into(),
            size_gb: 72.7,
            params_b: 70.6,
            recommended_engine: ColabServingEngine::Vllm,
            min_memory_gb: 84.0,
            supports_tpu: false,
            supports_gpu: true,
            notes: "Ungated dynamic-FP8 Llama 3.3 70B Instruct (~72.7 GB weights) — fits G4 96GB GPU (exceeds 80 GB GPU vLLM 0.90 cap).".into(),
            context_length: 131_072,
            active_params_b: 70.6,
            gated: false,
            dynamic: false,
        },
    ]
}

/// Convert a dynamically discovered Hugging Face safetensors spec into a `ColabPresetModel`.
pub fn preset_from_hf_safetensors(spec: &HfSafetensorsSpec) -> ColabPresetModel {
    let model_id = if spec.model_id.trim().is_empty() {
        spec.hf_repo.clone()
    } else {
        spec.model_id.clone()
    };
    let display_name = if spec.display_name.trim().is_empty() {
        spec.hf_repo.clone()
    } else {
        spec.display_name.clone()
    };
    let active_params_b = if spec.active_params_b.is_finite() && spec.active_params_b > 0.0 {
        spec.active_params_b.min(spec.params_b.max(0.1))
    } else {
        spec.params_b
    };
    let recommended_engine = if spec.supports_tpu && spec.min_memory_gb <= 31.25 {
        ColabServingEngine::VllmTpu
    } else {
        ColabServingEngine::Vllm
    };
    ColabPresetModel {
        model_id,
        display_name,
        hf_repo: spec.hf_repo.clone(),
        hf_file: None,
        quant: spec.quant.clone(),
        size_gb: spec.size_gb,
        params_b: spec.params_b,
        recommended_engine,
        min_memory_gb: spec.min_memory_gb,
        supports_tpu: spec.supports_tpu,
        supports_gpu: spec.supports_gpu,
        notes: spec.notes.clone(),
        context_length: spec.context_length,
        active_params_b,
        gated: spec.gated,
        dynamic: true,
    }
}

/// Merge curated Colab presets with cached trending / user-overlay safetensors specs
/// and any caller-supplied `extra` presets, deduplicating by `hf_repo` case-insensitively.
pub fn merge_colab_presets(extra: &[ColabPresetModel]) -> Vec<ColabPresetModel> {
    let mut out = Vec::new();
    let mut seen_repos = BTreeSet::new();

    for preset in curated_tpu_vllm_models() {
        let key = preset.hf_repo.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_repos.insert(key) {
            out.push(preset);
        }
    }
    for spec in load_cached_dynamic_safetensors() {
        let preset = preset_from_hf_safetensors(&spec);
        let key = preset.hf_repo.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_repos.insert(key) {
            out.push(preset);
        }
    }
    for preset in extra {
        let key = preset.hf_repo.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_repos.insert(key) {
            out.push(preset.clone());
        }
    }
    out
}

fn strip_hf_selector_prefixes(lower: &str) -> &str {
    let s = lower.trim();
    for prefix in [
        "https://huggingface.co/",
        "http://huggingface.co/",
        "https://www.huggingface.co/",
        "http://www.huggingface.co/",
        "huggingface.co/",
        "www.huggingface.co/",
        "https://hf.co/",
        "http://hf.co/",
        "hf.co/",
        "hf://",
        "hf/",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim_start_matches('/');
        }
    }
    s
}

fn notes_mentions_gated(notes: &str) -> bool {
    let lower = notes.to_ascii_lowercase();
    if lower.contains("hf_token") {
        return true;
    }
    for (idx, _) in lower.match_indices("gated") {
        let prefix = &lower[..idx];
        let prev_is_alnum = prefix
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        if prev_is_alnum {
            continue;
        }
        let next_is_alnum = lower[idx + "gated".len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        if next_is_alnum {
            continue;
        }
        let negated = prefix.ends_with("non-")
            || prefix.ends_with("non ")
            || prefix.ends_with("not ")
            || prefix.ends_with("un-");
        if !negated {
            return true;
        }
    }
    false
}

fn is_gguf_quant_tag(raw_quant: &str, repo_contains_gguf: bool) -> bool {
    let q = raw_quant.trim().to_ascii_lowercase().replace('-', "_");
    if q.is_empty()
        || q.contains(char::is_whitespace)
        || q.contains('/')
        || q.contains(':')
    {
        return false;
    }
    if q.starts_with("ud_q") || q.starts_with("ud_iq") {
        return true;
    }
    let core = q.strip_prefix("ud_").unwrap_or(&q);
    (repo_contains_gguf && matches!(core, "bf16" | "f16" | "f32" | "mxfp4"))
        || core == "mxfp4_moe"
        || core.starts_with("q2_k")
        || core.starts_with("q3_k")
        || core.starts_with("q4_k")
        || core.starts_with("q5_k")
        || core.starts_with("q6_k")
        || core.starts_with("q8_k")
        || core == "q4_0"
        || core == "q4_1"
        || core == "q5_0"
        || core == "q5_1"
        || core == "q8_0"
        || core.starts_with("q4_0_")
        || core.starts_with("q4_1_")
        || core.starts_with("q5_0_")
        || core.starts_with("q5_1_")
        || core.starts_with("q8_0_")
        || core.starts_with("iq1_")
        || core.starts_with("iq2_")
        || core.starts_with("iq3_")
        || core.starts_with("iq4_")
        || core.starts_with("tq1_")
        || core.starts_with("tq2_")
}

fn contains_ascii_token(haystack_lower: &str, needle: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    haystack_lower.match_indices(needle).any(|(idx, matched)| {
        let prev_is_alnum = idx
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(u8::is_ascii_alphanumeric);
        let next_is_alnum = bytes
            .get(idx + matched.len())
            .is_some_and(u8::is_ascii_alphanumeric);
        !prev_is_alnum && !next_is_alnum
    })
}

/// Generic heuristic detecting FP8-quantized models from an optional quant tag or model ID.
pub fn model_looks_fp8(model_id: &str, quant: Option<&str>) -> bool {
    if quant.is_some_and(|q| q.to_ascii_lowercase().contains("fp8")) {
        return true;
    }
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    contains_ascii_token(&lower, "fp8")
}

/// Generic heuristic detecting NVFP4-quantized models from a model ID, repo, or quant tag.
pub fn model_looks_nvfp4(model_or_repo: &str) -> bool {
    let lower = model_or_repo.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    contains_ascii_token(&lower, "nvfp4") || contains_ascii_token(&lower, "fp4")
}

/// Generic heuristic detecting MXFP4-quantized models from a model ID, repo, or quant tag.
pub fn model_looks_mxfp4(model_or_repo: &str) -> bool {
    let lower = model_or_repo.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    contains_ascii_token(&lower, "mxfp4")
        || contains_ascii_token(&lower, "mxfp4_moe")
        || (lower.contains("gpt-oss") && !lower.contains("gguf"))
}

/// Generic heuristic detecting Hugging Face models that likely require `HF_TOKEN`
/// license acceptance, from preset notes or well-known gated repository prefixes.
pub fn model_looks_likely_gated(model_id: &str, notes: Option<&str>) -> bool {
    if notes.is_some_and(notes_mentions_gated) {
        return true;
    }
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with("ollama:") {
        return false;
    }
    let stripped = strip_hf_selector_prefixes(&lower);
    let repo = stripped
        .split_once(':')
        .map_or(stripped, |(left, _)| left)
        .trim_matches('/');
    const GATED_PREFIXES: [&str; 5] = [
        "google/gemma-",
        "meta-llama/",
        "mistralai/mistral-large",
        "mistralai/mistral-small-3",
        "black-forest-labs/",
    ];
    GATED_PREFIXES.iter().any(|&prefix| repo.starts_with(prefix))
}

/// Generic detector for GGUF model selectors (`.gguf` paths, GGUF repo names, or
/// `owner/repo:QUANT` selectors with an explicit GGUF quantization suffix).
/// Does NOT unconditionally classify bare `hf/owner/repo` selectors as GGUF.
pub fn looks_like_gguf_selector(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with("ollama:") {
        return false;
    }
    if lower.ends_with(".gguf") || lower.contains("gguf") {
        return true;
    }
    let stripped = strip_hf_selector_prefixes(&lower);
    let Some((repo_part, quant_part)) = stripped.split_once(':') else {
        return false;
    };
    let repo = repo_part.trim().trim_matches('/');
    let has_owner_repo = repo.split_once('/').is_some_and(|(owner, name)| {
        !owner.is_empty()
            && !name.is_empty()
            && !name.contains('/')
            && !owner.contains(char::is_whitespace)
            && !name.contains(char::is_whitespace)
    });
    has_owner_repo && is_gguf_quant_tag(quant_part, repo.contains("gguf"))
}

fn has_explicit_ollama_prefix(raw: &str) -> bool {
    raw.trim()
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ollama:"))
}

/// Generic detector for Ollama model tags (`ollama:...` or bare `name:tag` without
/// path separators or whitespace, e.g. `llama3.2:latest`, `qwen2.5:7b`, `gemma3:4b`).
pub fn looks_like_ollama_tag(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if has_explicit_ollama_prefix(trimmed) {
        return true;
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(char::is_whitespace)
        || trimmed.to_ascii_lowercase().ends_with(".gguf")
    {
        return false;
    }
    trimmed.split_once(':').is_some_and(|(name, tag)| {
        !name.is_empty()
            && !tag.is_empty()
            && !tag.contains(':')
            && !name.to_ascii_lowercase().contains("gguf")
    })
}

/// Returns whether a curated vLLM / vLLM-TPU preset is architecturally compatible
/// with `accelerator` (GPU vs TPU support and FP8/NVFP4/MXFP4/TPU quant capability).
pub fn preset_compatible_with_accelerator(
    preset: &ColabPresetModel,
    accelerator: ColabAccelerator,
) -> bool {
    if accelerator.is_cpu() {
        return false;
    }
    let hw_supported = if accelerator.is_tpu() {
        preset.supports_tpu
    } else {
        preset.supports_gpu
    };
    if !hw_supported {
        return false;
    }
    if (model_looks_fp8(&preset.model_id, Some(&preset.quant))
        || model_looks_fp8(&preset.hf_repo, None))
        && !accelerator.supports_fp8()
    {
        return false;
    }
    let is_nvfp4 = model_looks_nvfp4(&preset.quant)
        || model_looks_nvfp4(&preset.model_id)
        || model_looks_nvfp4(&preset.hf_repo);
    if is_nvfp4 && !accelerator.supports_nvfp4() {
        return false;
    }
    let is_mxfp4 = model_looks_mxfp4(&preset.quant)
        || model_looks_mxfp4(&preset.model_id)
        || model_looks_mxfp4(&preset.hf_repo);
    if is_mxfp4 && !accelerator.supports_mxfp4() {
        return false;
    }
    if accelerator.is_tpu() {
        let has_tpu_unsupported_quant = |raw: &str| {
            let lower = raw.trim().to_ascii_lowercase();
            contains_ascii_token(&lower, "awq")
                || contains_ascii_token(&lower, "gptq")
                || contains_ascii_token(&lower, "bnb")
                || contains_ascii_token(&lower, "bitsandbytes")
                || contains_ascii_token(&lower, "int4")
                || contains_ascii_token(&lower, "w4a16")
        };
        if is_nvfp4
            || is_mxfp4
            || has_tpu_unsupported_quant(&preset.quant)
            || has_tpu_unsupported_quant(&preset.model_id)
            || has_tpu_unsupported_quant(&preset.hf_repo)
        {
            return false;
        }
    }
    true
}

fn is_gated_preset(preset: &ColabPresetModel) -> bool {
    preset.gated
        || model_looks_likely_gated(&preset.hf_repo, Some(&preset.notes))
        || model_looks_likely_gated(&preset.model_id, None)
}

/// Estimated KV cache headroom (GiB) left after loading `preset`'s weights and
/// runtime/CUDA-graph/XLA overhead inside the serving engine's utilization budget.
pub(crate) fn preset_kv_headroom_gb(
    preset: &ColabPresetModel,
    accelerator: ColabAccelerator,
    high_mem: bool,
) -> f64 {
    let mem_gb = accelerator.usable_accelerator_memory_gb(high_mem);
    let (util, overhead_gb) = if accelerator.is_gpu() {
        let u = if mem_gb >= 38.0 { 0.90 } else { 0.85 };
        (u, 1.5)
    } else if accelerator.is_tpu() {
        (0.90, 2.0)
    } else {
        return 0.0;
    };
    mem_gb * util - preset.size_gb * 1.08 - overhead_gb
}

/// Minimum KV cache headroom (GiB) required for a default preset to batch
/// concurrent personas cleanly at 16K–40K context without OOM step-downs.
fn min_default_multi_seq_kv_headroom_gb(
    accelerator: ColabAccelerator,
    high_mem: bool,
) -> f64 {
    let mem_gb = accelerator.usable_accelerator_memory_gb(high_mem);
    if mem_gb >= 36.0 {
        8.0
    } else if mem_gb >= 20.0 {
        5.5
    } else {
        2.0
    }
}

/// Whether `preset` is architecturally compatible with `accelerator` and leaves
/// enough KV cache headroom inside vLLM / SGLang / vLLM-TPU's utilization budget
/// to serve multiple concurrent personas comfortably without context truncation.
pub(crate) fn preset_fits_multi_seq_on_accelerator(
    preset: &ColabPresetModel,
    accelerator: ColabAccelerator,
    high_mem: bool,
) -> bool {
    preset_compatible_with_accelerator(preset, accelerator)
        && preset.min_memory_gb <= accelerator.usable_accelerator_memory_gb(high_mem)
        && preset_kv_headroom_gb(preset, accelerator, high_mem)
            >= min_default_multi_seq_kv_headroom_gb(accelerator, high_mem)
}

/// Default 4-slot unified-KV GGUF model selected out of the box for Google Colab T4
/// (`Auto` / `llama-server`) so 4 personas stream concurrently on 15 GiB VRAM.
pub const DEFAULT_T4_AUTO_GGUF_MODEL_ID: &str = "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M";

/// Look up the curated `LocalModelSpec` for [`DEFAULT_T4_AUTO_GGUF_MODEL_ID`].
pub fn default_t4_gguf_spec() -> Option<LocalModelSpec> {
    curated_catalog()
        .into_iter()
        .find(|s| s.model_id.eq_ignore_ascii_case(DEFAULT_T4_AUTO_GGUF_MODEL_ID))
}

/// Select the best curated `vLLM` / `SGLang` / `vLLM-TPU` / `SGLang-JAX` preset that
/// fits `accelerator` (and `high_mem`) for the requested `engine`.
///
/// Prefers ungated presets with comfortable multi-sequence KV cache headroom so
/// default launches succeed without `HF_TOKEN` and batch 4–16 concurrent personas
/// at 16K–64K context, then picks the strongest model capability (`params_b`),
/// prefers quantized checkpoints with greater KV headroom on ties (e.g. FP8/AWQ
/// over BF16 of equal size), and tie-breaks deterministically by earliest curated
/// index (`ib.cmp(ia)`).
pub fn default_preset_for_accelerator(
    accelerator: ColabAccelerator,
    high_mem: bool,
    engine: ColabServingEngine,
) -> Option<ColabPresetModel> {
    match engine {
        ColabServingEngine::VllmTpu | ColabServingEngine::SglangJax if accelerator.is_tpu() => {}
        ColabServingEngine::Vllm | ColabServingEngine::Sglang if accelerator.is_gpu() => {}
        ColabServingEngine::Auto
            if accelerator.is_tpu()
                || (accelerator.is_gpu() && accelerator != ColabAccelerator::T4) => {}
        _ => return None,
    }

    let mem_gb = accelerator.usable_accelerator_memory_gb(high_mem);
    let fits_multi_seq =
        |p: &ColabPresetModel| preset_fits_multi_seq_on_accelerator(p, accelerator, high_mem);
    // On Cloud TPU (`vllm-torchtpu` / `vllm-tpu`), cold XLA FX-graph compilation time scales
    // steeply with layer count and weight footprint: 40-layer 14B models (e.g. Qwen3-14B-FP8,
    // 16.3 GB) exceed 10 minutes across bucket ranges, whereas <=10B / <=12 GB models
    // (e.g. Qwen3-8B-FP8, 8.6 GB, 36 layers) compile in ~3-5 minutes and leave 20+ GB HBM for
    // multi-persona KV cache. Prefer fast-compiling TPU presets as the default while keeping
    // larger curated models (such as Qwen3-14B-FP8) explicitly selectable.
    let fast_tpu_compile = |p: &ColabPresetModel| {
        !accelerator.is_tpu() || (p.params_b <= 10.0 && p.size_gb <= 12.0)
    };
    let presets = curated_tpu_vllm_models();
    presets
        .into_iter()
        .enumerate()
        .filter(|(_, p)| {
            preset_compatible_with_accelerator(p, accelerator) && p.min_memory_gb <= mem_gb
        })
        .max_by(|(ia, a), (ib, b)| {
            (!is_gated_preset(a))
                .cmp(&!is_gated_preset(b))
                .then_with(|| fits_multi_seq(a).cmp(&fits_multi_seq(b)))
                .then_with(|| fast_tpu_compile(a).cmp(&fast_tpu_compile(b)))
                .then_with(|| {
                    a.params_b
                        .partial_cmp(&b.params_b)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    preset_kv_headroom_gb(a, accelerator, high_mem)
                        .partial_cmp(&preset_kv_headroom_gb(b, accelerator, high_mem))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| ib.cmp(ia))
        })
        .map(|(_, preset)| preset)
}

/// Rank curated GGUF catalog models plus cached dynamic trending/overlay GGUFs and any
/// `extra_specs` for a given Google Colab accelerator tier using its synthetic hardware
/// profile and an explicit `running_model_id` (performs zero subprocess spawns).
pub fn rank_models_for_colab_with_running(
    accelerator: ColabAccelerator,
    high_mem: bool,
    extra_specs: &[LocalModelSpec],
    running_model_id: Option<&str>,
) -> Vec<RankedLocalModel> {
    let hw = if accelerator.is_tpu() {
        let mut cpu_host = accelerator.synthetic_hardware_profile(high_mem);
        cpu_host.gpus.clear();
        cpu_host.total_vram_gb = 0.0;
        cpu_host.gpu_bandwidth_gb_s = 0.0;
        cpu_host.accelerator = AcceleratorKind::Cpu;
        if accelerator == ColabAccelerator::TpuV6e1 {
            cpu_host.ram_total_gb = cpu_host.ram_total_gb.min(12.7);
            cpu_host.ram_available_gb = ((cpu_host.ram_total_gb * 0.86) * 10.0).round() / 10.0;
        }
        cpu_host
    } else {
        accelerator.synthetic_hardware_profile(high_mem)
    };

    let curated = curated_catalog();
    let mut seen_ids: BTreeSet<String> = curated
        .iter()
        .chain(extra_specs.iter())
        .map(|s| s.model_id.to_ascii_lowercase())
        .collect();
    let mut seen_files: BTreeSet<(String, String)> = curated
        .iter()
        .chain(extra_specs.iter())
        .map(|s| (s.hf_repo.to_ascii_lowercase(), s.hf_file.to_ascii_lowercase()))
        .collect();
    let mut merged_extra = extra_specs.to_vec();
    for dyn_spec in load_cached_dynamic_gguf() {
        let id_key = dyn_spec.model_id.to_ascii_lowercase();
        let file_key = (
            dyn_spec.hf_repo.to_ascii_lowercase(),
            dyn_spec.hf_file.to_ascii_lowercase(),
        );
        if seen_ids.contains(&id_key) || seen_files.contains(&file_key) {
            continue;
        }
        seen_ids.insert(id_key);
        seen_files.insert(file_key);
        merged_extra.push(dyn_spec);
    }

    let mut ranked = rank_models_for_hardware(&hw, &merged_extra, running_model_id);
    let colab_benchmarks = super::runtime::ColabBenchmarkStore::load();
    let mut community_profiles = None;
    let mut needs_recompute = false;

    for item in &mut ranked {
        // Local host GGUF files and local-machine measured tok/s do not reflect
        // remote ephemeral Google Colab runtimes.
        item.downloaded = false;
        item.local_path = None;
        if item.measured_decode_tok_s.take().is_some() {
            let profiles = community_profiles.get_or_insert_with(cached_community_benchmarks);
            item.estimate = hw.estimate_spec_with_profiles(profiles.as_slice(), &item.spec);
            needs_recompute = true;
        }

        // Apply recorded Google Colab benchmark speeds for this accelerator tier, if any.
        let resolved_engine = ColabServingEngine::Auto.resolve(
            accelerator,
            !item.spec.hf_file.trim().is_empty(),
            &item.spec.model_id,
        );
        if let Some(measured) = colab_benchmarks
            .get(accelerator, resolved_engine, &item.spec.model_id)
            .or_else(|| {
                colab_benchmarks.get(accelerator, ColabServingEngine::Auto, &item.spec.model_id)
            })
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            item.measured_decode_tok_s = Some(measured);
            if item.estimate.fit.runnable() {
                item.estimate.recommendation_score =
                    hw.recompute_score_with_measured_tps(&item.estimate, &item.spec, measured);
            }
            needs_recompute = true;
        }

        if accelerator.is_tpu() {
            if item.estimate.fit.runnable() {
                item.estimate.fit_note = format!(
                    "Host-CPU GGUF fallback on TPU VM (use a vLLM-TPU preset for TPU HBM acceleration) · {}",
                    item.estimate.fit_note
                );
            } else {
                item.estimate.fit_note = format!(
                    "Host-CPU GGUF fallback on TPU VM · {}",
                    item.estimate.fit_note
                );
            }
        }
    }

    if needs_recompute {
        recompute_colab_ranking_and_badges(&mut ranked);
    }

    ranked
}

/// Rank curated GGUF catalog models plus any `extra_specs` for a given Google Colab
/// accelerator tier using its synthetic hardware profile.
pub fn rank_models_for_colab(
    accelerator: ColabAccelerator,
    high_mem: bool,
    extra_specs: &[LocalModelSpec],
) -> Vec<RankedLocalModel> {
    let eff_high_mem = high_mem && accelerator.supports_high_mem();
    let running_model_id = super::runtime::load_live_colab_state()
        .filter(|s| s.accelerator == accelerator && s.high_mem == eff_high_mem)
        .map(|s| s.model_id);
    rank_models_for_colab_with_running(
        accelerator,
        high_mem,
        extra_specs,
        running_model_id.as_deref(),
    )
}

fn recompute_colab_ranking_and_badges(ranked: &mut [RankedLocalModel]) {
    for item in ranked.iter_mut() {
        item.badge = None;
        item.is_suggested_best = false;
    }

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

    if let Some(best) = ranked.iter_mut().find(|m| m.estimate.fit.runnable()) {
        best.is_suggested_best = true;
        best.badge = Some("SUGGESTED BEST".into());
    }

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
                .then_with(|| ib.cmp(ia))
        })
        .map(|(i, _)| i);
    if let Some(idx) = best_qual_idx {
        if ranked[idx].badge.is_none() {
            ranked[idx].badge = Some("HIGHEST QUALITY".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_quant_capabilities_match_hardware() {
        assert!(!ColabAccelerator::T4.supports_fp8());
        assert!(!ColabAccelerator::A100.supports_fp8());
        assert!(!ColabAccelerator::TpuV5e1.supports_fp8());
        assert!(!ColabAccelerator::Cpu.supports_fp8());
        assert!(ColabAccelerator::L4.supports_fp8());
        assert!(ColabAccelerator::G4.supports_fp8());
        assert!(ColabAccelerator::H100.supports_fp8());
        assert!(ColabAccelerator::TpuV6e1.supports_fp8());

        assert!(ColabAccelerator::G4.supports_nvfp4());
        for accel in [
            ColabAccelerator::T4,
            ColabAccelerator::L4,
            ColabAccelerator::A100,
            ColabAccelerator::H100,
            ColabAccelerator::TpuV5e1,
            ColabAccelerator::TpuV6e1,
            ColabAccelerator::Cpu,
        ] {
            assert!(!accel.supports_nvfp4(), "{accel:?} should not support NVFP4");
        }

        assert!(ColabAccelerator::L4.supports_mxfp4());
        assert!(ColabAccelerator::A100.supports_mxfp4());
        assert!(ColabAccelerator::H100.supports_mxfp4());
        assert!(ColabAccelerator::G4.supports_mxfp4());
        assert!(!ColabAccelerator::T4.supports_mxfp4());
        assert!(!ColabAccelerator::TpuV5e1.supports_mxfp4());
        assert!(!ColabAccelerator::TpuV6e1.supports_mxfp4());
        assert!(!ColabAccelerator::Cpu.supports_mxfp4());
    }

    #[test]
    fn quant_detectors_identify_fp8_nvfp4_and_mxfp4() {
        assert!(model_looks_fp8("Qwen/Qwen3-30B-A3B-FP8", None));
        assert!(model_looks_fp8("org/model", Some("FP8")));
        assert!(!model_looks_fp8("Qwen/Qwen3-8B", Some("BF16")));

        assert!(model_looks_nvfp4("nvidia/Qwen3-30B-NVFP4"));
        assert!(model_looks_nvfp4("NVFP4"));
        assert!(!model_looks_nvfp4("Qwen/Qwen3-8B"));

        assert!(model_looks_mxfp4("openai/gpt-oss-20b-MXFP4"));
        assert!(model_looks_mxfp4("MXFP4"));
        assert!(!model_looks_mxfp4("Qwen/Qwen3-8B"));
    }

    #[test]
    fn serving_engine_resolve_matches_accelerator_and_format() {
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::Cpu, false, "Qwen/Qwen3-8B"),
            ColabServingEngine::LlamaServer
        );
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::H100, true, "qwen3-8b-q4km"),
            ColabServingEngine::LlamaServer
        );
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::TpuV6e1, false, "Qwen/Qwen3-8B"),
            ColabServingEngine::VllmTpu
        );
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::T4, false, "auto"),
            ColabServingEngine::LlamaServer
        );
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::L4, false, "Qwen/Qwen3-8B"),
            ColabServingEngine::Vllm
        );
        assert_eq!(
            ColabServingEngine::Auto.resolve(ColabAccelerator::L4, false, "ollama:qwen2.5:7b"),
            ColabServingEngine::Ollama
        );
    }
}
