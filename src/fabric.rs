//! Multi-pool subscription fabric, machine-wide SQLite registry (`fabric.sqlite`),
//! passive HTTP rate-limit / clock-skew quota tracking, and model-agnostic Elastic Utility Router.

use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FABRIC_SCHEMA_VERSION: &str = "fabric-registry-v1";

/// Canonical quota pool identifier: `<vendor>:<surface>:<account_sha256_prefix>`.
/// Separates independent vendor quota buckets (e.g., `google:colab_cu:a1b2c3d4`,
/// `google:gemini_api_credits:a1b2c3d4`, `google:antigravity:a1b2c3d4`,
/// `google:gemini_web_tasks:a1b2c3d4`, `openai:chatgpt_codex_responses:e5f60718`,
/// `anthropic:claude_subscription:9a8b7c6d`, `compute:local:host01`, `compute:remote:gpu01`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct QuotaPoolId(String);

impl QuotaPoolId {
    pub fn new(vendor: &str, surface: &str, account_key: &str) -> Self {
        let v = sanitize_segment(vendor);
        let s = sanitize_segment(surface);
        let a = account_hash_prefix(account_key);
        Self(format!("{v}:{s}:{a}"))
    }

    pub fn from_raw(raw: impl Into<String>) -> Result<Self, String> {
        let s = raw.into();
        let trimmed = s.trim();
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
            return Err(format!(
                "invalid QuotaPoolId '{trimmed}': expected '<vendor>:<surface>:<account_hash>'"
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn vendor(&self) -> &str {
        self.0.split(':').next().unwrap_or("")
    }

    pub fn surface(&self) -> &str {
        self.0.split(':').nth(1).unwrap_or("")
    }

    pub fn account_hash(&self) -> &str {
        self.0.split(':').nth(2).unwrap_or("")
    }
}

impl fmt::Display for QuotaPoolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for QuotaPoolId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_raw(s)
    }
}

fn sanitize_segment(raw: &str) -> String {
    let out: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "default".to_owned()
    } else {
        out
    }
}

pub fn account_hash_prefix(account_key: &str) -> String {
    let trimmed = account_key.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..12].to_owned()
}

/// Constitutional role of a quota pool under `ai-personas-design`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConstitutionalRole {
    /// Stateless Direct Provider Wire eligible to run a persona's own 12-axis `DecisionV5` turn.
    DirectWire,
    /// Autonomous external harness executing delegated tickets and consulting personas via MCP / `ap-envelope/v1`.
    DelegatedWorkcell,
}

impl ConstitutionalRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DirectWire => "direct_wire",
            Self::DelegatedWorkcell => "delegated_workcell",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "delegated_workcell" => Self::DelegatedWorkcell,
            _ => Self::DirectWire,
        }
    }
}

/// Independent vendor surface classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PoolSurfaceKind {
    GeminiApiCredits,
    ColabCu,
    Antigravity,
    GeminiCli,
    GeminiWebTasks,
    ChatgptCodexResponses,
    CodexAcp,
    AnthropicApiKey,
    ClaudeSubscription,
    OpenCode,
    OpenRouterApi,
    PlatformApi,
    LocalLlm,
    RemoteEndpoint,
}

impl PoolSurfaceKind {
    pub fn constitutional_role(self) -> ConstitutionalRole {
        match self {
            Self::Antigravity
            | Self::GeminiCli
            | Self::GeminiWebTasks
            | Self::ClaudeSubscription
            | Self::OpenCode
            | Self::CodexAcp => ConstitutionalRole::DelegatedWorkcell,
            Self::GeminiApiCredits
            | Self::ColabCu
            | Self::ChatgptCodexResponses
            | Self::AnthropicApiKey
            | Self::OpenRouterApi
            | Self::PlatformApi
            | Self::LocalLlm
            | Self::RemoteEndpoint => ConstitutionalRole::DirectWire,
        }
    }

    pub fn surface_slug(self) -> &'static str {
        match self {
            Self::GeminiApiCredits => "gemini_api_credits",
            Self::ColabCu => "colab_cu",
            Self::Antigravity => "antigravity",
            Self::GeminiCli => "gemini_cli",
            Self::GeminiWebTasks => "gemini_web_tasks",
            Self::ChatgptCodexResponses => "chatgpt_codex_responses",
            Self::CodexAcp => "codex_acp",
            Self::AnthropicApiKey => "anthropic_api_key",
            Self::ClaudeSubscription => "claude_subscription",
            Self::OpenCode => "opencode",
            Self::OpenRouterApi => "openrouter_api",
            Self::PlatformApi => "platform_api",
            Self::LocalLlm => "local",
            Self::RemoteEndpoint => "remote",
        }
    }

    pub fn vendor_slug(self) -> &'static str {
        match self {
            Self::GeminiApiCredits
            | Self::ColabCu
            | Self::Antigravity
            | Self::GeminiCli
            | Self::GeminiWebTasks => "google",
            Self::ChatgptCodexResponses | Self::CodexAcp => "openai",
            Self::AnthropicApiKey | Self::ClaudeSubscription => "anthropic",
            Self::OpenCode => "opencode",
            Self::OpenRouterApi => "openrouter",
            Self::PlatformApi => "platform",
            Self::LocalLlm | Self::RemoteEndpoint => "compute",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "gemini_api_credits" | "gemini_api" => Some(Self::GeminiApiCredits),
            "colab_cu" | "colab" => Some(Self::ColabCu),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => Some(Self::GeminiCli),
            "gemini_web_tasks"
            | "gemini_tasks"
            | "gemini_web_chat"
            | "gemini_chat"
            | "gemini_web_notebook"
            | "gemini_notebook"
            | "gemini_web_agent"
            | "gemini_agent" => Some(Self::GeminiWebTasks),
            "chatgpt_codex_responses" | "chatgpt" => Some(Self::ChatgptCodexResponses),
            "codex_acp" | "codex-acp" | "codex" => Some(Self::CodexAcp),
            "anthropic_api_key" | "anthropic" => Some(Self::AnthropicApiKey),
            "claude_subscription" | "claude" => Some(Self::ClaudeSubscription),
            "opencode" | "opencode_acp" | "opencode-acp" => Some(Self::OpenCode),
            "openrouter_api" | "openrouter" => Some(Self::OpenRouterApi),
            "platform_api" | "platform" => Some(Self::PlatformApi),
            "local" | "local_llm" => Some(Self::LocalLlm),
            "remote" | "remote_endpoint" => Some(Self::RemoteEndpoint),
            _ => None,
        }
    }

    pub fn canonical_preference_slug(raw: &str) -> String {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "gemini_web_tasks"
            | "gemini_tasks"
            | "gemini_web_chat"
            | "gemini_chat"
            | "gemini_web_notebook"
            | "gemini_notebook"
            | "gemini_web_agent"
            | "gemini_agent"
            | "gemini" => {
                "gemini_web_tasks".to_owned()
            }
            "antigravity" | "agy" => "antigravity".to_owned(),
            "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => "gemini_cli".to_owned(),
            "claude" | "claude_subscription" => "claude_subscription".to_owned(),
            "chatgpt" | "chatgpt_codex_responses" => "chatgpt_codex_responses".to_owned(),
            "codex" | "codex_acp" | "codex-acp" => "codex_acp".to_owned(),
            "opencode" | "opencode_acp" | "opencode-acp" => "opencode".to_owned(),
            _ => Self::from_slug(&lower)
                .map(|k| k.surface_slug().to_owned())
                .unwrap_or(lower),
        }
    }

    /// Deterministic privacy classification derived from the vendor surface kind.
    pub fn privacy_tier(self) -> PrivacyTier {
        match self {
            Self::GeminiWebTasks
            | Self::Antigravity
            | Self::GeminiCli
            | Self::ClaudeSubscription
            | Self::OpenCode
            | Self::CodexAcp
            | Self::ChatgptCodexResponses => PrivacyTier::ConsumerPlan,
            Self::GeminiApiCredits
            | Self::PlatformApi
            | Self::AnthropicApiKey
            | Self::OpenRouterApi => PrivacyTier::PaidApiZeroRetention,
            Self::LocalLlm | Self::ColabCu | Self::RemoteEndpoint => PrivacyTier::SelfHostedPrivate,
        }
    }
}

/// Data-retention and privacy tier for a quota pool surface or declarative manifest.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyTier {
    ConsumerPlan,
    PaidApiZeroRetention,
    SelfHostedPrivate,
}

impl PrivacyTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConsumerPlan => "consumer_plan",
            Self::PaidApiZeroRetention => "paid_api_zero_retention",
            Self::SelfHostedPrivate => "self_hosted_private",
        }
    }

    pub fn is_confidential_safe(self) -> bool {
        !matches!(self, Self::ConsumerPlan)
    }

    pub fn from_surface_slug(surface: &str) -> Option<Self> {
        PoolSurfaceKind::from_slug(surface).map(PoolSurfaceKind::privacy_tier)
    }
}

impl FromStr for PrivacyTier {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "consumer_plan" | "consumerplan" => Ok(Self::ConsumerPlan),
            "paid_api_zero_retention" | "paidapizeroretention" => Ok(Self::PaidApiZeroRetention),
            "self_hosted_private" | "selfhostedprivate" => Ok(Self::SelfHostedPrivate),
            other => Err(format!(
                "invalid privacy_tier '{other}': expected consumer_plan, paid_api_zero_retention, or self_hosted_private"
            )),
        }
    }
}

/// Workload modality and tool capability requirement for elastic organ selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModalityAndToolNeed {
    FastPersonaAppraisal,
    DeepFrontierReasoning,
    RepoAgenticExecution,
    CloudBrowserAndCanvas,
    PrivateConfidential,
}

/// Request envelope for the Multi-Bucket Elastic Organ & Privacy Router.
#[derive(Clone, Debug)]
pub struct OrganRoutingRequest {
    pub needs: Vec<ModalityAndToolNeed>,
    pub confidential_workspace: bool,
    pub require_direct_wire: bool,
    pub require_structured_schema: bool,
    pub min_context_tokens: u64,
    pub min_headroom: f64,
    pub max_queue_depth: Option<u32>,
    pub allow_expired_cooldown: bool,
}

impl Default for OrganRoutingRequest {
    fn default() -> Self {
        Self {
            needs: Vec::new(),
            confidential_workspace: false,
            require_direct_wire: false,
            require_structured_schema: false,
            min_context_tokens: 0,
            min_headroom: 0.01,
            max_queue_depth: None,
            allow_expired_cooldown: true,
        }
    }
}

impl OrganRoutingRequest {
    pub fn is_confidential(&self) -> bool {
        self.confidential_workspace
            || self.needs.contains(&ModalityAndToolNeed::PrivateConfidential)
    }
}

#[derive(Clone, Debug)]
pub struct ScoredOrgan {
    pub pool_id: QuotaPoolId,
    pub surface: Option<PoolSurfaceKind>,
    pub privacy_tier: Option<PrivacyTier>,
    pub role: ConstitutionalRole,
    pub utility: f64,
}

/// Strictly separates bridge disconnects (502) from 429 rate limits and window exhaustion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PoolHealthState {
    Healthy,
    Disconnected {
        since_unix: u64,
        reason: String,
    },
    RateLimited {
        retry_after_unix: u64,
    },
    Exhausted {
        reset_at_unix: u64,
    },
    Unauthenticated,
}

impl PoolHealthState {
    pub fn is_routable_at(&self, now_unix: u64) -> bool {
        match self {
            Self::Healthy => true,
            Self::RateLimited { retry_after_unix } => now_unix >= *retry_after_unix,
            Self::Exhausted { reset_at_unix } => now_unix >= *reset_at_unix,
            Self::Disconnected { .. } | Self::Unauthenticated => false,
        }
    }
}

/// Probed structured-output capability mode for unknown or newly released models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    NativeJsonSchema,
    ForcedToolCarrier,
    JsonObjectOnly,
}

impl StructuredOutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeJsonSchema => "native_json_schema",
            Self::ForcedToolCarrier => "forced_tool_carrier",
            Self::JsonObjectOnly => "json_object_only",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "native_json_schema" => Self::NativeJsonSchema,
            "forced_tool_carrier" => Self::ForcedToolCarrier,
            _ => Self::JsonObjectOnly,
        }
    }
}

/// Persisted enrolled pool entry (stored in both workspace `neural.sqlite` and machine-wide `fabric.sqlite`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct EnrolledPool {
    pub pool_id: QuotaPoolId,
    pub vendor: String,
    pub surface: String,
    pub role: ConstitutionalRole,
    pub label: String,
    pub account_hint: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub plan_slug: Option<String>,
    #[serde(default)]
    pub monthly_list_usd: Option<f64>,
    #[serde(default)]
    pub included_units: Option<f64>,
    pub enabled: bool,
    pub updated_unix: u64,
}

