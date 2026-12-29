//! Built-in reference market pricing family catalog (published commercial &
//! open-weights API tiers).
//!
//! Ordered most-specific first; prices are in USD per 1,000,000 tokens
//! `(input, cached_read, cache_write_5m, optional cache_write_1h, output)`.
//! Anthropic families use 1.25× input for 5m prompt-cache writes and 2.0× for
//! 1h writes.

struct FamilySpec {
    needles: &'static [&'static str],
    token_boundary: bool,
    closed_weights_only: bool,
    label: &'static str,
    input_per_m: f64,
    cached_read_per_m: f64,
    cache_write_per_m: f64,
    cache_write_1h_per_m: Option<f64>,
    output_per_m: f64,
}

const FAMILIES: &[FamilySpec] = &[
    FamilySpec {
        needles: &["gpt-oss"],
        token_boundary: false,
        closed_weights_only: false,
        label: "OpenAI gpt-oss Open-Weights API tier",
        input_per_m: 0.15,
        cached_read_per_m: 0.04,
        cache_write_per_m: 0.15,
        cache_write_1h_per_m: None,
        output_per_m: 0.60,
    },
    FamilySpec {
        needles: &["gpt-5-pro", "gpt-5.2-pro"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-5 Pro tier",
        input_per_m: 15.00,
        cached_read_per_m: 1.50,
        cache_write_per_m: 15.00,
        cache_write_1h_per_m: None,
        output_per_m: 120.00,
    },
    FamilySpec {
        needles: &["gpt-5-nano"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-5 Nano tier",
        input_per_m: 0.05,
        cached_read_per_m: 0.005,
        cache_write_per_m: 0.05,
        cache_write_1h_per_m: None,
        output_per_m: 0.40,
    },
    FamilySpec {
        needles: &["gpt-5-mini"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-5 Mini tier",
        input_per_m: 0.25,
        cached_read_per_m: 0.025,
        cache_write_per_m: 0.25,
        cache_write_1h_per_m: None,
        output_per_m: 2.00,
    },
    FamilySpec {
        needles: &["codex-mini"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI Codex Mini tier",
        input_per_m: 1.50,
        cached_read_per_m: 0.375,
        cache_write_per_m: 1.50,
        cache_write_1h_per_m: None,
        output_per_m: 6.00,
    },
    FamilySpec {
        needles: &["gpt-6", "gpt-5.6", "gpt-5.5", "gpt-5.4", "gpt-5.3"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI Frontier (GPT-5.4/6 tier)",
        input_per_m: 2.50,
        cached_read_per_m: 0.25,
        cache_write_per_m: 2.50,
        cache_write_1h_per_m: None,
        output_per_m: 15.00,
    },
    FamilySpec {
        needles: &["gpt-5", "codex"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-5 / Codex tier",
        input_per_m: 1.25,
        cached_read_per_m: 0.125,
        cache_write_per_m: 1.25,
        cache_write_1h_per_m: None,
        output_per_m: 10.00,
    },
    FamilySpec {
        needles: &["o4-mini", "o3-mini", "o1-mini"],
        token_boundary: true,
        closed_weights_only: true,
        label: "OpenAI o3/o4-mini Reasoning tier",
        input_per_m: 1.10,
        cached_read_per_m: 0.275,
        cache_write_per_m: 1.10,
        cache_write_1h_per_m: None,
        output_per_m: 4.40,
    },
    FamilySpec {
        needles: &["o1"],
        token_boundary: true,
        closed_weights_only: true,
        label: "OpenAI o1 Reasoning tier",
        input_per_m: 15.00,
        cached_read_per_m: 7.50,
        cache_write_per_m: 15.00,
        cache_write_1h_per_m: None,
        output_per_m: 60.00,
    },
    FamilySpec {
        needles: &["o3"],
        token_boundary: true,
        closed_weights_only: true,
        label: "OpenAI o3 Reasoning tier",
        input_per_m: 2.00,
        cached_read_per_m: 0.50,
        cache_write_per_m: 2.00,
        cache_write_1h_per_m: None,
        output_per_m: 8.00,
    },
    FamilySpec {
        needles: &["gpt-4.1-nano"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-4.1 Nano tier",
        input_per_m: 0.10,
        cached_read_per_m: 0.025,
        cache_write_per_m: 0.10,
        cache_write_1h_per_m: None,
        output_per_m: 0.40,
    },
    FamilySpec {
        needles: &["gpt-4o-mini"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-4o Mini tier",
        input_per_m: 0.15,
        cached_read_per_m: 0.075,
        cache_write_per_m: 0.15,
        cache_write_1h_per_m: None,
        output_per_m: 0.60,
    },
    FamilySpec {
        needles: &["gpt-4.1-mini"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-4.1 Mini tier",
        input_per_m: 0.40,
        cached_read_per_m: 0.10,
        cache_write_per_m: 0.40,
        cache_write_1h_per_m: None,
        output_per_m: 1.60,
    },
    FamilySpec {
        needles: &["gpt-4o"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-4o tier",
        input_per_m: 2.50,
        cached_read_per_m: 1.25,
        cache_write_per_m: 2.50,
        cache_write_1h_per_m: None,
        output_per_m: 10.00,
    },
    FamilySpec {
        needles: &["gpt-4.1"],
        token_boundary: false,
        closed_weights_only: true,
        label: "OpenAI GPT-4.1 tier",
        input_per_m: 2.00,
        cached_read_per_m: 0.50,
        cache_write_per_m: 2.00,
        cache_write_1h_per_m: None,
        output_per_m: 8.00,
    },
    FamilySpec {
        needles: &[
            "claude-opus-4-6",
            "claude-opus-4.6",
            "claude-opus-4-5",
            "claude-opus-4.5",
            "opus-4-6",
            "opus-4.6",
            "opus-4-5",
            "opus-4.5",
        ],
        token_boundary: false,
        closed_weights_only: true,
        label: "Anthropic Opus 4.5/4.6 tier",
        input_per_m: 5.00,
        cached_read_per_m: 0.50,
        cache_write_per_m: 6.25,
        cache_write_1h_per_m: Some(10.00),
        output_per_m: 25.00,
    },
    FamilySpec {
        needles: &["claude-opus", "opus-4", "opus-3"],
        token_boundary: false,
        closed_weights_only: true,
        label: "Anthropic Legacy Opus tier",
        input_per_m: 15.00,
        cached_read_per_m: 1.50,
        cache_write_per_m: 18.75,
        cache_write_1h_per_m: Some(30.00),
        output_per_m: 75.00,
    },
    FamilySpec {
        needles: &["claude-sonnet", "sonnet-4", "claude-3.7", "claude-3-7", "sonnet"],
        token_boundary: false,
        closed_weights_only: true,
        label: "Anthropic Sonnet tier",
        input_per_m: 3.00,
        cached_read_per_m: 0.30,
        cache_write_per_m: 3.75,
        cache_write_1h_per_m: Some(6.00),
        output_per_m: 15.00,
    },
    FamilySpec {
        needles: &[
            "claude-haiku-4-5",
            "claude-haiku-4.5",
            "haiku-4-5",
            "haiku-4.5",
        ],
        token_boundary: false,
        closed_weights_only: true,
        label: "Anthropic Haiku 4.5 tier",
        input_per_m: 1.00,
        cached_read_per_m: 0.10,
        cache_write_per_m: 1.25,
        cache_write_1h_per_m: Some(2.00),
        output_per_m: 5.00,
    },
    FamilySpec {
        needles: &["claude-haiku", "haiku"],
        token_boundary: false,
        closed_weights_only: true,
        label: "Anthropic Haiku tier",
        input_per_m: 0.80,
        cached_read_per_m: 0.08,
        cache_write_per_m: 1.00,
        cache_write_1h_per_m: Some(1.60),
        output_per_m: 4.00,
    },
    FamilySpec {
        needles: &[
            "gemini-4-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-3-flash-lite",
            "gemini-2.5-flash-lite",
            "gemini-2.0-flash-lite",
        ],
        token_boundary: false,
        closed_weights_only: true,
        label: "Google Gemini Flash-Lite tier",
        input_per_m: 0.10,
        cached_read_per_m: 0.025,
        cache_write_per_m: 0.10,
        cache_write_1h_per_m: None,
        output_per_m: 0.40,
    },
    FamilySpec {
        needles: &[
            "gemini-4-flash",
            "gemini-3.1-flash",
            "gemini-3-flash",
            "gemini-2.5-flash",
        ],
        token_boundary: false,
        closed_weights_only: true,
        label: "Google Gemini Flash tier",
        input_per_m: 0.30,
        cached_read_per_m: 0.075,
        cache_write_per_m: 0.30,
        cache_write_1h_per_m: None,
        output_per_m: 2.50,
    },
    FamilySpec {
        needles: &[
            "gemini-4-neon",
            "gemini-4",
            "gemini-3.1-pro",
            "gemini-3-pro",
            "gemini-2.5-pro",
            "gemini-pro",
        ],
        token_boundary: false,
        closed_weights_only: true,
        label: "Google Gemini Pro tier",
        input_per_m: 1.25,
        cached_read_per_m: 0.31,
        cache_write_per_m: 1.25,
        cache_write_1h_per_m: None,
        output_per_m: 10.00,
    },
    FamilySpec {
        needles: &["gemini", "gemma"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Google Flash/Gemma tier",
        input_per_m: 0.20,
        cached_read_per_m: 0.05,
        cache_write_per_m: 0.20,
        cache_write_1h_per_m: None,
        output_per_m: 0.60,
    },
    FamilySpec {
        needles: &["grok-code-fast"],
        token_boundary: false,
        closed_weights_only: true,
        label: "xAI Grok Code Fast tier",
        input_per_m: 0.20,
        cached_read_per_m: 0.02,
        cache_write_per_m: 0.20,
        cache_write_1h_per_m: None,
        output_per_m: 1.50,
    },
    FamilySpec {
        needles: &["grok-3-mini"],
        token_boundary: false,
        closed_weights_only: true,
        label: "xAI Grok 3 Mini tier",
        input_per_m: 0.30,
        cached_read_per_m: 0.075,
        cache_write_per_m: 0.30,
        cache_write_1h_per_m: None,
        output_per_m: 0.50,
    },
    FamilySpec {
        needles: &["grok-4", "grok-3", "grok"],
        token_boundary: false,
        closed_weights_only: true,
        label: "xAI Grok Frontier tier",
        input_per_m: 3.00,
        cached_read_per_m: 0.75,
        cache_write_per_m: 3.00,
        cache_write_1h_per_m: None,
        output_per_m: 15.00,
    },
    FamilySpec {
        needles: &["ernie-5.5-flash", "ernie"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Flash-class API equiv",
        input_per_m: 0.25,
        cached_read_per_m: 0.06,
        cache_write_per_m: 0.25,
        cache_write_1h_per_m: None,
        output_per_m: 1.00,
    },
    FamilySpec {
        needles: &["particle-1", "particle"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Reasoning-class API equiv",
        input_per_m: 0.60,
        cached_read_per_m: 0.15,
        cache_write_per_m: 0.60,
        cache_write_1h_per_m: None,
        output_per_m: 2.40,
    },
    FamilySpec {
        needles: &["nemotron"],
        token_boundary: false,
        closed_weights_only: false,
        label: "NVIDIA Nemotron API equiv",
        input_per_m: 0.35,
        cached_read_per_m: 0.09,
        cache_write_per_m: 0.35,
        cache_write_1h_per_m: None,
        output_per_m: 1.20,
    },
    FamilySpec {
        needles: &["deepseek-r1", "deepseek-reasoner"],
        token_boundary: false,
        closed_weights_only: false,
        label: "DeepSeek R1 tier",
        input_per_m: 0.55,
        cached_read_per_m: 0.14,
        cache_write_per_m: 0.55,
        cache_write_1h_per_m: None,
        output_per_m: 2.19,
    },
    FamilySpec {
        needles: &["deepseek"],
        token_boundary: false,
        closed_weights_only: false,
        label: "DeepSeek V3 tier",
        input_per_m: 0.27,
        cached_read_per_m: 0.07,
        cache_write_per_m: 0.27,
        cache_write_1h_per_m: None,
        output_per_m: 1.10,
    },
    FamilySpec {
        needles: &["qwen3-235", "qwen-235", "qwen3-max"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Qwen Flagship tier",
        input_per_m: 0.45,
        cached_read_per_m: 0.11,
        cache_write_per_m: 0.45,
        cache_write_1h_per_m: None,
        output_per_m: 1.80,
    },
    FamilySpec {
        needles: &["qwen3.5-9b", "qwen-3.5-9b"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Qwen3.5 9B Open-Weights API tier",
        input_per_m: 0.085,
        cached_read_per_m: 0.0765,
        cache_write_per_m: 0.085,
        cache_write_1h_per_m: None,
        output_per_m: 0.125,
    },
    FamilySpec {
        needles: &["qwen"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Qwen Open-Weights API tier",
        input_per_m: 0.20,
        cached_read_per_m: 0.05,
        cache_write_per_m: 0.20,
        cache_write_1h_per_m: None,
        output_per_m: 0.80,
    },
    FamilySpec {
        needles: &["kimi", "moonshot"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Moonshot Kimi API tier",
        input_per_m: 0.60,
        cached_read_per_m: 0.15,
        cache_write_per_m: 0.60,
        cache_write_1h_per_m: None,
        output_per_m: 2.50,
    },
    FamilySpec {
        needles: &["command-a", "command-r"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Cohere Command API tier",
        input_per_m: 2.50,
        cached_read_per_m: 0.625,
        cache_write_per_m: 2.50,
        cache_write_1h_per_m: None,
        output_per_m: 10.00,
    },
    FamilySpec {
        needles: &["llama-4", "llama-3.3", "llama-3.1-405", "llama"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Llama Open-Weights API tier",
        input_per_m: 0.25,
        cached_read_per_m: 0.06,
        cache_write_per_m: 0.25,
        cache_write_1h_per_m: None,
        output_per_m: 0.90,
    },
    FamilySpec {
        needles: &["mistral-large", "codestral", "mistral"],
        token_boundary: false,
        closed_weights_only: false,
        label: "Mistral API tier",
        input_per_m: 0.50,
        cached_read_per_m: 0.125,
        cache_write_per_m: 0.50,
        cache_write_1h_per_m: None,
        output_per_m: 1.50,
    },
    FamilySpec {
        needles: &["phi-4", "phi-3", "phi4", "phi3", "phi"],
        token_boundary: true,
        closed_weights_only: false,
        label: "Microsoft Phi Open-Weights API tier",
        input_per_m: 0.15,
        cached_read_per_m: 0.04,
        cache_write_per_m: 0.15,
        cache_write_1h_per_m: None,
        output_per_m: 0.60,
    },
    FamilySpec {
        needles: &["glm", "glm4"],
        token_boundary: true,
        closed_weights_only: false,
        label: "GLM Open-Weights API tier",
        input_per_m: 0.25,
        cached_read_per_m: 0.06,
        cache_write_per_m: 0.25,
        cache_write_1h_per_m: None,
        output_per_m: 1.00,
    },
    FamilySpec {
        needles: &["granite"],
        token_boundary: false,
        closed_weights_only: false,
        label: "IBM Granite Open-Weights API tier",
        input_per_m: 0.15,
        cached_read_per_m: 0.04,
        cache_write_per_m: 0.15,
        cache_write_1h_per_m: None,
        output_per_m: 0.50,
    },
    FamilySpec {
        needles: &["olmo"],
        token_boundary: false,
        closed_weights_only: false,
        label: "AI2 OLMo Open-Weights API tier",
        input_per_m: 0.15,
        cached_read_per_m: 0.04,
        cache_write_per_m: 0.15,
        cache_write_1h_per_m: None,
        output_per_m: 0.50,
    },
];

fn contains_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub(super) type BuiltinFamilyPricing = (&'static str, f64, f64, f64, Option<f64>, f64);

pub(super) fn match_builtin_family(lower: &str) -> Option<BuiltinFamilyPricing> {
    let is_hf_or_local = lower.starts_with("hf/")
        || lower.starts_with("huggingface/")
        || lower.starts_with("local/")
        || lower.starts_with("ollama/");
    let model_segment = lower.rsplit('/').next().unwrap_or(lower);

    let matches_spec = |spec: &FamilySpec, target: &str| -> bool {
        if spec.closed_weights_only && is_hf_or_local {
            return false;
        }
        spec.needles.iter().any(|n| {
            if spec.token_boundary {
                contains_token(target, n)
            } else {
                target.contains(n)
            }
        })
    };

    // Match the model segment first so Hugging Face owner slugs (e.g. `hf/studio1/qwen3-8b`)
    // never shadow the actual model family.
    for spec in FAMILIES {
        if matches_spec(spec, model_segment) {
            return Some((
                spec.label,
                spec.input_per_m,
                spec.cached_read_per_m,
                spec.cache_write_per_m,
                spec.cache_write_1h_per_m,
                spec.output_per_m,
            ));
        }
    }
    if model_segment != lower {
        for spec in FAMILIES {
            if matches_spec(spec, lower) {
                return Some((
                    spec.label,
                    spec.input_per_m,
                    spec.cached_read_per_m,
                    spec.cache_write_per_m,
                    spec.cache_write_1h_per_m,
                    spec.output_per_m,
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::match_builtin_family;
    use super::super::{resolve_market_rate, EconomicsConfig, PricingCatalogCache, RateSource};

    #[test]
    fn modern_gemini_and_openai_frontier_models_resolve_to_expected_tiers() {
        let catalog = PricingCatalogCache::default();
        let config = EconomicsConfig::default();

        let neon = resolve_market_rate("gemini-4-neon-high", &catalog, &config);
        assert_eq!(neon.source, RateSource::BuiltinFamily);
        assert_eq!(neon.matched_id, "Google Gemini Pro tier");
        assert!((neon.rate.input_per_m - 1.25).abs() < 1e-9);
        assert!((neon.rate.output_per_m - 10.00).abs() < 1e-9);

        let g31 = match_builtin_family("gemini-3.1-pro-preview")
            .expect("gemini-3.1-pro-preview should resolve to Gemini Pro tier");
        assert_eq!(g31.0, "Google Gemini Pro tier");

        let g4 = match_builtin_family("google-ai-plan/gemini-4-hydrogen")
            .expect("gemini-4-hydrogen should resolve to Gemini Pro tier");
        assert_eq!(g4.0, "Google Gemini Pro tier");

        let flash = resolve_market_rate("gemini-3-flash-preview", &catalog, &config);
        assert_eq!(flash.source, RateSource::BuiltinFamily);
        assert_eq!(flash.matched_id, "Google Gemini Flash tier");
        assert!((flash.rate.input_per_m - 0.30).abs() < 1e-9);
        assert!((flash.rate.output_per_m - 2.50).abs() < 1e-9);

        let flash_lite = match_builtin_family("gemini-3-flash-lite")
            .expect("gemini-3-flash-lite should resolve to Gemini Flash-Lite tier");
        assert_eq!(flash_lite.0, "Google Gemini Flash-Lite tier");

        let luna = resolve_market_rate("gpt-5.6-luna", &catalog, &config);
        assert_eq!(luna.source, RateSource::BuiltinFamily);
        assert_eq!(luna.matched_id, "OpenAI Frontier (GPT-5.4/6 tier)");
        assert!((luna.rate.input_per_m - 2.50).abs() < 1e-9);
        assert!((luna.rate.output_per_m - 15.00).abs() < 1e-9);

        let gpt55 = match_builtin_family("openai/gpt-5.5")
            .expect("gpt-5.5 should resolve to OpenAI Frontier tier");
        assert_eq!(gpt55.0, "OpenAI Frontier (GPT-5.4/6 tier)");
    }
}
