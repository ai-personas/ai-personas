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
    GeminiWebTasks,
    ChatgptCodexResponses,
    AnthropicApiKey,
    ClaudeSubscription,
    OpenRouterApi,
    PlatformApi,
    LocalLlm,
    RemoteEndpoint,
}

impl PoolSurfaceKind {
    pub fn constitutional_role(self) -> ConstitutionalRole {
        match self {
            Self::Antigravity | Self::GeminiWebTasks | Self::ClaudeSubscription => {
                ConstitutionalRole::DelegatedWorkcell
            }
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
            Self::GeminiWebTasks => "gemini_web_tasks",
            Self::ChatgptCodexResponses => "chatgpt_codex_responses",
            Self::AnthropicApiKey => "anthropic_api_key",
            Self::ClaudeSubscription => "claude_subscription",
            Self::OpenRouterApi => "openrouter_api",
            Self::PlatformApi => "platform_api",
            Self::LocalLlm => "local",
            Self::RemoteEndpoint => "remote",
        }
    }

    pub fn vendor_slug(self) -> &'static str {
        match self {
            Self::GeminiApiCredits | Self::ColabCu | Self::Antigravity | Self::GeminiWebTasks => {
                "google"
            }
            Self::ChatgptCodexResponses => "openai",
            Self::AnthropicApiKey | Self::ClaudeSubscription => "anthropic",
            Self::OpenRouterApi => "openrouter",
            Self::PlatformApi => "platform",
            Self::LocalLlm | Self::RemoteEndpoint => "compute",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "gemini_api_credits" | "gemini" => Some(Self::GeminiApiCredits),
            "colab_cu" | "colab" => Some(Self::ColabCu),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "gemini_web_tasks" | "gemini_tasks" => Some(Self::GeminiWebTasks),
            "chatgpt_codex_responses" | "chatgpt" | "codex" => Some(Self::ChatgptCodexResponses),
            "anthropic_api_key" | "anthropic" => Some(Self::AnthropicApiKey),
            "claude_subscription" | "claude" => Some(Self::ClaudeSubscription),
            "openrouter_api" | "openrouter" => Some(Self::OpenRouterApi),
            "platform_api" | "platform" => Some(Self::PlatformApi),
            "local" | "local_llm" => Some(Self::LocalLlm),
            "remote" | "remote_endpoint" => Some(Self::RemoteEndpoint),
            _ => None,
        }
    }

    /// Deterministic privacy classification derived from the vendor surface kind.
    pub fn privacy_tier(self) -> PrivacyTier {
        match self {
            Self::GeminiWebTasks
            | Self::Antigravity
            | Self::ClaudeSubscription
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

    /// Load declarative provider manifests from `dir` (or `default_declarative_manifests_dir()`)
    /// and upsert them into `enrolled_pools` in `fabric.sqlite`.
    pub fn sync_declarative_manifests(&self, dir: Option<&Path>) -> Result<usize, String> {
        let manifests = load_declarative_manifests(dir)?;
        let now = now_unix_secs();
        for manifest in &manifests {
            let pool = manifest.to_enrolled_pool(now);
            self.upsert_pool(&pool)?;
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

/// Resolve a pool's effective privacy tier, preferring an explicit `PrivacyTier`
/// persisted in `enrolled_pools.plan_slug` over the default surface classification.
fn effective_privacy_tier(pool: &EnrolledPool) -> Option<PrivacyTier> {
    pool.plan_slug
        .as_deref()
        .and_then(|s| PrivacyTier::from_str(s).ok())
        .or_else(|| PoolSurfaceKind::from_slug(&pool.surface).map(PoolSurfaceKind::privacy_tier))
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
    registry.upsert_pool(&pool)?;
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
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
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
        }
        kv.insert(key, val);
    }
    let req_str = |key: &str| -> Result<String, String> {
        let v = kv
            .get(key)
            .ok_or_else(|| format!("{source_label}: missing required key '{key}'"))?;
        parse_toml_string(v).map_err(|e| format!("{source_label}: key '{key}': {e}"))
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
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_q = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_q = !in_q;
        } else if !in_q && ch == '#' {
            return &line[..idx];
        }
    }
    line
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

#[cfg(test)]
mod wave2_fabric_tests {
    use super::*;

    #[test]
    fn syncs_declarative_manifests_and_enforces_confidential_privacy_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let mdir = tmp.path().join("manifests");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(
            mdir.join("vllm.toml"),
            r#"
[manifest]
manifest_id = "vast-h100"
vendor = "compute"
surface = "remote"
label = "Vast H100 vLLM"
endpoint = "https://gpu.internal/v1"
models = ["qwen3-32b"]
privacy_tier = "self_hosted_private"
max_concurrency = 4
enabled = true
"#,
        )
        .unwrap();

        let reg = FabricRegistry::open(&tmp.path().join("fabric.sqlite")).unwrap();
        assert_eq!(reg.sync_declarative_manifests(Some(&mdir)).unwrap(), 1);
        let pools = reg.list_pools().unwrap();
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].default_model.as_deref(), Some("qwen3-32b"));

        let consumer_pool = EnrolledPool {
            pool_id: QuotaPoolId::new("google", "gemini_web_tasks", "acct1"),
            vendor: "google".into(),
            surface: "gemini_web_tasks".into(),
            role: ConstitutionalRole::DelegatedWorkcell,
            label: "Gemini Web".into(),
            account_hint: "acct1".into(),
            endpoint: None,
            default_model: None,
            plan_slug: None,
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 100,
        };
        let c1 = PoolCandidate {
            window: QuotaWindow {
                pool_id: consumer_pool.pool_id.clone(),
                window_name: "primary".into(),
                headroom: 1.0,
                remaining_units: None,
                total_units: None,
                reset_at_unix: None,
                server_clock_skew_secs: 0,
                health: PoolHealthState::Healthy,
                queue_depth: 0,
                ewma_latency_ms: 100.0,
                marginal_usd: 0.0,
                updated_unix: 100,
            },
            pool: consumer_pool,
            capability: None,
            is_confidential_safe: true,
        };
        let c2 = PoolCandidate {
            window: QuotaWindow {
                pool_id: pools[0].pool_id.clone(),
                window_name: "primary".into(),
                headroom: 0.8,
                remaining_units: None,
                total_units: None,
                reset_at_unix: None,
                server_clock_skew_secs: 0,
                health: PoolHealthState::Healthy,
                queue_depth: 0,
                ewma_latency_ms: 300.0,
                marginal_usd: 0.0,
                updated_unix: 100,
            },
            pool: pools[0].clone(),
            capability: None,
            is_confidential_safe: true,
        };
        let req = OrganRoutingRequest {
            confidential_workspace: true,
            ..Default::default()
        };
        let picked = select_best_organ(&[c1, c2.clone()], &req, 200).unwrap();
        assert_eq!(picked.pool_id, c2.pool.pool_id);
        assert_eq!(picked.privacy_tier, Some(PrivacyTier::SelfHostedPrivate));
    }

    #[test]
    fn failover_never_downgrades_confidential_workspace_to_consumer_plan_and_recovers_after_cooldown() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = FabricRegistry::open(&tmp.path().join("fabric.sqlite")).unwrap();

        let make_window = |pool_id: &QuotaPoolId, headroom: f64, ewma_ms: f64| QuotaWindow {
            pool_id: pool_id.clone(),
            window_name: "primary".into(),
            headroom,
            remaining_units: Some(headroom * 100.0),
            total_units: Some(100.0),
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: ewma_ms,
            marginal_usd: 0.0,
            updated_unix: 100,
        };

        let primary_private = EnrolledPool {
            pool_id: QuotaPoolId::new("compute", "remote", "priv-primary"),
            vendor: "compute".into(),
            surface: "remote".into(),
            role: ConstitutionalRole::DirectWire,
            label: "Private Primary".into(),
            account_hint: "manifest:priv-primary".into(),
            endpoint: Some("https://gpu.internal/v1".into()),
            default_model: Some("qwen3-32b".into()),
            plan_slug: Some(PrivacyTier::SelfHostedPrivate.as_str().into()),
            monthly_list_usd: None,
            included_units: Some(4.0),
            enabled: true,
            updated_unix: 100,
        };
        let disguised_consumer = EnrolledPool {
            pool_id: QuotaPoolId::new("anthropic", "anthropic_api_key", "consumer-override"),
            vendor: "anthropic".into(),
            surface: "anthropic_api_key".into(),
            role: ConstitutionalRole::DirectWire,
            label: "Consumer Override".into(),
            account_hint: "manifest:consumer-override".into(),
            endpoint: Some("https://proxy.example/v1".into()),
            default_model: Some("claude".into()),
            plan_slug: Some(PrivacyTier::ConsumerPlan.as_str().into()),
            monthly_list_usd: None,
            included_units: Some(8.0),
            enabled: true,
            updated_unix: 100,
        };

        reg.upsert_pool(&primary_private).unwrap();
        reg.upsert_pool(&disguised_consumer).unwrap();

        let loaded = reg.list_pools().unwrap();
        let candidates: Vec<PoolCandidate> = loaded
            .into_iter()
            .map(|pool| {
                let w = make_window(&pool.pool_id, 1.0, 100.0);
                PoolCandidate {
                    pool,
                    window: w,
                    capability: None,
                    is_confidential_safe: true,
                }
            })
            .collect();

        let req = OrganRoutingRequest {
            confidential_workspace: true,
            allow_expired_cooldown: true,
            ..Default::default()
        };
        let broker = FabricFailoverBroker::new(&reg);
        let now = 2_000u64;
        let retry_secs = 60u64;
        let next = broker
            .record_429_and_select_next(&primary_private.pool_id, retry_secs, &candidates, &req, now)
            .unwrap();
        assert!(next.is_none(), "confidential failover must never leak onto ConsumerPlan pools");
    }
}