/// Live quota window telemetry for a single pool bucket.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct QuotaWindow {
    pub pool_id: QuotaPoolId,
    pub window_name: String,
    /// Headroom fraction in `[0.0, 1.0]` (1.0 = full capacity remaining).
    pub headroom: f64,
    #[serde(default)]
    pub remaining_units: Option<f64>,
    #[serde(default)]
    pub total_units: Option<f64>,
    #[serde(default)]
    pub reset_at_unix: Option<u64>,
    /// `local_now_unix - server_http_date_unix` for RFC 7231 clock-skew correction.
    #[serde(default)]
    pub server_clock_skew_secs: i64,
    pub health: PoolHealthState,
    #[serde(default)]
    pub queue_depth: u32,
    #[serde(default = "default_ewma_ms")]
    pub ewma_latency_ms: f64,
    /// Estimated marginal cost in USD per turn (0.0 for local/remote GPUs, active OAuth subscriptions,
    /// and expiring monthly Colab CCUs / GDP API promo credits).
    #[serde(default)]
    pub marginal_usd: f64,
    pub updated_unix: u64,
}

fn default_ewma_ms() -> f64 {
    1500.0
}

/// Cached live-probed model capability keyed by `(wire_profile_id, endpoint_sha256, model_id)`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ProbedCapability {
    pub wire_profile_id: String,
    pub endpoint_sha256: String,
    pub model_id: String,
    pub structured_output_mode: StructuredOutputMode,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub supports_thinking: bool,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub is_llama_cpp: bool,
    pub probed_unix: u64,
}

/// Per-persona sustaining mind & workcell delegation routing policy.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct PersonaRoutingPolicy {
    #[serde(default)]
    pub primary_pool: Option<QuotaPoolId>,
    #[serde(default)]
    pub fallback_pools: Vec<QuotaPoolId>,
    #[serde(default)]
    pub model_selector: Option<String>,
    #[serde(default)]
    pub allowed_workcells: Vec<String>,
}

/// Hard capability requirements evaluated before Elastic Utility scoring.
#[derive(Clone, Debug, Default)]
pub struct RoutingRequirements {
    pub require_direct_wire: bool,
    pub require_structured_schema: bool,
    pub min_context_tokens: u64,
    pub confidential_only: bool,
}

/// Weights for the model-agnostic Elastic Utility Router:
/// `U(p) = w_cost / (1 + marginal_usd) + w_head * headroom + w_queue / (1 + queue_depth) + w_lat / (1 + ewma_ms / l_ref)`.
#[derive(Clone, Copy, Debug)]
pub struct UtilityWeights {
    pub w_cost: f64,
    pub w_head: f64,
    pub w_queue: f64,
    pub w_lat: f64,
    pub l_ref_ms: f64,
}

impl Default for UtilityWeights {
    fn default() -> Self {
        Self {
            w_cost: 0.40,
            w_head: 0.30,
            w_queue: 0.15,
            w_lat: 0.15,
            l_ref_ms: 2500.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PoolCandidate {
    pub pool: EnrolledPool,
    pub window: QuotaWindow,
    pub capability: Option<ProbedCapability>,
    pub is_confidential_safe: bool,
}

#[derive(Clone, Debug)]
pub struct ScoredPool {
    pub pool_id: QuotaPoolId,
    pub utility: f64,
}

/// Score a single candidate pool with the Elastic Utility function.
pub fn compute_pool_utility(window: &QuotaWindow, weights: UtilityWeights) -> f64 {
    let marginal = window.marginal_usd.max(0.0);
    let headroom = window.headroom.clamp(0.0, 1.0);
    let queue = f64::from(window.queue_depth);
    let ewma = window.ewma_latency_ms.max(1.0);
    let l_ref = weights.l_ref_ms.max(1.0);

    (weights.w_cost / (1.0 + marginal))
        + (weights.w_head * headroom)
        + (weights.w_queue / (1.0 + queue))
        + (weights.w_lat / (1.0 + (ewma / l_ref)))
}

/// Filter candidates by hard capability gates and return healthy pools ranked by descending utility.
pub fn rank_pools(
    candidates: &[PoolCandidate],
    req: &RoutingRequirements,
    weights: UtilityWeights,
    now_unix: u64,
) -> Vec<ScoredPool> {
    let mut scored: Vec<ScoredPool> = candidates
        .iter()
        .filter(|c| c.pool.enabled)
        .filter(|c| !req.require_direct_wire || c.pool.role == ConstitutionalRole::DirectWire)
        .filter(|c| !req.confidential_only || c.is_confidential_safe)
        .filter(|c| c.window.health.is_routable_at(now_unix))
        .filter(|c| {
            if let Some(cap) = &c.capability {
                if req.min_context_tokens > 0 {
                    if let Some(ctx) = cap.context_window {
                        if ctx < req.min_context_tokens {
                            return false;
                        }
                    }
                }
                if req.require_structured_schema
                    && matches!(cap.structured_output_mode, StructuredOutputMode::JsonObjectOnly)
                {
                    // Still allowed as fallback if no native schema candidate exists,
                    // unless strictly gated; we penalize slightly rather than deadlocking unknown models.
                    true
                } else {
                    true
                }
            } else {
                // Missing observations do not gate inference.
                true
            }
        })
        .map(|c| {
            let mut u = compute_pool_utility(&c.window, weights);
            if req.require_structured_schema {
                if let Some(cap) = &c.capability {
                    if cap.structured_output_mode == StructuredOutputMode::JsonObjectOnly {
                        u *= 0.85;
                    }
                }
            }
            ScoredPool {
                pool_id: c.pool.pool_id.clone(),
                utility: u,
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        b.utility
            .partial_cmp(&a.utility)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pool_id.cmp(&b.pool_id))
    });
    scored
}

/// Parsed passive telemetry update from any HTTP response (200/429/502/503) with zero extra LLM probes.
#[derive(Clone, Debug, Default)]
pub struct PassiveQuotaObservation {
    pub health: Option<PoolHealthState>,
    pub headroom: Option<f64>,
    pub remaining_units: Option<f64>,
    pub total_units: Option<f64>,
    pub reset_at_unix: Option<u64>,
    pub server_clock_skew_secs: i64,
}

/// Parse HTTP response headers (`Date`, `Retry-After`, `x-ratelimit-*`, `anthropic-ratelimit-*`)
/// and optional 429 JSON error body (`retryDelay`, `reset_at`) into a clock-skew-corrected observation.
pub fn parse_passive_quota_observation(
    status: u16,
    headers: &BTreeMap<String, String>,
    body_text: Option<&str>,
    local_now_unix: u64,
) -> PassiveQuotaObservation {
    let get_ci = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };

    let server_date_unix = get_ci("date").and_then(parse_imf_fixdate_unix);
    let skew = server_date_unix
        .map(|srv| local_now_unix as i64 - srv as i64)
        .unwrap_or(0);

    let mut obs = PassiveQuotaObservation {
        server_clock_skew_secs: skew,
        ..Default::default()
    };

    let remaining = get_ci("x-ratelimit-remaining-requests")
        .or_else(|| get_ci("x-ratelimit-remaining-tokens"))
        .or_else(|| get_ci("anthropic-ratelimit-requests-remaining"))
        .and_then(|v| v.parse::<f64>().ok());
    let limit = get_ci("x-ratelimit-limit-requests")
        .or_else(|| get_ci("x-ratelimit-limit-tokens"))
        .or_else(|| get_ci("anthropic-ratelimit-requests-limit"))
        .and_then(|v| v.parse::<f64>().ok());

    obs.remaining_units = remaining;
    obs.total_units = limit;
    if let (Some(rem), Some(lim)) = (remaining, limit) {
        if lim > 0.0 {
            obs.headroom = Some((rem / lim).clamp(0.0, 1.0));
        }
    }

    let retry_after_unix = get_ci("retry-after").and_then(|raw| {
        if let Ok(secs) = raw.parse::<u64>() {
            Some(local_now_unix.saturating_add(secs))
        } else {
            parse_imf_fixdate_unix(raw).map(|srv_ts| apply_skew(srv_ts, skew))
        }
    });

    let reset_header_unix = get_ci("x-ratelimit-reset-requests")
        .or_else(|| get_ci("x-ratelimit-reset-tokens"))
        .or_else(|| get_ci("anthropic-ratelimit-requests-reset"))
        .and_then(|raw| parse_duration_or_unix(raw, local_now_unix, skew));

    let body_retry_unix = body_text.and_then(|txt| parse_body_retry_unix(txt, local_now_unix, skew));

    obs.reset_at_unix = retry_after_unix.or(reset_header_unix).or(body_retry_unix);

    obs.health = match status {
        200..=299 => Some(PoolHealthState::Healthy),
        401 | 403 => Some(PoolHealthState::Unauthenticated),
        429 => {
            let until = obs
                .reset_at_unix
                .unwrap_or_else(|| local_now_unix.saturating_add(60));
            if obs.remaining_units.is_some_and(|r| r <= 0.0) {
                Some(PoolHealthState::Exhausted {
                    reset_at_unix: until,
                })
            } else {
                Some(PoolHealthState::RateLimited {
                    retry_after_unix: until,
                })
            }
        }
        502 | 503 | 504 => Some(PoolHealthState::Disconnected {
            since_unix: local_now_unix,
            reason: format!("HTTP {status}"),
        }),
        _ => None,
    };

    obs
}

fn apply_skew(server_unix: u64, skew_secs: i64) -> u64 {
    if skew_secs >= 0 {
        server_unix.saturating_add(skew_secs as u64)
    } else {
        server_unix.saturating_sub(skew_secs.unsigned_abs())
    }
}

fn parse_duration_or_unix(raw: &str, local_now_unix: u64, skew: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<u64>() {
        if n > 1_000_000_000 {
            return Some(apply_skew(n, skew));
        }
        return Some(local_now_unix.saturating_add(n));
    }
    if let Some(secs) = parse_compact_duration_secs(trimmed) {
        return Some(local_now_unix.saturating_add(secs));
    }
    None
}

fn parse_compact_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        let v = ms.trim().parse::<f64>().ok()?;
        return Some((v / 1000.0).ceil().max(1.0) as u64);
    }
    if let Some(sec) = s.strip_suffix('s') {
        if let Ok(v) = sec.trim().parse::<f64>() {
            return Some(v.ceil().max(1.0) as u64);
        }
    }
    let mut total = 0u64;
    let mut num = String::new();
    let mut matched = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else if !num.is_empty() {
            let val: u64 = num.parse().ok()?;
            num.clear();
            match ch {
                'h' | 'H' => {
                    total = total.saturating_add(val.saturating_mul(3600));
                    matched = true;
                }
                'm' | 'M' => {
                    total = total.saturating_add(val.saturating_mul(60));
                    matched = true;
                }
                's' | 'S' => {
                    total = total.saturating_add(val);
                    matched = true;
                }
                _ => return None,
            }
        }
    }
    matched.then_some(total)
}

fn parse_body_retry_unix(body: &str, local_now_unix: u64, skew: i64) -> Option<u64> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    if let Some(ts) = val.pointer("/error/reset_at").and_then(|v| v.as_u64()) {
        return Some(apply_skew(ts, skew));
    }
    if let Some(details) = val.pointer("/error/details").and_then(|v| v.as_array()) {
        for item in details {
            if let Some(delay) = item.get("retryDelay").and_then(|v| v.as_str()) {
                if let Some(secs) = parse_compact_duration_secs(delay) {
                    return Some(local_now_unix.saturating_add(secs));
                }
            }
        }
    }
    if let Some(delay) = val.pointer("/error/retryDelay").and_then(|v| v.as_str()) {
        if let Some(secs) = parse_compact_duration_secs(delay) {
            return Some(local_now_unix.saturating_add(secs));
        }
    }
    None
}

/// Parse an RFC 7231 IMF-fixdate (e.g., `Mon, 21 Dec 2026 19:37:47 GMT`) into UTC unix seconds.
pub fn parse_imf_fixdate_unix(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let min: u64 = hms[1].parse().ok()?;
    let sec: u64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + min * 60 + sec)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Default machine-wide fabric registry path: `~/.local/share/ai-personas/fabric.sqlite`
/// (with `AI_PERSONAS_FABRIC_DB`, `XDG_DATA_HOME`, `LOCALAPPDATA` on Windows, `platform::home_dir()`, and `temp_dir()` fallbacks).
pub fn default_fabric_registry_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("AI_PERSONAS_FABRIC_DB") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                return Some(p.join("ai-personas/fabric.sqlite"));
            }
        }
    }
    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(local_app_data.join("ai-personas/fabric.sqlite"));
    }
    if let Some(home) = crate::platform::home_dir() {
        return Some(home.join(".local/share/ai-personas/fabric.sqlite"));
    }
    Some(std::env::temp_dir().join("ai-personas/fabric.sqlite"))
}

/// Machine-wide SQLite registry (`fabric.sqlite`) sharing enrolled subscriptions,
/// quota windows, and probed model capabilities across all workspaces.
pub struct FabricRegistry {
    pub path: PathBuf,
    pub db: Connection,
}

impl FabricRegistry {
    pub fn open_default() -> Result<Self, String> {
        let path = default_fabric_registry_path()
            .ok_or_else(|| "cannot resolve HOME or XDG_DATA_HOME for fabric.sqlite".to_owned())?;
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            crate::platform::create_private_dir_all(parent)
                .map_err(|e| format!("failed to create fabric dir {}: {e}", parent.display()))?;
        }
        let db = Connection::open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        db.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(|e| format!("busy_timeout failed: {e}"))?;
        let journal_mode: Option<String> = db
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .ok();
        let active_wal = journal_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("wal"));
        if !active_wal {
            let _: Option<String> = db
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .ok();
        }
        let sync_pragma = if active_wal {
            "PRAGMA synchronous = NORMAL;"
        } else {
            "PRAGMA synchronous = FULL;"
        };
        db.execute_batch(sync_pragma)
            .map_err(|e| format!("failed to set synchronous pragma: {e}"))?;
        db.execute_batch(
            "PRAGMA trusted_schema = OFF;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS fabric_metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT OR IGNORE INTO fabric_metadata(key, value) VALUES('format', 'fabric-registry-v1');
             CREATE TABLE IF NOT EXISTS enrolled_pools(
                 pool_id TEXT PRIMARY KEY,
                 vendor TEXT NOT NULL,
                 surface TEXT NOT NULL,
                 role TEXT NOT NULL,
                 label TEXT NOT NULL,
                 account_hint TEXT NOT NULL,
                 endpoint TEXT,
                 default_model TEXT,
                 plan_slug TEXT,
                 monthly_list_usd REAL,
                 included_units REAL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 updated_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS quota_windows(
                 pool_id TEXT NOT NULL REFERENCES enrolled_pools(pool_id) ON DELETE CASCADE,
                 window_name TEXT NOT NULL,
                 headroom REAL NOT NULL,
                 remaining_units REAL,
                 total_units REAL,
                 reset_at_unix INTEGER,
                 server_clock_skew_secs INTEGER NOT NULL DEFAULT 0,
                 health_json TEXT NOT NULL,
                 queue_depth INTEGER NOT NULL DEFAULT 0,
                 ewma_latency_ms REAL NOT NULL DEFAULT 1500.0,
                 marginal_usd REAL NOT NULL DEFAULT 0.0,
                 updated_unix INTEGER NOT NULL,
                 PRIMARY KEY(pool_id, window_name)
             );
             CREATE TABLE IF NOT EXISTS probed_capabilities(
                 wire_profile_id TEXT NOT NULL,
                 endpoint_sha256 TEXT NOT NULL,
                 model_id TEXT NOT NULL,
                 structured_output_mode TEXT NOT NULL,
                 context_window INTEGER,
                 max_output_tokens INTEGER,
                 supports_thinking INTEGER NOT NULL DEFAULT 0,
                 supports_vision INTEGER NOT NULL DEFAULT 0,
                 is_llama_cpp INTEGER NOT NULL DEFAULT 0,
                 probed_unix INTEGER NOT NULL,
                 PRIMARY KEY(wire_profile_id, endpoint_sha256, model_id)
             );
             CREATE TABLE IF NOT EXISTS surface_preferences(
                 surface TEXT PRIMARY KEY,
                 enabled INTEGER NOT NULL,
                 updated_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS surface_model_preferences(
                 surface TEXT PRIMARY KEY,
                 model TEXT NOT NULL,
                 updated_unix INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("failed to initialize fabric.sqlite schema: {e}"))?;

        Ok(Self {
            path: path.to_path_buf(),
            db,
        })
    }

    pub fn upsert_pool(&self, pool: &EnrolledPool) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO enrolled_pools(
                    pool_id, vendor, surface, role, label, account_hint, endpoint,
                    default_model, plan_slug, monthly_list_usd, included_units, enabled, updated_unix
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                 ON CONFLICT(pool_id) DO UPDATE SET
                    vendor=excluded.vendor,
                    surface=excluded.surface,
                    role=excluded.role,
                    label=excluded.label,
                    account_hint=excluded.account_hint,
                    endpoint=excluded.endpoint,
                    default_model=excluded.default_model,
                    plan_slug=excluded.plan_slug,
                    monthly_list_usd=excluded.monthly_list_usd,
                    included_units=excluded.included_units,
                    enabled=excluded.enabled,
                    updated_unix=excluded.updated_unix",
                params![
                    pool.pool_id.as_str(),
                    pool.vendor,
                    pool.surface,
                    pool.role.as_str(),
                    pool.label,
                    pool.account_hint,
                    pool.endpoint,
                    pool.default_model,
                    pool.plan_slug,
                    pool.monthly_list_usd,
                    pool.included_units,
                    if pool.enabled { 1i64 } else { 0i64 },
                    pool.updated_unix as i64,
                ],
            )
            .map_err(|e| format!("upsert_pool failed: {e}"))?;
        self.seed_default_quota_window_if_none(pool)?;
        Ok(())
    }

    pub fn upsert_discovered_pool(&self, pool: &EnrolledPool) -> Result<(), String> {
        let initial_enabled = if pool.enabled && !self.is_surface_explicitly_disabled(&pool.surface)
        {
            1i64
        } else {
            0i64
        };
        let preferred_model = self
            .preferred_surface_model(&pool.surface)
            .or_else(|| pool.default_model.clone());
        self.db
            .execute(
                "INSERT INTO enrolled_pools(
                    pool_id, vendor, surface, role, label, account_hint, endpoint,
                    default_model, plan_slug, monthly_list_usd, included_units, enabled, updated_unix
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                 ON CONFLICT(pool_id) DO UPDATE SET
                    vendor=excluded.vendor,
                    surface=excluded.surface,
                    role=excluded.role,
                    label=excluded.label,
                    account_hint=excluded.account_hint,
                    endpoint=COALESCE(excluded.endpoint, enrolled_pools.endpoint),
                    default_model=COALESCE(excluded.default_model, enrolled_pools.default_model),
                    plan_slug=COALESCE(excluded.plan_slug, enrolled_pools.plan_slug),
                    monthly_list_usd=COALESCE(excluded.monthly_list_usd, enrolled_pools.monthly_list_usd),
                    included_units=COALESCE(excluded.included_units, enrolled_pools.included_units),
                    updated_unix=excluded.updated_unix",
                params![
                    pool.pool_id.as_str(),
                    pool.vendor,
                    pool.surface,
                    pool.role.as_str(),
                    pool.label,
                    pool.account_hint,
                    pool.endpoint,
                    preferred_model,
                    pool.plan_slug,
                    pool.monthly_list_usd,
                    pool.included_units,
                    initial_enabled,
                    pool.updated_unix as i64,
                ],
            )
            .map_err(|e| format!("upsert_discovered_pool failed: {e}"))?;
        Ok(())
    }

    pub fn preferred_surface_model(&self, surface: &str) -> Option<String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(surface);
        self.db
            .query_row(
                "SELECT model FROM surface_model_preferences WHERE surface=?1",
                params![canon],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub fn set_surface_default_model(
        &self,
        surface: &str,
        model: Option<&str>,
    ) -> Result<usize, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(surface);
        let raw = surface.trim().to_ascii_lowercase();
        let now_ts = now_unix_secs() as i64;
        let clean = model.map(str::trim).filter(|s| !s.is_empty());
        if let Some(m) = clean {
            self.db
                .execute(
                    "INSERT INTO surface_model_preferences(surface, model, updated_unix)
                     VALUES(?1, ?2, ?3)
                     ON CONFLICT(surface) DO UPDATE SET
                        model=excluded.model,
                        updated_unix=excluded.updated_unix",
                    params![canon, m, now_ts],
                )
                .map_err(|e| format!("set_surface_default_model preference failed: {e}"))?;
        } else {
            let _ = self.db.execute(
                "DELETE FROM surface_model_preferences WHERE surface=?1",
                params![canon],
            );
        }
        let updated = self
            .db
            .execute(
                "UPDATE enrolled_pools SET default_model=?2, updated_unix=?3 WHERE surface=?1 OR surface=?4",
                params![raw, clean, now_ts, canon],
            )
            .map_err(|e| format!("set_surface_default_model failed: {e}"))?;
        Ok(updated)
    }

    pub fn list_quota_windows(&self) -> Result<Vec<QuotaWindow>, String> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT pool_id, window_name, headroom, remaining_units, total_units,
                        reset_at_unix, server_clock_skew_secs, health_json, queue_depth,
                        ewma_latency_ms, marginal_usd, updated_unix
                 FROM quota_windows ORDER BY pool_id, window_name",
            )
            .map_err(|e| format!("list_quota_windows prepare failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let raw_id: String = row.get(0)?;
                let health_raw: String = row.get(7)?;
                let health = serde_json::from_str::<PoolHealthState>(&health_raw)
                    .unwrap_or(PoolHealthState::Healthy);
                let reset: Option<i64> = row.get(5)?;
                let queue_depth: i64 = row.get(8)?;
                let updated: i64 = row.get(11)?;
                Ok(QuotaWindow {
                    pool_id: QuotaPoolId::from_raw(raw_id)
                        .unwrap_or_else(|_| QuotaPoolId::new("unknown", "unknown", "default")),
                    window_name: row.get(1)?,
                    headroom: row.get(2)?,
                    remaining_units: row.get(3)?,
                    total_units: row.get(4)?,
                    reset_at_unix: reset.map(|v| v.max(0) as u64),
                    server_clock_skew_secs: row.get(6)?,
                    health,
                    queue_depth: queue_depth.max(0) as u32,
                    ewma_latency_ms: row.get(9)?,
                    marginal_usd: row.get(10)?,
                    updated_unix: updated.max(0) as u64,
                })
            })
            .map_err(|e| format!("list_quota_windows query failed: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("list_quota_windows row failed: {e}"))?);
        }
        Ok(out)
    }

    pub fn set_surface_enabled(&self, surface: &str, enabled: bool) -> Result<usize, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(surface);
        let raw = surface.trim().to_ascii_lowercase();
        let now_ts = now_unix_secs() as i64;
        let enabled_i = if enabled { 1i64 } else { 0i64 };
        self.db
            .execute(
                "INSERT INTO surface_preferences(surface, enabled, updated_unix)
                 VALUES(?1, ?2, ?3)
                 ON CONFLICT(surface) DO UPDATE SET
                    enabled=excluded.enabled,
                    updated_unix=excluded.updated_unix",
                params![canon, enabled_i, now_ts],
            )
            .map_err(|e| format!("set_surface_enabled preference failed: {e}"))?;
        let updated = self
            .db
            .execute(
                "UPDATE enrolled_pools SET enabled=?2, updated_unix=?3 WHERE surface=?1 OR surface=?4",
                params![raw, enabled_i, now_ts, canon],
            )
            .map_err(|e| format!("set_surface_enabled failed: {e}"))?;
        Ok(updated)
    }

    /// Returns `true` when `surface` has been explicitly unselected via Studio preferences
    /// or when one or more enrolled pools exist for `surface` and every one is disabled (`enabled = 0`).
    pub fn is_surface_explicitly_disabled(&self, surface: &str) -> bool {
        let canon = PoolSurfaceKind::canonical_preference_slug(surface);
        let raw = surface.trim().to_ascii_lowercase();
        if let Ok(Some(pref)) = self
            .db
            .query_row(
                "SELECT enabled FROM surface_preferences WHERE surface=?1",
                params![canon],
                |r| r.get::<_, i64>(0),
            )
            .optional()
        {
            return pref == 0;
        }
        let Ok((total, active)) = self.db.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN enabled != 0 THEN 1 ELSE 0 END), 0)
             FROM enrolled_pools WHERE surface=?1 OR surface=?2",
            params![raw, canon],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ) else {
            return false;
        };
        total > 0 && active == 0
    }

    /// Non-destructively seed a default quota window on discovery so existing active 429 cooldowns,
    /// queue depth, or EWMA latency are preserved across refreshes.
    pub fn seed_quota_window_if_absent(&self, window: &QuotaWindow) -> Result<(), String> {
        let health_json = serde_json::to_string(&window.health)
            .map_err(|e| format!("serialize health failed: {e}"))?;
        self.db
            .execute(
                "INSERT OR IGNORE INTO quota_windows(
                    pool_id, window_name, headroom, remaining_units, total_units,
                    reset_at_unix, server_clock_skew_secs, health_json,
                    queue_depth, ewma_latency_ms, marginal_usd, updated_unix
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    window.pool_id.as_str(),
                    window.window_name,
                    window.headroom,
                    window.remaining_units,
                    window.total_units,
                    window.reset_at_unix.map(|v| v as i64),
                    window.server_clock_skew_secs,
                    health_json,
                    window.queue_depth as i64,
                    window.ewma_latency_ms,
                    window.marginal_usd,
                    window.updated_unix as i64,
                ],
            )
            .map_err(|e| format!("seed_quota_window_if_absent failed: {e}"))?;
        Ok(())
    }

    pub fn list_pools(&self) -> Result<Vec<EnrolledPool>, String> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT pool_id, vendor, surface, role, label, account_hint, endpoint,
                        default_model, plan_slug, monthly_list_usd, included_units, enabled, updated_unix
                 FROM enrolled_pools ORDER BY vendor, surface, pool_id",
            )
            .map_err(|e| format!("list_pools prepare failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let raw_id: String = row.get(0)?;
                let role_str: String = row.get(3)?;
                let enabled_i: i64 = row.get(11)?;
                let updated: i64 = row.get(12)?;
                Ok(EnrolledPool {
                    pool_id: QuotaPoolId::from_raw(raw_id)
                        .unwrap_or_else(|_| QuotaPoolId::new("unknown", "unknown", "default")),
                    vendor: row.get(1)?,
                    surface: row.get(2)?,
                    role: ConstitutionalRole::from_db_str(&role_str),
                    label: row.get(4)?,
                    account_hint: row.get(5)?,
                    endpoint: row.get(6)?,
                    default_model: row.get(7)?,
                    plan_slug: row.get(8)?,
                    monthly_list_usd: row.get(9)?,
                    included_units: row.get(10)?,
                    enabled: enabled_i != 0,
                    updated_unix: updated.max(0) as u64,
                })
            })
            .map_err(|e| format!("list_pools query failed: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("list_pools row failed: {e}"))?);
        }
        Ok(out)
    }

    pub fn upsert_quota_window(&self, win: &QuotaWindow) -> Result<(), String> {
        let health_json = serde_json::to_string(&win.health)
            .map_err(|e| format!("serialize PoolHealthState failed: {e}"))?;
        self.db
            .execute(
                "INSERT INTO quota_windows(
                    pool_id, window_name, headroom, remaining_units, total_units, reset_at_unix,
                    server_clock_skew_secs, health_json, queue_depth, ewma_latency_ms, marginal_usd, updated_unix
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(pool_id, window_name) DO UPDATE SET
                    headroom=excluded.headroom,
                    remaining_units=excluded.remaining_units,
                    total_units=excluded.total_units,
                    reset_at_unix=excluded.reset_at_unix,
                    server_clock_skew_secs=excluded.server_clock_skew_secs,
                    health_json=excluded.health_json,
                    queue_depth=excluded.queue_depth,
                    ewma_latency_ms=excluded.ewma_latency_ms,
                    marginal_usd=excluded.marginal_usd,
                    updated_unix=excluded.updated_unix",
                params![
                    win.pool_id.as_str(),
                    win.window_name,
                    win.headroom,
                    win.remaining_units,
                    win.total_units,
                    win.reset_at_unix.map(|v| v as i64),
                    win.server_clock_skew_secs,
                    health_json,
                    i64::from(win.queue_depth),
                    win.ewma_latency_ms,
                    win.marginal_usd,
                    win.updated_unix as i64,
                ],
            )
            .map_err(|e| format!("upsert_quota_window failed: {e}"))?;
        Ok(())
    }

    pub fn get_probed_capability(
        &self,
        wire_profile_id: &str,
        endpoint_sha256: &str,
        model_id: &str,
    ) -> Result<Option<ProbedCapability>, String> {
        self.db
            .query_row(
                "SELECT structured_output_mode, context_window, max_output_tokens,
                        supports_thinking, supports_vision, is_llama_cpp, probed_unix
                 FROM probed_capabilities
                 WHERE wire_profile_id=?1 AND endpoint_sha256=?2 AND model_id=?3",
                params![wire_profile_id, endpoint_sha256, model_id],
                |row| {
                    let mode_s: String = row.get(0)?;
                    let ctx: Option<i64> = row.get(1)?;
                    let max_out: Option<i64> = row.get(2)?;
                    let thinking: i64 = row.get(3)?;
                    let vision: i64 = row.get(4)?;
                    let llama: i64 = row.get(5)?;
                    let probed: i64 = row.get(6)?;
                    Ok(ProbedCapability {
                        wire_profile_id: wire_profile_id.to_owned(),
                        endpoint_sha256: endpoint_sha256.to_owned(),
                        model_id: model_id.to_owned(),
                        structured_output_mode: StructuredOutputMode::from_db_str(&mode_s),
                        context_window: ctx.map(|v| v.max(0) as u64),
                        max_output_tokens: max_out.map(|v| v.max(0) as u64),
                        supports_thinking: thinking != 0,
                        supports_vision: vision != 0,
                        is_llama_cpp: llama != 0,
                        probed_unix: probed.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("get_probed_capability failed: {e}"))
    }

    pub fn upsert_probed_capability(&self, cap: &ProbedCapability) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO probed_capabilities(
                    wire_profile_id, endpoint_sha256, model_id, structured_output_mode,
                    context_window, max_output_tokens, supports_thinking, supports_vision,
                    is_llama_cpp, probed_unix
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(wire_profile_id, endpoint_sha256, model_id) DO UPDATE SET
                    structured_output_mode=excluded.structured_output_mode,
                    context_window=excluded.context_window,
                    max_output_tokens=excluded.max_output_tokens,
                    supports_thinking=excluded.supports_thinking,
                    supports_vision=excluded.supports_vision,
                    is_llama_cpp=excluded.is_llama_cpp,
                    probed_unix=excluded.probed_unix",
                params![
                    cap.wire_profile_id,
                    cap.endpoint_sha256,
                    cap.model_id,
                    cap.structured_output_mode.as_str(),
                    cap.context_window.map(|v| v as i64),
                    cap.max_output_tokens.map(|v| v as i64),
                    if cap.supports_thinking { 1i64 } else { 0i64 },
                    if cap.supports_vision { 1i64 } else { 0i64 },
                    if cap.is_llama_cpp { 1i64 } else { 0i64 },
                    cap.probed_unix as i64,
                ],
            )
            .map_err(|e| format!("upsert_probed_capability failed: {e}"))?;
        Ok(())
    }

    /// Seed a default healthy quota window for `pool` only when no quota window exists
    /// for that `pool_id` yet, preserving any existing telemetry or cooldown state.
    pub fn seed_default_quota_window_if_none(&self, pool: &EnrolledPool) -> Result<(), String> {
        let existing: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM quota_windows WHERE pool_id=?1",
                params![pool.pool_id.as_str()],
                |r| r.get(0),
            )
            .map_err(|e| format!("check quota_windows failed: {e}"))?;
        if existing > 0 {
            return Ok(());
        }
        let window_name = if pool.surface.trim().is_empty() {
            "primary".to_owned()
        } else {
            pool.surface.clone()
        };
        let window = QuotaWindow {
            pool_id: pool.pool_id.clone(),
            window_name,
            headroom: 1.0,
            remaining_units: pool.included_units,
            total_units: pool.included_units,
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: pool.updated_unix,
        };
        self.seed_quota_window_if_absent(&window)
    }

    /// Load declarative provider manifests from `dir` (or `default_declarative_manifests_dir()`)
    /// and upsert them into `enrolled_pools` in `fabric.sqlite`, seeding a default healthy
    /// `QuotaWindow` when none exists yet for that pool.
    pub fn sync_declarative_manifests(&self, dir: Option<&Path>) -> Result<usize, String> {
        let manifests = load_declarative_manifests(dir)?;
        let now = now_unix_secs();
        for manifest in &manifests {
            let pool = manifest.to_enrolled_pool(now);
            self.upsert_discovered_pool(&pool)?;
            self.seed_default_quota_window_if_none(&pool)?;
        }
        Ok(manifests.len())
    }
}

fn modality_affinity_multiplier(
    surface: Option<PoolSurfaceKind>,
    role: ConstitutionalRole,
    cap: Option<&ProbedCapability>,
    needs: &[ModalityAndToolNeed],
    is_confidential: bool,
) -> f64 {
    let mut mult = 1.0;
    for need in needs {
        match need {
            ModalityAndToolNeed::FastPersonaAppraisal => {
                if role == ConstitutionalRole::DirectWire {
                    mult *= 1.15;
                }
            }
            ModalityAndToolNeed::DeepFrontierReasoning => {
                if cap.is_some_and(|c| c.supports_thinking) {
                    mult *= 1.25;
                }
                if matches!(
                    surface,
                    Some(
                        PoolSurfaceKind::AnthropicApiKey
                            | PoolSurfaceKind::GeminiApiCredits
                            | PoolSurfaceKind::ClaudeSubscription
                            | PoolSurfaceKind::OpenRouterApi
                            | PoolSurfaceKind::ChatgptCodexResponses
                    )
                ) {
                    mult *= 1.10;
                }
            }
            ModalityAndToolNeed::RepoAgenticExecution => {
                if matches!(
                    surface,
                    Some(
                        PoolSurfaceKind::Antigravity
                            | PoolSurfaceKind::GeminiCli
                            | PoolSurfaceKind::OpenCode
                            | PoolSurfaceKind::CodexAcp
                            | PoolSurfaceKind::ClaudeSubscription
                            | PoolSurfaceKind::ChatgptCodexResponses
                            | PoolSurfaceKind::AnthropicApiKey
                            | PoolSurfaceKind::GeminiApiCredits
                    )
                ) {
                    mult *= 1.20;
                }
            }
            ModalityAndToolNeed::CloudBrowserAndCanvas => {
                if matches!(
                    surface,
                    Some(PoolSurfaceKind::GeminiWebTasks | PoolSurfaceKind::Antigravity)
                ) {
                    mult *= 1.30;
                } else {
                    mult *= 0.85;
                }
            }
            ModalityAndToolNeed::PrivateConfidential => {
                if is_confidential
                    && surface.map(PoolSurfaceKind::privacy_tier)
                        == Some(PrivacyTier::SelfHostedPrivate)
                {
                    mult *= 1.05;
                }
            }
        }
    }
    mult
}

/// Resolve a pool's effective privacy tier as the most restrictive (minimum) of
/// the surface's intrinsic privacy tier and any persisted `plan_slug` override,
/// ensuring a `ConsumerPlan` surface can never be promoted to a higher tier.
fn effective_privacy_tier(pool: &EnrolledPool) -> Option<PrivacyTier> {
    let surface_tier = PoolSurfaceKind::from_slug(&pool.surface).map(PoolSurfaceKind::privacy_tier);
    let plan_tier = pool
        .plan_slug
        .as_deref()
        .and_then(|s| PrivacyTier::from_str(s).ok());
    match (surface_tier, plan_tier) {
        (Some(s), Some(p)) => Some(s.min(p)),
        (Some(s), None) => Some(s),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// Filter candidates by privacy tier, health/cooldown state, concurrency headroom, and
/// modality/context gates, returning eligible pools ranked by descending utility.
pub fn rank_pools_for_needs(
    candidates: &[PoolCandidate],
    req: &OrganRoutingRequest,
    weights: UtilityWeights,
    now_unix: u64,
) -> Vec<ScoredOrgan> {
    let is_confidential = req.is_confidential();
    let min_headroom = req.min_headroom.clamp(0.0, 1.0);

    let mut scored: Vec<ScoredOrgan> = candidates
        .iter()
        .filter(|c| c.pool.enabled)
        .filter(|c| !req.require_direct_wire || c.pool.role == ConstitutionalRole::DirectWire)
        .filter(|c| {
            if req.allow_expired_cooldown {
                c.window.health.is_routable_at(now_unix)
            } else {
                matches!(c.window.health, PoolHealthState::Healthy)
            }
        })
        .filter(|c| c.window.headroom >= min_headroom)
        .filter(|c| req.max_queue_depth.is_none_or(|max_q| c.window.queue_depth <= max_q))
        .filter(|c| {
            if !is_confidential {
                return true;
            }
            let tier = effective_privacy_tier(&c.pool);
            matches!(
                tier,
                Some(PrivacyTier::PaidApiZeroRetention | PrivacyTier::SelfHostedPrivate)
            ) && c.is_confidential_safe
        })
        .filter(|c| {
            if req.min_context_tokens == 0 {
                return true;
            }
            if let Some(cap) = &c.capability {
                if let Some(ctx) = cap.context_window {
                    return ctx >= req.min_context_tokens;
                }
            }
            true
        })
        .map(|c| {
            let surface = PoolSurfaceKind::from_slug(&c.pool.surface);
            let privacy_tier = effective_privacy_tier(&c.pool);
            let mut u = compute_pool_utility(&c.window, weights);
            u *= modality_affinity_multiplier(
                surface,
                c.pool.role,
                c.capability.as_ref(),
                &req.needs,
                is_confidential,
            );
            if req.require_structured_schema {
                if let Some(cap) = &c.capability {
                    if cap.structured_output_mode == StructuredOutputMode::JsonObjectOnly {
                        u *= 0.85;
                    }
                }
            }
            ScoredOrgan {
                pool_id: c.pool.pool_id.clone(),
                surface,
                privacy_tier,
                role: c.pool.role,
                utility: u,
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        b.utility
            .partial_cmp(&a.utility)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pool_id.cmp(&b.pool_id))
    });
    scored
}

pub fn select_best_pool_for_needs(
    candidates: &[PoolCandidate],
    req: &OrganRoutingRequest,
    weights: UtilityWeights,
    now_unix: u64,
) -> Option<ScoredOrgan> {
    rank_pools_for_needs(candidates, req, weights, now_unix)
        .into_iter()
        .next()
}

pub fn select_best_organ(
    candidates: &[PoolCandidate],
    req: &OrganRoutingRequest,
    now_unix: u64,
) -> Option<ScoredOrgan> {
    select_best_pool_for_needs(candidates, req, UtilityWeights::default(), now_unix)
}

/// Failover broker persisting HTTP 429 rate-limit cooldowns into `fabric.sqlite`
/// and immediately selecting the next highest-utility healthy organ.
pub struct FabricFailoverBroker<'a> {
    pub registry: &'a FabricRegistry,
}

impl<'a> FabricFailoverBroker<'a> {
    pub fn new(registry: &'a FabricRegistry) -> Self {
        Self { registry }
    }

    pub fn record_429_and_select_next(
        &self,
        failed_pool_id: &QuotaPoolId,
        retry_after_secs: u64,
        candidates: &[PoolCandidate],
        req: &OrganRoutingRequest,
        now_unix: u64,
    ) -> Result<Option<ScoredOrgan>, String> {
        let retry_after_unix = now_unix.saturating_add(retry_after_secs);
        let mut failed_window = candidates
            .iter()
            .find(|c| &c.pool.pool_id == failed_pool_id)
            .map(|c| c.window.clone())
            .unwrap_or_else(|| QuotaWindow {
                pool_id: failed_pool_id.clone(),
                window_name: "primary".to_owned(),
                headroom: 0.0,
                remaining_units: None,
                total_units: None,
                reset_at_unix: Some(retry_after_unix),
                server_clock_skew_secs: 0,
                health: PoolHealthState::RateLimited { retry_after_unix },
                queue_depth: 0,
                ewma_latency_ms: default_ewma_ms(),
                marginal_usd: 0.0,
                updated_unix: now_unix,
            });
        failed_window.health = PoolHealthState::RateLimited { retry_after_unix };
        failed_window.reset_at_unix = Some(retry_after_unix);
        failed_window.updated_unix = now_unix;
        self.registry.upsert_quota_window(&failed_window)?;

        let remaining: Vec<PoolCandidate> = candidates
            .iter()
            .filter(|c| &c.pool.pool_id != failed_pool_id)
            .cloned()
            .collect();
        Ok(select_best_organ(&remaining, req, now_unix))
    }
}

pub fn sync_colab_cu_to_fabric_registry_in(
    registry: &FabricRegistry,
    account: &str,
    balance_cu: f64,
    burn_rate_hourly: Option<f64>,
    healthy: bool,
    now_unix: u64,
) -> Result<QuotaPoolId, String> {
    let surface = PoolSurfaceKind::ColabCu;
    let pool_id = QuotaPoolId::new(surface.vendor_slug(), surface.surface_slug(), account);
    let account_hint = if account.trim().is_empty() {
        "default".to_owned()
    } else {
        account.trim().to_owned()
    };
    let clean_balance = if balance_cu.is_finite() { balance_cu.max(0.0) } else { 0.0 };
    let headroom = if clean_balance <= 0.0 {
        0.0
    } else if let Some(rate) = burn_rate_hourly.filter(|r| r.is_finite() && *r > 0.0) {
        ((clean_balance / rate) / 10.0).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let health = if !healthy {
        PoolHealthState::Disconnected {
            since_unix: now_unix,
            reason: "colab_cu health check failed".to_owned(),
        }
    } else if clean_balance <= 0.0 {
        PoolHealthState::Exhausted {
            reset_at_unix: now_unix.saturating_add(3600),
        }
    } else {
        PoolHealthState::Healthy
    };
    let pool = EnrolledPool {
        pool_id: pool_id.clone(),
        vendor: surface.vendor_slug().to_owned(),
        surface: surface.surface_slug().to_owned(),
        role: surface.constitutional_role(),
        label: format!("Colab CU ({account_hint})"),
        account_hint,
        endpoint: None,
        default_model: None,
        plan_slug: None,
        monthly_list_usd: None,
        included_units: None,
        enabled: true,
        updated_unix: now_unix,
    };
    let window = QuotaWindow {
        pool_id: pool_id.clone(),
        window_name: surface.surface_slug().to_owned(),
        headroom,
        remaining_units: Some(clean_balance),
        total_units: None,
        reset_at_unix: None,
        server_clock_skew_secs: 0,
        health,
        queue_depth: 0,
        ewma_latency_ms: default_ewma_ms(),
        marginal_usd: 0.0,
        updated_unix: now_unix,
    };
    registry.upsert_discovered_pool(&pool)?;
    registry.upsert_quota_window(&window)?;
    Ok(pool_id)
}

pub fn sync_colab_cu_to_fabric_registry(
    account: &str,
    balance_cu: f64,
    burn_rate_hourly: Option<f64>,
    healthy: bool,
) -> Result<QuotaPoolId, String> {
    let registry = FabricRegistry::open_default()?;
    sync_colab_cu_to_fabric_registry_in(
        &registry,
        account,
        balance_cu,
        burn_rate_hourly,
        healthy,
        now_unix_secs(),
    )
}

fn default_max_concurrency() -> u32 {
    1
}

fn default_manifest_enabled() -> bool {
    true
}

/// Declarative provider manifest loaded from `*.toml` or `*.json` files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderManifest {
    pub manifest_id: String,
    pub vendor: String,
    pub surface: String,
    pub label: String,
    pub endpoint: String,
    #[serde(default)]
    pub models: Vec<String>,
    pub privacy_tier: PrivacyTier,
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
    #[serde(default)]
    pub supported_needs: Vec<String>,
    #[serde(default = "default_manifest_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_protocol: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl ProviderManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.manifest_id.trim().is_empty()
            || self.vendor.trim().is_empty()
            || self.surface.trim().is_empty()
            || self.label.trim().is_empty()
            || self.endpoint.trim().is_empty()
        {
            return Err("manifest required string fields must not be empty".to_owned());
        }
        if self.max_concurrency == 0 {
            return Err(format!(
                "manifest '{}': max_concurrency must be >= 1",
                self.manifest_id
            ));
        }
        if let Some(env_name) = &self.api_key_env {
            let trimmed = env_name.trim();
            if trimmed.is_empty()
                || trimmed
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(format!(
                    "manifest '{}': invalid api_key_env '{env_name}'",
                    self.manifest_id
                ));
            }
        }
        if let Some(proto) = &self.wire_protocol {
            let trimmed = proto.trim();
            if trimmed.is_empty()
                || trimmed
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(format!(
                    "manifest '{}': invalid wire_protocol '{proto}'",
                    self.manifest_id
                ));
            }
        }
        for (name, value) in &self.headers {
            if name.trim().is_empty()
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
                || value.chars().any(char::is_control)
            {
                return Err(format!(
                    "manifest '{}': invalid header '{name}'",
                    self.manifest_id
                ));
            }
        }
        Ok(())
    }

    pub fn pool_id(&self) -> QuotaPoolId {
        QuotaPoolId::new(&self.vendor, &self.surface, &self.manifest_id)
    }

    pub fn to_enrolled_pool(&self, updated_unix: u64) -> EnrolledPool {
        let vendor = sanitize_segment(&self.vendor);
        let surface = sanitize_segment(&self.surface);
        let role = PoolSurfaceKind::from_slug(&self.surface)
            .map(PoolSurfaceKind::constitutional_role)
            .unwrap_or(ConstitutionalRole::DirectWire);
        EnrolledPool {
            pool_id: self.pool_id(),
            vendor,
            surface,
            role,
            label: self.label.clone(),
            account_hint: format!("manifest:{}", self.manifest_id),
            endpoint: Some(self.endpoint.clone()).filter(|s| !s.trim().is_empty()),
            default_model: self.models.first().cloned(),
            plan_slug: Some(self.privacy_tier.as_str().to_owned()),
            monthly_list_usd: None,
            included_units: Some(f64::from(self.max_concurrency)),
            enabled: self.enabled,
            updated_unix,
        }
    }
}

pub fn default_declarative_manifests_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("AI_PERSONAS_MANIFESTS_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                return Some(p.join("ai-personas/manifests"));
            }
        }
    }
    #[cfg(windows)]
    if let Some(app_data) = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(app_data.join("ai-personas/manifests"));
    }
    crate::platform::home_dir().map(|home| home.join(".ai-personas/manifests"))
}

pub fn load_declarative_manifests(dir: Option<&Path>) -> Result<Vec<ProviderManifest>, String> {
    let target = match dir {
        Some(p) => p.to_path_buf(),
        None => match default_declarative_manifests_dir() {
            Some(p) => p,
            None => return Ok(Vec::new()),
        },
    };
    if !target.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&target)
        .map_err(|e| format!("failed to read manifests dir {}: {e}", target.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("toml") || ext.eq_ignore_ascii_case("json")
                    })
        })
        .collect();
    paths.sort();

    let mut manifests = Vec::with_capacity(paths.len());
    let mut seen_ids = std::collections::BTreeSet::new();
    for path in paths {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read manifest {}: {e}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let manifest = if ext == "json" {
            serde_json::from_str::<ProviderManifest>(&raw)
                .map_err(|e| format!("invalid JSON manifest {}: {e}", path.display()))?
        } else {
            parse_manifest_toml(&raw, &path.display().to_string())?
        };
        manifest.validate()?;
        if !seen_ids.insert(manifest.manifest_id.clone()) {
            return Err(format!(
                "duplicate manifest_id '{}' found in {}",
                manifest.manifest_id,
                path.display()
            ));
        }
        manifests.push(manifest);
    }
    Ok(manifests)
}

fn parse_manifest_toml(raw: &str, source_label: &str) -> Result<ProviderManifest, String> {
    let mut kv: BTreeMap<String, String> = BTreeMap::new();
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut current_section: Option<String> = None;
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line_no = i + 1;
        let line = strip_toml_comment(lines[i]).trim();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            current_section = Some(section.to_owned());
            continue;
        }
        let Some((k, v)) = split_toml_key_value(line) else {
            return Err(format!("{source_label}:{line_no}: expected 'key = value'"));
        };
        let key = k.trim().to_owned();
        let mut val = v.trim().to_owned();
        if val.starts_with('[') && !val.ends_with(']') {
            while i < lines.len() && !val.ends_with(']') {
                let cont = strip_toml_comment(lines[i]).trim();
                i += 1;
                if !cont.is_empty() {
                    val.push(' ');
                    val.push_str(cont);
                }
            }
        } else if val.starts_with('{') && !val.ends_with('}') {
            while i < lines.len() && !val.ends_with('}') {
                let cont = strip_toml_comment(lines[i]).trim();
                i += 1;
                if !cont.is_empty() {
                    val.push(' ');
                    val.push_str(cont);
                }
            }
        }
        if current_section.as_deref() == Some("headers") {
            let header_name = parse_toml_key(&key)
                .map_err(|e| format!("{source_label}:{line_no}: header key: {e}"))?;
            let header_val = parse_toml_string(&val)
                .map_err(|e| format!("{source_label}:{line_no}: header '{header_name}': {e}"))?;
            headers.insert(header_name, header_val);
            continue;
        }
        if let Some(rest) = key.strip_prefix("headers.") {
            let header_name = parse_toml_key(rest.trim())
                .map_err(|e| format!("{source_label}:{line_no}: header key: {e}"))?;
            let header_val = parse_toml_string(&val)
                .map_err(|e| format!("{source_label}:{line_no}: header '{header_name}': {e}"))?;
            headers.insert(header_name, header_val);
            continue;
        }
        if key == "headers" {
            let parsed_headers = parse_toml_inline_table(&val)
                .map_err(|e| format!("{source_label}:{line_no}: key 'headers': {e}"))?;
            for (hk, hv) in parsed_headers {
                headers.insert(hk, hv);
            }
            continue;
        }
        kv.insert(key, val);
    }
    let req_str = |key: &str| -> Result<String, String> {
        let v = kv
            .get(key)
            .ok_or_else(|| format!("{source_label}: missing required key '{key}'"))?;
        parse_toml_string(v).map_err(|e| format!("{source_label}: key '{key}': {e}"))
    };
    let opt_str = |key: &str| -> Result<Option<String>, String> {
        match kv.get(key) {
            Some(v) => {
                let parsed = parse_toml_string(v)
                    .map_err(|e| format!("{source_label}: key '{key}': {e}"))?;
                let trimmed = parsed.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed.to_owned()))
                }
            }
            None => Ok(None),
        }
    };
    let models = match kv.get("models") {
        Some(v) => parse_toml_string_array(v)?,
        None => Vec::new(),
    };
    let supported_needs = match kv.get("supported_needs") {
        Some(v) => parse_toml_string_array(v)?,
        None => Vec::new(),
    };
    let privacy_tier = PrivacyTier::from_str(&req_str("privacy_tier")?)?;
    let max_concurrency = match kv.get("max_concurrency") {
        Some(v) => v
            .trim()
            .replace('_', "")
            .parse::<u32>()
            .map_err(|e| format!("{source_label}: {e}"))?,
        None => 1,
    };
    let enabled = match kv.get("enabled") {
        Some(v) => v.trim() != "false",
        None => true,
    };
    let api_key_env = opt_str("api_key_env")?;
    let key_file = opt_str("key_file")?.map(PathBuf::from);
    let wire_protocol = opt_str("wire_protocol")?;
    Ok(ProviderManifest {
        manifest_id: req_str("manifest_id")?,
        vendor: req_str("vendor")?,
        surface: req_str("surface")?,
        label: req_str("label")?,
        endpoint: req_str("endpoint")?,
        models,
        privacy_tier,
        max_concurrency,
        supported_needs,
        enabled,
        api_key_env,
        key_file,
        wire_protocol,
        headers,
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn split_toml_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '=' {
            return Some((&line[..idx], &line[idx + 1..]));
        }
    }
    None
}

fn parse_toml_key(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.starts_with('"') || s.starts_with('\'') {
        return parse_toml_string(s);
    }
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid TOML key '{s}'"));
    }
    Ok(s.to_owned())
}

fn parse_toml_inline_table(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let s = raw.trim();
    let Some(inner) = s.strip_prefix('{').and_then(|t| t.strip_suffix('}')) else {
        return Err(format!("expected inline table '{{...}}', got '{s}'"));
    };
    let mut out = BTreeMap::new();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == ',' {
            parts.push(&inner[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&inner[start..]);
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (k, v) = split_toml_key_value(trimmed)
            .ok_or_else(|| format!("expected 'key = value' inside inline table, got '{trimmed}'"))?;
        let key = parse_toml_key(k)?;
        let val = parse_toml_string(v)?;
        out.insert(key, val);
    }
    Ok(out)
}

fn parse_toml_string(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        return Ok(inner.replace("\\\"", "\"").replace("\\\\", "\\"));
    }
    Err(format!("expected quoted string, got '{s}'"))
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    let s = raw.trim();
    let Some(inner) = s.strip_prefix('[').and_then(|t| t.strip_suffix(']')) else {
        return Err(format!("expected array '[...]', got '{s}'"));
    };
    let mut items = Vec::new();
    for part in inner.split(',') {
        let t = part.trim();
        if !t.is_empty() {
            items.push(parse_toml_string(t)?);
        }
    }
    Ok(items)
}
/// Summary of a single subscription, API key, local runtime, or ACP workcell
/// discovered on the host machine and enrolled into `fabric.sqlite`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct DiscoveredSubscription {
    pub pool_id: QuotaPoolId,
    pub surface: PoolSurfaceKind,
    pub role: ConstitutionalRole,
    pub label: String,
    pub source: String,
    #[serde(default)]
    pub account_hint: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub remaining_units: Option<f64>,
    #[serde(default)]
    pub headroom: Option<f64>,
    pub live_endpoint: bool,
    pub health: PoolHealthState,
}

/// Recommended zero-click DirectWire configuration for a workspace.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecommendedWorkspaceWire {
    pub pool_id: QuotaPoolId,
    pub surface: PoolSurfaceKind,
    pub access_mode: String,
    pub label: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    pub reason: String,
}

/// Output of `discover_and_enroll_logged_in_subscriptions`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct DiscoveredSubscriptionsReport {
    pub probed_unix: u64,
    pub subscriptions: Vec<DiscoveredSubscription>,
    pub declarative_manifests_synced: usize,
    #[serde(default)]
    pub recommended_direct_wire: Option<RecommendedWorkspaceWire>,
    #[serde(default)]
    pub model_catalog: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn non_empty_env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn is_non_empty_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn keyfile_candidates(filename: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg_cfg) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        out.push(xdg_cfg.join("ai-personas/keys").join(filename));
    }
    if let Some(xdg_state) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        out.push(xdg_state.join("ai-personas/keys").join(filename));
    }
    if let Some(home) = crate::platform::home_dir() {
        out.push(home.join(".config/ai-personas/keys").join(filename));
        out.push(home.join(".local/state/ai-personas/keys").join(filename));
    }
    out
}

fn find_non_empty_keyfile(filenames: &[&str]) -> Option<PathBuf> {
    for name in filenames {
        for path in keyfile_candidates(name) {
            if is_non_empty_regular_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn env_or_keyfile_present(env_vars: &[&str], keyfiles: &[&str]) -> Option<String> {
    for var in env_vars {
        if non_empty_env_var(var).is_some() {
            return Some(format!("env:{var}"));
        }
    }
    if let Some(path) = find_non_empty_keyfile(keyfiles) {
        return Some(format!("keyfile:{}", path.display()));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn enroll_discovered_pool(
    registry: &FabricRegistry,
    surface: PoolSurfaceKind,
    account_key: &str,
    account_hint: &str,
    label: String,
    source: String,
    endpoint: Option<String>,
    default_model: Option<String>,
    models: Vec<String>,
    remaining_units: Option<f64>,
    headroom: Option<f64>,
    reset_at_unix: Option<u64>,
    live_endpoint: bool,
    health: PoolHealthState,
    now_unix: u64,
    warnings: &mut Vec<String>,
) -> DiscoveredSubscription {
    let pool_id = QuotaPoolId::new(surface.vendor_slug(), surface.surface_slug(), account_key);
    let role = surface.constitutional_role();
    let pool = EnrolledPool {
        pool_id: pool_id.clone(),
        vendor: surface.vendor_slug().to_owned(),
        surface: surface.surface_slug().to_owned(),
        role,
        label: label.clone(),
        account_hint: account_hint.to_owned(),
        endpoint: endpoint.clone(),
        default_model: default_model.clone(),
        plan_slug: Some(surface.privacy_tier().as_str().to_owned()),
        monthly_list_usd: None,
        included_units: None,
        enabled: true,
        updated_unix: now_unix,
    };
    if let Err(err) = registry.upsert_discovered_pool(&pool) {
        warnings.push(format!("failed to enroll {}: {err}", pool_id));
    }
    let window = QuotaWindow {
        pool_id: pool_id.clone(),
        window_name: surface.surface_slug().to_owned(),
        headroom: headroom.unwrap_or(1.0).clamp(0.0, 1.0),
        remaining_units,
        total_units: None,
        reset_at_unix,
        server_clock_skew_secs: 0,
        health: health.clone(),
        queue_depth: 0,
        ewma_latency_ms: default_ewma_ms(),
        marginal_usd: 0.0,
        updated_unix: now_unix,
    };
    let has_measured_telemetry = remaining_units.is_some()
        || reset_at_unix.is_some()
        || headroom.is_some_and(|h| h < 0.999)
        || !matches!(health, PoolHealthState::Healthy);
    let window_res = if has_measured_telemetry {
        registry.upsert_quota_window(&window)
    } else {
        registry.seed_quota_window_if_absent(&window)
    };
    if let Err(err) = window_res {
        warnings.push(format!("failed to upsert quota window {}: {err}", pool_id));
    }
    DiscoveredSubscription {
        pool_id,
        surface,
        role,
        label,
        source,
        account_hint: account_hint.to_owned(),
        endpoint,
        default_model,
        models,
        remaining_units,
        headroom,
        live_endpoint,
        health,
    }
}

fn push_unique_model(catalog: &mut Vec<String>, model: &str) {
    let trimmed = model.trim();
    if !trimmed.is_empty() && !catalog.iter().any(|existing| existing == trimmed) {
        catalog.push(trimmed.to_owned());
    }
}

fn default_models_for_surface(surface: PoolSurfaceKind) -> Vec<String> {
    match surface {
        PoolSurfaceKind::ChatgptCodexResponses => {
            vec!["gpt-5.4".to_owned(), "gpt-5.4-mini".to_owned()]
        }
        PoolSurfaceKind::AnthropicApiKey => {
            vec!["claude-sonnet-4-5".to_owned(), "claude-opus-4-5".to_owned()]
        }
        PoolSurfaceKind::GeminiApiCredits => {
            vec!["gemini-2.5-pro".to_owned(), "gemini-2.5-flash".to_owned()]
        }
        PoolSurfaceKind::OpenRouterApi => vec![
            "openai/gpt-5.4".to_owned(),
            "anthropic/claude-sonnet-4-5".to_owned(),
            "google/gemini-2.5-pro".to_owned(),
        ],
        PoolSurfaceKind::PlatformApi => {
            vec!["gpt-5.4".to_owned(), "gpt-5.4-mini".to_owned()]
        }
        PoolSurfaceKind::ColabCu => {
            let model_id = crate::colab_cli::accelerators::default_t4_gguf_spec()
                .map(|s| s.model_id)
                .unwrap_or_else(|| "hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M".to_owned());
            vec![model_id]
        }
        PoolSurfaceKind::LocalLlm
        | PoolSurfaceKind::RemoteEndpoint
        | PoolSurfaceKind::Antigravity
        | PoolSurfaceKind::GeminiCli
        | PoolSurfaceKind::OpenCode
        | PoolSurfaceKind::CodexAcp
        | PoolSurfaceKind::GeminiWebTasks
        | PoolSurfaceKind::ClaudeSubscription => Vec::new(),
    }
}

fn access_mode_for_surface(surface: PoolSurfaceKind) -> &'static str {
    match surface {
        PoolSurfaceKind::ColabCu => "colab_cli",
        PoolSurfaceKind::LocalLlm => "local_llm",
        PoolSurfaceKind::ChatgptCodexResponses => "chatgpt_oauth",
        PoolSurfaceKind::GeminiApiCredits => "gemini_api_key",
        PoolSurfaceKind::AnthropicApiKey => "anthropic_api_key",
        PoolSurfaceKind::OpenRouterApi => "openrouter_api_key",
        PoolSurfaceKind::PlatformApi => "platform_api_key",
        PoolSurfaceKind::RemoteEndpoint => "remote_endpoint",
        PoolSurfaceKind::Antigravity => "antigravity",
        PoolSurfaceKind::GeminiCli => "gemini_cli",
        PoolSurfaceKind::OpenCode => "opencode",
        PoolSurfaceKind::CodexAcp => "codex_acp",
        PoolSurfaceKind::GeminiWebTasks => "gemini_web_tasks",
        PoolSurfaceKind::ClaudeSubscription => "claude_subscription",
    }
}

/// Select the highest-utility signed-in DirectWire from a discovery report.
pub fn recommend_auto_direct_wire(
    report: &DiscoveredSubscriptionsReport,
) -> Option<RecommendedWorkspaceWire> {
    recommend_auto_direct_wire_for_workspace(report, false)
}

/// Select the highest-utility signed-in DirectWire from a discovery report,
/// excluding `PrivacyTier::ConsumerPlan` pools when `confidential_workspace` is `true`.
pub fn recommend_auto_direct_wire_for_workspace(
    report: &DiscoveredSubscriptionsReport,
    confidential_workspace: bool,
) -> Option<RecommendedWorkspaceWire> {
    let priority = [
        PoolSurfaceKind::ColabCu,
        PoolSurfaceKind::LocalLlm,
        PoolSurfaceKind::ChatgptCodexResponses,
        PoolSurfaceKind::GeminiApiCredits,
        PoolSurfaceKind::AnthropicApiKey,
        PoolSurfaceKind::OpenRouterApi,
        PoolSurfaceKind::PlatformApi,
        PoolSurfaceKind::RemoteEndpoint,
    ];
    for require_live in [true, false] {
        for surface in priority {
            if confidential_workspace && !surface.privacy_tier().is_confidential_safe() {
                continue;
            }
            if let Some(sub) = report.subscriptions.iter().find(|s| {
                s.surface == surface
                    && s.role == ConstitutionalRole::DirectWire
                    && matches!(s.health, PoolHealthState::Healthy)
                    && (!require_live || s.live_endpoint)
                    && (!confidential_workspace || s.surface.privacy_tier().is_confidential_safe())
                    && (surface != PoolSurfaceKind::ColabCu
                        || s.live_endpoint
                        || s.remaining_units.unwrap_or(0.0) > 0.0)
            }) {
                let reason = if sub.live_endpoint {
                    format!("active live loopback endpoint ({})", sub.source)
                } else {
                    format!("signed-in subscription detected ({})", sub.source)
                };
                return Some(RecommendedWorkspaceWire {
                    pool_id: sub.pool_id.clone(),
                    surface: sub.surface,
                    access_mode: access_mode_for_surface(sub.surface).to_owned(),
                    label: sub.label.clone(),
                    endpoint: sub.endpoint.clone(),
                    default_model: sub
                        .default_model
                        .clone()
                        .or_else(|| sub.models.first().cloned()),
                    models: sub.models.clone(),
                    reason,
                });
            }
        }
    }
    None
}

/// Discover already-logged-in provider subscriptions, API keys, local/Colab servers,
/// ACP workcells, and declarative manifests, enrolling all detected pools and quota
/// windows into `fabric.sqlite` and computing an automatic DirectWire recommendation.
pub fn discover_and_enroll_logged_in_subscriptions(
    registry: &FabricRegistry,
) -> DiscoveredSubscriptionsReport {
    let now_unix = now_unix_secs();
    let home = crate::platform::home_dir();
    let mut report = DiscoveredSubscriptionsReport {
        probed_unix: now_unix,
        ..Default::default()
    };

    let mut gemini_web_enrolled = false;
    let colab_endpoint =
        crate::colab_cli::default_endpoint_base(crate::colab_cli::DEFAULT_COLAB_CLI_PORT);
    let colab_server = crate::colab_cli::probe_colab_server_blocking(&colab_endpoint);
    let colab_live = colab_server.healthy || colab_server.busy_but_alive;
    let mut colab_models = colab_server.served_models.clone();
    if let Some(active) = colab_server.active_model.as_deref() {
        push_unique_model(&mut colab_models, active);
    }

    if crate::colab_cli::find_colab_binary(None).is_some() {
        let auth = crate::colab_cli::probe_auth(None, crate::colab_cli::ColabAuthMode::OAuth2);
        let auth = if auth.is_signed_in() {
            auth
        } else {
            crate::colab_cli::probe_auth(None, crate::colab_cli::ColabAuthMode::Adc)
        };
        if let crate::colab_cli::ColabAuthStatus::SignedIn { email, .. } = auth {
            let account_key = email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default")
                .to_owned();
            let usage = crate::colab_cli::cli_bridge::probe_usage(
                None,
                crate::colab_cli::ColabAuthMode::OAuth2,
            );
            let (balance_cu, burn_rate, usage_ok) = match usage {
                Ok(info) => (
                    info.balance_compute_units,
                    Some(info.consumption_rate_hourly),
                    true,
                ),
                Err(err) => {
                    report
                        .warnings
                        .push(format!("colab usage probe unavailable: {err}"));
                    (0.0, None, colab_live)
                }
            };
            let pool_id = match sync_colab_cu_to_fabric_registry_in(
                registry,
                &account_key,
                balance_cu,
                burn_rate,
                usage_ok || colab_live,
                now_unix,
            ) {
                Ok(id) => id,
                Err(err) => {
                    report
                        .warnings
                        .push(format!("failed to sync colab_cu pool: {err}"));
                    QuotaPoolId::new(
                        PoolSurfaceKind::ColabCu.vendor_slug(),
                        PoolSurfaceKind::ColabCu.surface_slug(),
                        &account_key,
                    )
                }
            };
            let colab_health = if colab_live || balance_cu > 0.0 {
                PoolHealthState::Healthy
            } else if !usage_ok {
                PoolHealthState::Disconnected {
                    since_unix: now_unix,
                    reason: "colab usage offline".to_owned(),
                }
            } else {
                PoolHealthState::Exhausted {
                    reset_at_unix: now_unix.saturating_add(3600),
                }
            };
            let colab_headroom = if balance_cu <= 0.0 {
                Some(if colab_live { 1.0 } else { 0.0 })
            } else if let Some(rate) = burn_rate.filter(|r| r.is_finite() && *r > 0.0) {
                Some(((balance_cu / rate) / 10.0).clamp(0.0, 1.0))
            } else {
                Some(1.0)
            };
            if colab_models.is_empty() {
                colab_models = default_models_for_surface(PoolSurfaceKind::ColabCu);
            }
            let default_colab_model = colab_server
                .active_model
                .clone()
                .or_else(|| colab_models.first().cloned());
            let pool = EnrolledPool {
                pool_id: pool_id.clone(),
                vendor: PoolSurfaceKind::ColabCu.vendor_slug().to_owned(),
                surface: PoolSurfaceKind::ColabCu.surface_slug().to_owned(),
                role: ConstitutionalRole::DirectWire,
                label: format!("Colab CU ({account_key})"),
                account_hint: account_key.clone(),
                endpoint: Some(colab_endpoint.clone()),
                default_model: default_colab_model.clone(),
                plan_slug: Some(PoolSurfaceKind::ColabCu.privacy_tier().as_str().to_owned()),
                monthly_list_usd: None,
                included_units: None,
                enabled: true,
                updated_unix: now_unix,
            };
            let _ = registry.upsert_discovered_pool(&pool);
            report.subscriptions.push(DiscoveredSubscription {
                pool_id,
                surface: PoolSurfaceKind::ColabCu,
                role: ConstitutionalRole::DirectWire,
                label: format!("Colab CU ({account_key})"),
                source: "colab-cli:oauth2".to_owned(),
                account_hint: account_key.clone(),
                endpoint: Some(colab_endpoint.clone()),
                default_model: default_colab_model,
                models: colab_models.clone(),
                remaining_units: usage_ok.then_some(balance_cu),
                headroom: colab_headroom,
                live_endpoint: colab_live,
                health: colab_health,
            });

            let web_sub = enroll_discovered_pool(
                registry,
                PoolSurfaceKind::GeminiWebTasks,
                &account_key,
                &account_key,
                format!("Gemini Browser ACP ({account_key})"),
                "colab-cli:oauth2".to_owned(),
                Some("https://gemini.google.com/app".to_owned()),
                Some("gemini-ultra-pro".to_owned()),
                vec![
                    "gemini-ultra-pro".to_owned(),
                    "gemini-3.1-pro".to_owned(),
                    "gemini-3-flash".to_owned(),
                ],
                None,
                Some(1.0),
                None,
                false,
                PoolHealthState::Healthy,
                now_unix,
                &mut report.warnings,
            );
            report.subscriptions.push(web_sub);
            gemini_web_enrolled = true;
        }
    } else if colab_live {
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::ColabCu,
            "loopback_18081",
            "127.0.0.1:18081",
            "Colab Local Tunnel (:18081)".to_owned(),
            "probe:18081".to_owned(),
            Some(colab_endpoint.clone()),
            colab_server
                .active_model
                .clone()
                .or_else(|| colab_models.first().cloned()),
            colab_models,
            None,
            Some(1.0),
            None,
            true,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if !gemini_web_enrolled {
        let web_source = home
            .as_ref()
            .and_then(|home_dir| {
                let gemini_oauth = home_dir.join(".gemini/oauth_creds.json");
                let chrome_default = home_dir.join(".config/google-chrome/Default");
                let chromium_default = home_dir.join(".config/chromium/Default");
                if is_non_empty_regular_file(&gemini_oauth) {
                    Some("file:~/.gemini/oauth_creds.json".to_owned())
                } else if chrome_default.is_dir() {
                    Some("dir:~/.config/google-chrome/Default".to_owned())
                } else if chromium_default.is_dir() {
                    Some("dir:~/.config/chromium/Default".to_owned())
                } else {
                    None
                }
            })
            .or_else(|| {
                crate::neural::mcp_gateway::any_browser_bridge_status()
                    .connected
                    .then(|| "bridge:browser_acp".to_owned())
            })
            .or_else(|| {
                crate::neural::workcell::detect_live_chrome_cdp_url()
                    .map(|cdp| format!("cdp:{cdp}"))
            });
        if let Some(source) = web_source {
            let web_sub = enroll_discovered_pool(
                registry,
                PoolSurfaceKind::GeminiWebTasks,
                "browser_profile",
                "local-google-session",
                "Gemini Browser ACP".to_owned(),
                source,
                Some("https://gemini.google.com/app".to_owned()),
                Some("gemini-ultra-pro".to_owned()),
                vec![
                    "gemini-ultra-pro".to_owned(),
                    "gemini-3.1-pro".to_owned(),
                    "gemini-3-flash".to_owned(),
                ],
                None,
                Some(1.0),
                None,
                false,
                PoolHealthState::Healthy,
                now_unix,
                &mut report.warnings,
            );
            report.subscriptions.push(web_sub);
        }
    }

    if let Some(source) =
        env_or_keyfile_present(&["GEMINI_API_KEY", "GOOGLE_API_KEY"], &["gemini.key"])
    {
        let models = default_models_for_surface(PoolSurfaceKind::GeminiApiCredits);
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::GeminiApiCredits,
            "default",
            "api-key",
            "Google Gemini API".to_owned(),
            source,
            None,
            models.first().cloned(),
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    let local_endpoint =
        crate::local_llm::default_endpoint_base(crate::local_llm::DEFAULT_LOCAL_LLM_PORT);
    let local_status = crate::local_llm::probe_server_blocking(&local_endpoint);
    if local_status.healthy {
        let mut local_models = local_status.served_models.clone();
        if let Some(active) = local_status.active_model.as_deref() {
            push_unique_model(&mut local_models, active);
        }
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::LocalLlm,
            "host_18080",
            "127.0.0.1:18080",
            "Local LLM (:18080)".to_owned(),
            "probe:18080".to_owned(),
            Some(local_endpoint),
            local_status
                .active_model
                .clone()
                .or_else(|| local_models.first().cloned()),
            local_models,
            None,
            Some(1.0),
            None,
            true,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    let codex_auth_path = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|d| d.join("auth.json"))
        .or_else(|| home.as_ref().map(|h| h.join(".codex/auth.json")));
    if let Some(auth_path) = codex_auth_path.filter(|p| is_non_empty_regular_file(p)) {
        let models = default_models_for_surface(PoolSurfaceKind::ChatgptCodexResponses);
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::ChatgptCodexResponses,
            "codex_auth",
            "chatgpt-oauth",
            "ChatGPT / Codex OAuth".to_owned(),
            format!("file:{}", auth_path.display()),
            None,
            Some("gpt-5.4".to_owned()),
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(source) =
        env_or_keyfile_present(&["OPENAI_API_KEY"], &["platform.key", "openai.key"])
    {
        let models = default_models_for_surface(PoolSurfaceKind::PlatformApi);
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::PlatformApi,
            "default",
            "api-key",
            "OpenAI Platform API".to_owned(),
            source,
            None,
            models.first().cloned(),
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    let acp_agents = crate::protocol::acp::scan_installed_acp_agents();
    let claude_acp_installed = acp_agents
        .iter()
        .any(|agent| agent.id == "claude" && agent.installed);
    let agy_acp_installed = acp_agents
        .iter()
        .any(|agent| agent.id == "antigravity" && agent.installed);

    let claude_sub_source = if claude_acp_installed {
        home.as_ref()
            .and_then(|h| {
                let creds = h.join(".claude/.credentials.json");
                let state = h.join(".claude.json");
                if is_non_empty_regular_file(&creds) {
                    Some("file:~/.claude/.credentials.json".to_owned())
                } else if is_non_empty_regular_file(&state) {
                    Some("file:~/.claude.json".to_owned())
                } else {
                    None
                }
            })
            .or_else(|| Some("acp:claude".to_owned()))
    } else {
        None
    };
    if let Some(source) = claude_sub_source {
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::ClaudeSubscription,
            "default",
            "claude-cli",
            "Claude Subscription Workcell".to_owned(),
            source,
            None,
            Some("claude-sonnet-4-5".to_owned()),
            vec!["claude-sonnet-4-5".to_owned(), "claude-opus-4-5".to_owned()],
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(source) = env_or_keyfile_present(&["ANTHROPIC_API_KEY"], &["anthropic.key"]) {
        let models = default_models_for_surface(PoolSurfaceKind::AnthropicApiKey);
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::AnthropicApiKey,
            "default",
            "api-key",
            "Anthropic API".to_owned(),
            source,
            None,
            models.first().cloned(),
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(source) = env_or_keyfile_present(&["OPENROUTER_API_KEY"], &["openrouter.key"]) {
        let models = default_models_for_surface(PoolSurfaceKind::OpenRouterApi);
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::OpenRouterApi,
            "default",
            "api-key",
            "OpenRouter API".to_owned(),
            source,
            None,
            models.first().cloned(),
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if agy_acp_installed {
        let agy_usage = crate::protocol::acp::probe_antigravity_usage_zero_token().ok();
        let headroom = agy_usage
            .as_ref()
            .and_then(|u| u.remaining_fraction)
            .unwrap_or(1.0);
        let reset = agy_usage.as_ref().and_then(|u| u.reset_at_unix);
        let cached = acp_agents
            .iter()
            .find(|a| a.id == "antigravity")
            .and_then(|a| {
                crate::protocol::acp::get_or_probe_acp_models(
                    a,
                    false,
                    std::time::Duration::from_secs(4),
                )
            })
            .and_then(Result::ok);
        let default_model = cached
            .as_ref()
            .and_then(|m| m.current_model_id.clone())
            .or_else(|| Some("gemini-4-neon-high".to_owned()));
        let models = cached
            .as_ref()
            .map(|m| m.model_ids())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_model.iter().cloned().collect());
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::Antigravity,
            "local_agy",
            "antigravity",
            "Antigravity ACP Workcell".to_owned(),
            "acp:antigravity".to_owned(),
            None,
            default_model,
            models,
            None,
            Some(headroom),
            reset,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(gemini_agent) = acp_agents
        .iter()
        .find(|agent| agent.id == "gemini_cli" && agent.installed)
    {
        let cached = crate::protocol::acp::get_or_probe_acp_models(
            gemini_agent,
            false,
            std::time::Duration::from_secs(4),
        )
        .and_then(Result::ok);
        let models = cached
            .as_ref()
            .map(|m| m.model_ids())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec!["gemini-3-flash-preview".to_owned(), "auto".to_owned()]);
        let default_model = cached
            .as_ref()
            .and_then(|m| {
                m.current_model_id
                    .as_deref()
                    .filter(|c| !c.eq_ignore_ascii_case("auto"))
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        m.available
                            .iter()
                            .find(|x| x.id.eq_ignore_ascii_case("gemini-3-flash-preview"))
                            .or_else(|| {
                                m.available.iter().find(|x| {
                                    let low = x.id.to_ascii_lowercase();
                                    low.contains("flash") && !low.contains("lite")
                                })
                            })
                            .map(|x| x.id.clone())
                    })
            })
            .or_else(|| Some("gemini-3-flash-preview".to_owned()));
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::GeminiCli,
            "local_gemini_cli",
            "gemini-cli",
            "Gemini CLI ACP Workcell".to_owned(),
            "acp:gemini_cli".to_owned(),
            None,
            default_model,
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(opencode_agent) = acp_agents
        .iter()
        .find(|agent| agent.id == "opencode" && agent.installed)
    {
        let cached = crate::protocol::acp::get_or_probe_acp_models(
            opencode_agent,
            false,
            std::time::Duration::from_secs(4),
        )
        .and_then(Result::ok);
        let default_model = cached.as_ref().and_then(|m| m.current_model_id.clone());
        let models = cached
            .as_ref()
            .map(|m| m.model_ids())
            .unwrap_or_default();
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::OpenCode,
            "local_opencode",
            "opencode",
            "OpenCode ACP Workcell".to_owned(),
            "acp:opencode".to_owned(),
            None,
            default_model,
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    if let Some(codex_agent) = acp_agents.iter().find(|agent| {
        agent.id == "codex"
            && agent.installed
            && agent.transport == crate::protocol::acp::AcpTransport::StdioAcp
    }) {
        let cached = crate::protocol::acp::get_or_probe_acp_models(
            codex_agent,
            false,
            std::time::Duration::from_secs(4),
        )
        .and_then(Result::ok);
        let default_model = cached.as_ref().and_then(|m| m.current_model_id.clone());
        let models = cached.as_ref().map(|m| m.model_ids()).unwrap_or_default();
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::CodexAcp,
            "local_codex_acp",
            "codex-acp",
            "Codex ACP Workcell".to_owned(),
            "acp:codex".to_owned(),
            None,
            default_model,
            models,
            None,
            Some(1.0),
            None,
            false,
            PoolHealthState::Healthy,
            now_unix,
            &mut report.warnings,
        );
        report.subscriptions.push(sub);
    }

    match registry.sync_declarative_manifests(None) {
        Ok(n) => report.declarative_manifests_synced = n,
        Err(err) => report
            .warnings
            .push(format!("declarative manifest sync failed: {err}")),
    }

    for sub in &report.subscriptions {
        if let Some(ref dm) = sub.default_model {
            push_unique_model(&mut report.model_catalog, dm);
        }
        for m in &sub.models {
            push_unique_model(&mut report.model_catalog, m);
        }
    }
    report.recommended_direct_wire = recommend_auto_direct_wire(&report);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarative_toml_manifest_sync_parses_auth_wire_headers_and_seeds_healthy_quota_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest_a = dir.path().join("01-remote-section.toml");
        std::fs::write(
            &manifest_a,
            r#"
manifest_id = "gpu-cluster-a"
vendor = "compute"
surface = "remote"
label = "Private vLLM Cluster A"
endpoint = "https://vllm-a.example.com/v1"
models = ["qwen-3-72b", "deepseek-r1"]
privacy_tier = "self_hosted_private"
max_concurrency = 4
api_key_env = "CLUSTER_A_API_KEY"
key_file = "/run/secrets/cluster_a.key"
wire_protocol = "openai_chat"

[headers]
X-Tenant-Id = "tenant-alpha"
"X-Custom-Tag" = "prod#1"
"#,
        )
        .expect("write toml manifest a");

        let manifest_b = dir.path().join("02-remote-inline.toml");
        std::fs::write(
            &manifest_b,
            r#"
manifest_id = "gpu-cluster-b"
vendor = "compute"
surface = "remote"
label = "Private vLLM Cluster B"
endpoint = "https://vllm-b.example.com/v1"
models = ["llama-4"]
privacy_tier = "self_hosted_private"
api_key_env = "CLUSTER_B_API_KEY"
wire_protocol = "openai_responses"
headers = { "X-Org" = "acme,inc", X-Region = "us-west" }
"#,
        )
        .expect("write toml manifest b");

        let loaded = load_declarative_manifests(Some(dir.path())).expect("load manifests");
        assert_eq!(loaded.len(), 2);

        let a = &loaded[0];
        assert_eq!(a.manifest_id, "gpu-cluster-a");
        assert_eq!(a.api_key_env.as_deref(), Some("CLUSTER_A_API_KEY"));
        assert_eq!(
            a.key_file.as_deref(),
            Some(Path::new("/run/secrets/cluster_a.key"))
        );
        assert_eq!(a.wire_protocol.as_deref(), Some("openai_chat"));
        assert_eq!(
            a.headers.get("X-Tenant-Id").map(String::as_str),
            Some("tenant-alpha")
        );
        assert_eq!(
            a.headers.get("X-Custom-Tag").map(String::as_str),
            Some("prod#1")
        );

        let b = &loaded[1];
        assert_eq!(b.manifest_id, "gpu-cluster-b");
        assert_eq!(b.api_key_env.as_deref(), Some("CLUSTER_B_API_KEY"));
        assert_eq!(b.key_file, None);
        assert_eq!(b.wire_protocol.as_deref(), Some("openai_responses"));
        assert_eq!(b.headers.get("X-Org").map(String::as_str), Some("acme,inc"));
        assert_eq!(
            b.headers.get("X-Region").map(String::as_str),
            Some("us-west")
        );

        let db_path = dir.path().join("fabric.sqlite");
        let registry = FabricRegistry::open(&db_path).expect("open registry");
        let synced = registry
            .sync_declarative_manifests(Some(dir.path()))
            .expect("sync manifests");
        assert_eq!(synced, 2);

        let pools = registry.list_pools().expect("list pools");
        assert_eq!(pools.len(), 2);

        let windows = registry.list_quota_windows().expect("list quota windows");
        assert_eq!(windows.len(), 2);
        for win in &windows {
            assert_eq!(win.health, PoolHealthState::Healthy);
            assert!((win.headroom - 1.0).abs() < f64::EPSILON);
        }

        // Mutate one pool's window to RateLimited and re-sync: must NOT clobber or duplicate.
        let mut cooled = windows[0].clone();
        cooled.headroom = 0.25;
        cooled.health = PoolHealthState::RateLimited {
            retry_after_unix: 9_999_999_999,
        };
        registry
            .upsert_quota_window(&cooled)
            .expect("upsert cooldown");

        let synced_again = registry
            .sync_declarative_manifests(Some(dir.path()))
            .expect("re-sync manifests");
        assert_eq!(synced_again, 2);

        let windows_after = registry
            .list_quota_windows()
            .expect("list windows after re-sync");
        assert_eq!(windows_after.len(), 2);
        let kept = windows_after
            .iter()
            .find(|w| w.pool_id == cooled.pool_id)
            .expect("cooled pool window");
        assert_eq!(kept.health, cooled.health);
        assert!((kept.headroom - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn declarative_json_manifest_sync_parses_optional_fields_and_seeds_quota_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let json_full = dir.path().join("01-full.json");
        std::fs::write(
            &json_full,
            r#"{
  "manifest_id": "anthropic-direct-json",
  "vendor": "anthropic",
  "surface": "anthropic_api_key",
  "label": "Anthropic Direct",
  "endpoint": "https://api.anthropic.com/v1/messages",
  "models": ["claude-sonnet-4-5"],
  "privacy_tier": "paid_api_zero_retention",
  "max_concurrency": 3,
  "api_key_env": "ANTHROPIC_API_KEY",
  "wire_protocol": "anthropic_messages",
  "headers": {
    "anthropic-beta": "prompt-caching-2024-07-31"
  }
}"#,
        )
        .expect("write full json manifest");

        let json_minimal = dir.path().join("02-minimal.json");
        std::fs::write(
            &json_minimal,
            r#"{
  "manifest_id": "minimal-remote",
  "vendor": "compute",
  "surface": "remote",
  "label": "Minimal Remote",
  "endpoint": "https://minimal.example.com/v1",
  "privacy_tier": "self_hosted_private"
}"#,
        )
        .expect("write minimal json manifest");

        let loaded = load_declarative_manifests(Some(dir.path())).expect("load json manifests");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
        assert_eq!(
            loaded[0].wire_protocol.as_deref(),
            Some("anthropic_messages")
        );
        assert_eq!(
            loaded[0].headers.get("anthropic-beta").map(String::as_str),
            Some("prompt-caching-2024-07-31")
        );
        assert_eq!(loaded[1].api_key_env, None);
        assert_eq!(loaded[1].key_file, None);
        assert_eq!(loaded[1].wire_protocol, None);
        assert!(loaded[1].headers.is_empty());

        let db_path = dir.path().join("fabric.sqlite");
        let registry = FabricRegistry::open(&db_path).expect("open registry");
        let count = registry
            .sync_declarative_manifests(Some(dir.path()))
            .expect("sync json manifests");
        assert_eq!(count, 2);

        let windows = registry.list_quota_windows().expect("list windows");
        assert_eq!(windows.len(), 2);
        assert!(windows
            .iter()
            .all(|w| w.health == PoolHealthState::Healthy && (w.headroom - 1.0).abs() < f64::EPSILON));
    }

    #[test]
    fn enroll_upsert_pool_seeds_default_healthy_quota_window_without_overwriting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let pool_id = QuotaPoolId::new("compute", "remote", "gpu-box");
        let pool = EnrolledPool {
            pool_id: pool_id.clone(),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: ConstitutionalRole::DirectWire,
            label: "GPU Box".to_owned(),
            account_hint: "gpu-box".to_owned(),
            endpoint: Some("https://gpu.example.com/v1".to_owned()),
            default_model: Some("qwen-3".to_owned()),
            plan_slug: Some("self_hosted_private".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 1_700_000_000,
        };
        registry.upsert_pool(&pool).expect("enroll upsert_pool");
        let windows = registry.list_quota_windows().expect("list windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].pool_id, pool_id);
        assert_eq!(windows[0].health, PoolHealthState::Healthy);
        assert!((windows[0].headroom - 1.0).abs() < f64::EPSILON);

        let exhausted = QuotaWindow {
            pool_id: pool_id.clone(),
            window_name: windows[0].window_name.clone(),
            headroom: 0.0,
            remaining_units: Some(0.0),
            total_units: Some(100.0),
            reset_at_unix: Some(1_700_003_600),
            server_clock_skew_secs: 0,
            health: PoolHealthState::Exhausted {
                reset_at_unix: 1_700_003_600,
            },
            queue_depth: 2,
            ewma_latency_ms: 900.0,
            marginal_usd: 0.0,
            updated_unix: 1_700_000_100,
        };
        registry
            .upsert_quota_window(&exhausted)
            .expect("set exhausted");
        registry.upsert_pool(&pool).expect("re-enroll upsert_pool");

        let windows_after = registry.list_quota_windows().expect("list windows after");
        assert_eq!(windows_after.len(), 1);
        assert_eq!(windows_after[0].health, exhausted.health);
        assert!((windows_after[0].headroom - 0.0).abs() < f64::EPSILON);
    }
}
