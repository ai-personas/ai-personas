//! Multi-pool subscription fabric, machine-wide SQLite registry (`fabric.sqlite`),
//! passive HTTP rate-limit / clock-skew quota tracking, and model-agnostic Elastic Utility Router.

use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Shared process-wide test mutex for tests that mutate environment variables,
/// preventing parallel `cargo test` races across modules.
#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static std::sync::Mutex<()> {
    static GLOBAL_TEST_ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    GLOBAL_TEST_ENV_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

pub const FABRIC_SCHEMA_VERSION: &str = "fabric-registry-v1";

pub const META_KEY_ROUTING_STRATEGY: &str = "routing_strategy";
pub const META_KEY_BROWSER_BUDGET_PRESET: &str = "browser_budget_preset";
pub const META_KEY_DETECTED_BROWSER_PLAN: &str = "detected_browser_plan";
pub const META_KEY_DETECTED_BROWSER_PLAN_UNIX: &str = "detected_browser_plan_unix";

pub const BROWSER_TOS_MAX_CONCURRENT: u32 = 1;
pub const BROWSER_TOS_MIN_LAUNCH_SPACING_MS: u64 = 45_000;
pub const BROWSER_TOS_MAX_PER_MINUTE: u32 = 1;
pub const BROWSER_TOS_MAX_HOURLY_CAP: u32 = 15;
pub const BROWSER_TOS_MAX_DAILY_CAP: u32 = 75;
pub const BROWSER_TOS_BREAKER_BASE_SECS: u64 = 21_600; // 6h
pub const BROWSER_TOS_BREAKER_MAX_SECS: u64 = 86_400; // 24h (6h -> 12h -> 24h)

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
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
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
            "gemini_api_credits" | "gemini_api" | "gemini_api_key" => Some(Self::GeminiApiCredits),
            "colab_cu" | "colab" | "colab_cli" => Some(Self::ColabCu),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => Some(Self::GeminiCli),
            "gemini_web_tasks"
            | "gemini_tasks"
            | "gemini_web_chat"
            | "gemini_chat"
            | "gemini_web_notebook"
            | "gemini_notebook"
            | "gemini_web_agent"
            | "gemini_agent"
            | "gemini"
            | "notebook"
            | "notebooklm" => Some(Self::GeminiWebTasks),
            "chatgpt_codex_responses" | "chatgpt" | "chatgpt_oauth" => {
                Some(Self::ChatgptCodexResponses)
            }
            "codex_acp" | "codex-acp" | "codex" | "codex_app_server" => Some(Self::CodexAcp),
            "anthropic_api_key" | "anthropic" | "anthropic_api" => Some(Self::AnthropicApiKey),
            "claude_subscription" | "claude" | "claude_code" | "claude-cli" => {
                Some(Self::ClaudeSubscription)
            }
            "opencode" | "opencode_acp" | "opencode-acp" => Some(Self::OpenCode),
            "openrouter_api" | "openrouter" | "openrouter_api_key" => Some(Self::OpenRouterApi),
            "platform_api" | "platform" | "platform_api_key" | "openai_api" => {
                Some(Self::PlatformApi)
            }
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

/// Parse any canonical or alias surface slug into a strongly typed `PoolSurfaceKind`.
pub fn parse_surface_kind(slug: &str) -> Option<PoolSurfaceKind> {
    PoolSurfaceKind::from_slug(slug)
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

fn default_trip_count() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

/// Strictly separates bridge disconnects (502) from 429 rate limits, pacing cooldowns,
/// window exhaustion, and escalating abuse/ToS circuit breakers.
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
    Cooldown {
        reset_at_unix: u64,
        #[serde(default)]
        reason: String,
    },
    Exhausted {
        reset_at_unix: u64,
    },
    CircuitOpen {
        tripped_unix: u64,
        reset_at_unix: u64,
        #[serde(default = "default_trip_count")]
        trip_count: u32,
        #[serde(default = "default_true")]
        requires_manual_reset: bool,
        reason: String,
    },
    Unauthenticated,
}

impl PoolHealthState {
    pub fn is_routable_at(&self, now_unix: u64) -> bool {
        match self {
            Self::Healthy => true,
            Self::RateLimited { retry_after_unix } => now_unix >= *retry_after_unix,
            Self::Cooldown { reset_at_unix, .. } => now_unix >= *reset_at_unix,
            Self::Exhausted { reset_at_unix } => now_unix >= *reset_at_unix,
            Self::CircuitOpen {
                reset_at_unix,
                requires_manual_reset,
                ..
            } => !*requires_manual_reset && now_unix >= *reset_at_unix,
            Self::Disconnected { .. } | Self::Unauthenticated => false,
        }
    }

    pub fn is_hard_breaker(&self) -> bool {
        matches!(self, Self::CircuitOpen { .. })
    }

    pub fn active_limit_until(&self, now_unix: u64) -> Option<u64> {
        match self {
            Self::CircuitOpen {
                reset_at_unix,
                requires_manual_reset,
                ..
            } if *requires_manual_reset || now_unix < *reset_at_unix => Some(*reset_at_unix),
            Self::RateLimited { retry_after_unix } if now_unix < *retry_after_unix => {
                Some(*retry_after_unix)
            }
            Self::Cooldown { reset_at_unix, .. } if now_unix < *reset_at_unix => {
                Some(*reset_at_unix)
            }
            Self::Exhausted { reset_at_unix } if now_unix < *reset_at_unix => Some(*reset_at_unix),
            _ => None,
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

impl QuotaWindow {
    /// Effective headroom at `now_unix`, treating non-finite values as `0.0`, clamping
    /// to `0.0..=1.0`, and lifting expired routable limit/reset windows to cautious
    /// probe headroom (`0.25`) so elapsed zero-headroom windows do not deadlock routing.
    pub fn effective_headroom_at(&self, now_unix: u64) -> f64 {
        let raw = if self.headroom.is_finite() {
            self.headroom.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let window_expired = self.health.is_routable_at(now_unix)
            && (!matches!(self.health, PoolHealthState::Healthy)
                || self.reset_at_unix.is_some_and(|reset_at| now_unix >= reset_at));
        if window_expired {
            raw.max(0.25)
        } else {
            raw
        }
    }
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

fn sanitize_min_headroom(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

fn sanitize_weight(w: f64) -> f64 {
    if w.is_finite() {
        w.max(0.0)
    } else {
        0.0
    }
}

fn compute_pool_utility_with_headroom(
    window: &QuotaWindow,
    headroom: f64,
    weights: UtilityWeights,
) -> f64 {
    let marginal = if window.marginal_usd.is_finite() {
        window.marginal_usd.max(0.0)
    } else {
        0.0
    };
    let headroom = if headroom.is_finite() {
        headroom.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let queue = f64::from(window.queue_depth);
    let ewma = if window.ewma_latency_ms.is_finite() {
        window.ewma_latency_ms.max(1.0)
    } else {
        default_ewma_ms()
    };
    let l_ref = if weights.l_ref_ms.is_finite() {
        weights.l_ref_ms.max(1.0)
    } else {
        2500.0
    };

    let u = (sanitize_weight(weights.w_cost) / (1.0 + marginal))
        + (sanitize_weight(weights.w_head) * headroom)
        + (sanitize_weight(weights.w_queue) / (1.0 + queue))
        + (sanitize_weight(weights.w_lat) / (1.0 + (ewma / l_ref)));
    if u.is_finite() {
        u
    } else {
        0.0
    }
}

/// Score a single candidate pool with the Elastic Utility function.
pub fn compute_pool_utility(window: &QuotaWindow, weights: UtilityWeights) -> f64 {
    compute_pool_utility_with_headroom(window, window.headroom, weights)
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
            let mut u = compute_pool_utility_with_headroom(
                &c.window,
                c.window.effective_headroom_at(now_unix),
                weights,
            );
            if req.require_structured_schema {
                if let Some(cap) = &c.capability {
                    if cap.structured_output_mode == StructuredOutputMode::JsonObjectOnly {
                        u *= 0.85;
                    }
                }
            }
            ScoredPool {
                pool_id: c.pool.pool_id.clone(),
                utility: if u.is_finite() { u } else { 0.0 },
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        b.utility
            .total_cmp(&a.utility)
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
        .map(|srv| {
            let diff = i128::from(local_now_unix) - i128::from(srv);
            diff.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        })
        .unwrap_or(0);

    let mut obs = PassiveQuotaObservation {
        server_clock_skew_secs: skew,
        ..Default::default()
    };

    let parse_nonneg_f64 = |raw: &str| -> Option<f64> {
        raw.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
    };

    struct BucketReading {
        remaining: Option<f64>,
        limit: Option<f64>,
        headroom: Option<f64>,
        reset_unix: Option<u64>,
    }

    let bucket_defs: [(&str, &str, &str); 5] = [
        (
            "x-ratelimit-remaining-requests",
            "x-ratelimit-limit-requests",
            "x-ratelimit-reset-requests",
        ),
        (
            "x-ratelimit-remaining-tokens",
            "x-ratelimit-limit-tokens",
            "x-ratelimit-reset-tokens",
        ),
        (
            "x-ratelimit-remaining",
            "x-ratelimit-limit",
            "x-ratelimit-reset",
        ),
        (
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-reset",
        ),
        (
            "anthropic-ratelimit-tokens-remaining",
            "anthropic-ratelimit-tokens-limit",
            "anthropic-ratelimit-tokens-reset",
        ),
    ];

    let mut buckets: Vec<BucketReading> = Vec::new();
    for (rem_key, lim_key, reset_key) in bucket_defs {
        let remaining = get_ci(rem_key).and_then(parse_nonneg_f64);
        let limit = get_ci(lim_key).and_then(parse_nonneg_f64);
        let reset_unix =
            get_ci(reset_key).and_then(|raw| parse_duration_or_unix(raw, local_now_unix, skew));
        if remaining.is_none() && limit.is_none() && reset_unix.is_none() {
            continue;
        }
        let headroom = match (remaining, limit) {
            (Some(rem), Some(lim)) if lim > 0.0 => Some((rem / lim).clamp(0.0, 1.0)),
            (Some(rem), _) if rem <= 0.0 => Some(0.0),
            _ => None,
        };
        buckets.push(BucketReading {
            remaining,
            limit,
            headroom,
            reset_unix,
        });
    }

    // Select the most constrained matched bucket without cross-contaminating mismatched
    // request vs token headers (e.g. `remaining-requests` paired with `limit-tokens`).
    let binding_bucket = buckets
        .iter()
        .filter(|b| b.headroom.is_some())
        .min_by(|a, b| {
            let ah = a.headroom.unwrap_or(1.0);
            let bh = b.headroom.unwrap_or(1.0);
            ah.total_cmp(&bh)
                .then_with(|| b.reset_unix.unwrap_or(0).cmp(&a.reset_unix.unwrap_or(0)))
        })
        .or_else(|| buckets.iter().find(|b| b.remaining.is_some()))
        .or_else(|| buckets.iter().find(|b| b.limit.is_some()));

    if let Some(bucket) = binding_bucket {
        obs.remaining_units = bucket.remaining;
        obs.total_units = bucket.limit;
        obs.headroom = bucket.headroom;
    }

    let retry_after_ms_unix = get_ci("retry-after-ms")
        .or_else(|| get_ci("x-retry-after-ms"))
        .and_then(|raw| parse_ms_delay_unix(raw, local_now_unix));

    let retry_after_unix = get_ci("retry-after").and_then(|raw| {
        if let Ok(secs) = raw.parse::<u64>() {
            Some(local_now_unix.saturating_add(secs))
        } else if let Ok(secs_f) = raw.parse::<f64>() {
            if secs_f.is_finite() && secs_f >= 0.0 {
                Some(local_now_unix.saturating_add(secs_f.ceil() as u64))
            } else {
                None
            }
        } else {
            parse_imf_fixdate_unix(raw)
                .or_else(|| parse_rfc3339_unix(raw))
                .map(|srv_ts| apply_skew(srv_ts, skew))
                .or_else(|| parse_compact_duration_secs(raw).map(|s| local_now_unix.saturating_add(s)))
        }
    });

    let reset_header_unix = if status == 429 {
        buckets
            .iter()
            .filter(|b| b.remaining.is_some_and(|r| r <= 0.0))
            .filter_map(|b| b.reset_unix)
            .max()
            .or_else(|| binding_bucket.and_then(|b| b.reset_unix))
            .or_else(|| buckets.iter().filter_map(|b| b.reset_unix).max())
    } else {
        binding_bucket
            .and_then(|b| b.reset_unix)
            .or_else(|| buckets.iter().filter_map(|b| b.reset_unix).max())
    };

    let body_retry_unix = body_text.and_then(|txt| parse_body_retry_unix(txt, local_now_unix, skew));

    obs.reset_at_unix = retry_after_unix
        .or(retry_after_ms_unix)
        .or(reset_header_unix)
        .or(body_retry_unix);

    let any_bucket_zero = buckets
        .iter()
        .any(|b| b.remaining.is_some_and(|r| r <= 0.0));

    obs.health = match status {
        200..=299 => Some(PoolHealthState::Healthy),
        401 | 403 => Some(PoolHealthState::Unauthenticated),
        402 => Some(PoolHealthState::Exhausted {
            reset_at_unix: obs
                .reset_at_unix
                .unwrap_or_else(|| local_now_unix.saturating_add(BILLING_EXHAUSTION_COOLDOWN_SECS)),
        }),
        429 => {
            let until = obs
                .reset_at_unix
                .unwrap_or_else(|| local_now_unix.saturating_add(60));
            if any_bucket_zero || obs.remaining_units.is_some_and(|r| r <= 0.0) {
                Some(PoolHealthState::Exhausted {
                    reset_at_unix: until,
                })
            } else {
                Some(PoolHealthState::RateLimited {
                    retry_after_unix: until,
                })
            }
        }
        529 => Some(PoolHealthState::RateLimited {
            retry_after_unix: obs
                .reset_at_unix
                .unwrap_or_else(|| local_now_unix.saturating_add(60)),
        }),
        502..=504 => Some(PoolHealthState::Disconnected {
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

fn parse_ms_delay_unix(raw: &str, local_now_unix: u64) -> Option<u64> {
    let trimmed = raw.trim().trim_end_matches("ms").trim();
    let v = trimmed.parse::<f64>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let secs = if v == 0.0 {
        0
    } else {
        (v / 1000.0).ceil().max(1.0) as u64
    };
    Some(local_now_unix.saturating_add(secs))
}

fn parse_duration_or_unix(raw: &str, local_now_unix: u64, skew: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        if n > 1_000_000_000_000 {
            return Some(apply_skew(n / 1000, skew));
        }
        if n > 1_000_000_000 {
            return Some(apply_skew(n, skew));
        }
        return Some(local_now_unix.saturating_add(n));
    }
    if let Some(ts) = parse_rfc3339_unix(trimmed) {
        return Some(apply_skew(ts, skew));
    }
    if let Some(ts) = parse_imf_fixdate_unix(trimmed) {
        return Some(apply_skew(ts, skew));
    }
    if let Some(secs) = parse_compact_duration_secs(trimmed) {
        return Some(local_now_unix.saturating_add(secs));
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            let n = f.ceil() as u64;
            if n > 1_000_000_000_000 {
                return Some(apply_skew(n / 1000, skew));
            }
            if n > 1_000_000_000 {
                return Some(apply_skew(n, skew));
            }
            return Some(local_now_unix.saturating_add(n));
        }
    }
    None
}

fn parse_compact_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    let mut total_ms = 0.0_f64;
    let mut matched = false;

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let num_start = idx;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while idx < bytes.len() {
            let b = bytes[idx];
            if b.is_ascii_digit() {
                saw_digit = true;
                idx += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                idx += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            return None;
        }
        let val: f64 = s[num_start..idx].parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let unit_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
            idx += 1;
        }
        let unit = s[unit_start..idx].to_ascii_lowercase();
        let part_ms = match unit.as_str() {
            "ms" => val,
            "s" => val * 1_000.0,
            "m" => val * 60_000.0,
            "h" => val * 3_600_000.0,
            "d" => val * 86_400_000.0,
            _ => return None,
        };
        total_ms += part_ms;
        if !total_ms.is_finite() {
            return None;
        }
        matched = true;
    }

    if !matched {
        return None;
    }
    let rounded_ms = total_ms.ceil().min(u64::MAX as f64) as u64;
    let secs = if rounded_ms == 0 {
        0
    } else {
        rounded_ms.saturating_add(999) / 1000
    };
    Some(secs)
}

fn parse_json_timestamp_or_duration(
    val: &serde_json::Value,
    local_now_unix: u64,
    skew: i64,
) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        if n > 1_000_000_000_000 {
            return Some(apply_skew(n / 1000, skew));
        }
        if n > 1_000_000_000 {
            return Some(apply_skew(n, skew));
        }
        return Some(local_now_unix.saturating_add(n));
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f >= 0.0 {
            let n = f.ceil() as u64;
            if n > 1_000_000_000_000 {
                return Some(apply_skew(n / 1000, skew));
            }
            if n > 1_000_000_000 {
                return Some(apply_skew(n, skew));
            }
            return Some(local_now_unix.saturating_add(n));
        }
    }
    if let Some(s) = val.as_str() {
        return parse_duration_or_unix(s, local_now_unix, skew);
    }
    None
}

fn parse_json_ms_delay(val: &serde_json::Value, local_now_unix: u64) -> Option<u64> {
    if let Some(ms) = val.as_u64() {
        let secs = if ms == 0 { 0 } else { ms.div_ceil(1000).max(1) };
        return Some(local_now_unix.saturating_add(secs));
    }
    if let Some(ms) = val.as_f64() {
        if ms.is_finite() && ms >= 0.0 {
            let secs = if ms == 0.0 {
                0
            } else {
                (ms / 1000.0).ceil().max(1.0) as u64
            };
            return Some(local_now_unix.saturating_add(secs));
        }
    }
    if let Some(s) = val.as_str() {
        return parse_ms_delay_unix(s, local_now_unix);
    }
    None
}

fn parse_json_retry_unix(
    val: &serde_json::Value,
    local_now_unix: u64,
    skew: i64,
) -> Option<u64> {
    for ptr in [
        "/error/retry_after_ms",
        "/error/retryAfterMs",
        "/retry_after_ms",
        "/retryAfterMs",
        "/data/retryAfterMs",
        "/data/retry_after_ms",
    ] {
        if let Some(v) = val.pointer(ptr) {
            if let Some(ts) = parse_json_ms_delay(v, local_now_unix) {
                return Some(ts);
            }
        }
    }
    for ptr in [
        "/error/reset_at",
        "/error/resets_at",
        "/error/resetAt",
        "/error/resetsAt",
        "/reset_at",
        "/resets_at",
        "/resetAt",
        "/resetsAt",
        "/data/resetsAt",
        "/data/resetAt",
        "/data/resets_at",
        "/data/reset_at",
    ] {
        if let Some(v) = val.pointer(ptr) {
            if let Some(ts) = parse_json_timestamp_or_duration(v, local_now_unix, skew) {
                return Some(ts);
            }
        }
    }
    if let Some(details) = val.pointer("/error/details").and_then(|v| v.as_array()) {
        for item in details {
            for key in ["retryAfterMs", "retry_after_ms"] {
                if let Some(v) = item.get(key) {
                    if let Some(ts) = parse_json_ms_delay(v, local_now_unix) {
                        return Some(ts);
                    }
                }
            }
            for key in ["retryDelay", "resetsAt", "resetAt", "resets_at", "reset_at"] {
                if let Some(v) = item.get(key) {
                    if let Some(ts) = parse_json_timestamp_or_duration(v, local_now_unix, skew) {
                        return Some(ts);
                    }
                }
            }
            if let Some(meta) = item.get("metadata") {
                for key in ["quotaResetDelay", "retryDelay", "resetsAt", "resetAt"] {
                    if let Some(v) = meta.get(key) {
                        if let Some(ts) = parse_json_timestamp_or_duration(v, local_now_unix, skew)
                        {
                            return Some(ts);
                        }
                    }
                }
            }
        }
    }
    for ptr in [
        "/error/retryDelay",
        "/retryDelay",
        "/error/retry_after",
        "/error/retryAfter",
        "/retry_after",
        "/retryAfter",
        "/data/retryAfter",
        "/data/retry_after",
    ] {
        if let Some(v) = val.pointer(ptr) {
            if let Some(ts) = parse_json_timestamp_or_duration(v, local_now_unix, skew) {
                return Some(ts);
            }
        }
    }
    None
}

fn find_kv_value<'a>(text: &'a str, lower: &str, key_lower: &str) -> Option<&'a str> {
    let bytes = text.as_bytes();
    for (idx, _) in lower.match_indices(key_lower) {
        if idx > 0 {
            let prev = bytes[idx - 1];
            if prev.is_ascii_alphanumeric() {
                continue;
            }
        }
        let mut i = idx + key_lower.len();
        if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
            i += 1;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'=' && bytes[i] != b':') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quoted = i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'');
        let quote_byte = if quoted { bytes[i] } else { 0 };
        if quoted {
            i += 1;
        }
        let start = i;
        while i < bytes.len() {
            let b = bytes[i];
            if quoted {
                if b == quote_byte {
                    break;
                }
            } else if b.is_ascii_whitespace()
                || matches!(b, b',' | b'}' | b']' | b')' | b';' | b'"' | b'\'')
            {
                break;
            }
            i += 1;
        }
        let candidate = text[start..i].trim();
        if !candidate.is_empty() {
            return Some(candidate);
        }
    }
    None
}

fn extract_retry_unix_from_text(text: &str, local_now_unix: u64, skew: i64) -> Option<u64> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(ts) = parse_json_retry_unix(&val, local_now_unix, skew) {
            return Some(ts);
        }
    } else if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text[start..=end]) {
                if let Some(ts) = parse_json_retry_unix(&val, local_now_unix, skew) {
                    return Some(ts);
                }
            }
        }
    }

    let lower = text.to_ascii_lowercase();
    for key in ["retry-after-ms", "retry_after_ms", "retryafterms"] {
        if let Some(raw_val) = find_kv_value(text, &lower, key) {
            if let Some(ts) = parse_ms_delay_unix(raw_val, local_now_unix) {
                return Some(ts);
            }
        }
    }
    for key in [
        "resets_at_unix",
        "reset_at_unix",
        "resets_at",
        "reset_at",
        "resetsat",
        "resetat",
    ] {
        if let Some(raw_val) = find_kv_value(text, &lower, key) {
            if let Some(ts) = parse_duration_or_unix(raw_val, local_now_unix, skew) {
                return Some(ts);
            }
        }
    }
    for key in [
        "retry-after",
        "retry_after",
        "retryafter",
        "retrydelay",
        "retry_delay",
    ] {
        if let Some(raw_val) = find_kv_value(text, &lower, key) {
            if let Some(ts) = parse_duration_or_unix(raw_val, local_now_unix, skew) {
                return Some(ts);
            }
        }
    }
    None
}

fn parse_body_retry_unix(body: &str, local_now_unix: u64, skew: i64) -> Option<u64> {
    extract_retry_unix_from_text(body, local_now_unix, skew)
}

/// Parse an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z` or `±HH:MM`) into UTC unix seconds.
pub fn parse_rfc3339_unix(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let sep_idx = s.find('T').or_else(|| s.find('t'))?;
    let date_part = &s[..sep_idx];
    let rest = &s[sep_idx + 1..];

    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time_and_frac, offset_secs): (&str, i64) =
        if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
            (stripped, 0)
        } else if let Some(pos) = rest.rfind(['+', '-']) {
            let tz = &rest[pos + 1..];
            let sign: i64 = if rest.as_bytes()[pos] == b'-' { -1 } else { 1 };
            let mut tz_it = tz.split(':');
            let tz_h: i64 = tz_it.next()?.parse().ok()?;
            let tz_m: i64 = tz_it.next()?.parse().ok()?;
            if tz_it.next().is_some() || !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
                return None;
            }
            (&rest[..pos], sign * (tz_h * 3600 + tz_m * 60))
        } else {
            return None;
        };

    let time_part = time_and_frac
        .split_once('.')
        .map_or(time_and_frac, |(main, _)| main);
    let mut hms = time_part.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    let hms_secs = hour
        .checked_mul(3600)?
        .checked_add(min.checked_mul(60)?)?
        .checked_add(sec)?;
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::try_from(hms_secs).ok()?)?;
    let utc_secs = local_secs.checked_sub(offset_secs)?;
    u64::try_from(utc_secs).ok()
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
    let days_u64 = u64::try_from(days).ok()?;
    let hms_secs = hour
        .checked_mul(3600)?
        .checked_add(min.checked_mul(60)?)?
        .checked_add(sec)?;
    days_u64.checked_mul(86_400)?.checked_add(hms_secs)
}

fn is_leap_year(year: i64) -> bool {
    (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0) || year.rem_euclid(400) == 0
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=9_999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let y = year.checked_sub(if month <= 2 { 1 } else { 0 })?;
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let doe_i64 = i64::try_from(doe).ok()?;
    era.checked_mul(146_097)?
        .checked_add(doe_i64)?
        .checked_sub(719_468)
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn u64_to_sql_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn parse_health_json_fail_closed(health_raw: &str) -> PoolHealthState {
    serde_json::from_str::<PoolHealthState>(health_raw).unwrap_or_else(|_| {
        PoolHealthState::Disconnected {
            since_unix: 0,
            reason: "unparseable health_json".into(),
        }
    })
}

fn normalize_enum_token(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// Machine-wide portfolio routing strategy governing subscription-value optimization,
/// balanced elastic spreading, and strict zero-retention privacy enforcement.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    #[default]
    MaxSubscriptionValue,
    BalancedElastic,
    StrictZeroRetention,
}

impl RoutingStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxSubscriptionValue => "max_subscription_value",
            Self::BalancedElastic => "balanced_elastic",
            Self::StrictZeroRetention => "strict_zero_retention",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MaxSubscriptionValue => "Max Subscription Value",
            Self::BalancedElastic => "Balanced Elastic",
            Self::StrictZeroRetention => "Strict Zero-Retention",
        }
    }
}

impl fmt::Display for RoutingStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoutingStrategy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match normalize_enum_token(s).as_str() {
            "max_subscription_value"
            | "max_value"
            | "subscription_first"
            | "sub_first"
            | "maxsubscriptionvalue" => Ok(Self::MaxSubscriptionValue),
            "balanced_elastic" | "balanced" | "spread" | "balancedelastic" => {
                Ok(Self::BalancedElastic)
            }
            "strict_zero_retention"
            | "zero_retention"
            | "strict"
            | "confidential"
            | "strictzeroretention" => Ok(Self::StrictZeroRetention),
            other => Err(format!(
                "invalid routing_strategy '{other}': expected max_subscription_value, balanced_elastic, or strict_zero_retention"
            )),
        }
    }
}

/// Detected consumer browser subscription tier for adaptive safe Browser-ACP envelopes.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BrowserPlanTier {
    #[default]
    Standard,
    Pro,
    Ultra,
}

impl BrowserPlanTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Pro => "pro",
            Self::Ultra => "ultra",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Pro => "Google AI Pro",
            Self::Ultra => "Google AI Ultra",
        }
    }

    pub fn recommended_preset(self) -> BrowserBudgetPreset {
        match self {
            Self::Standard => BrowserBudgetPreset::Conservative,
            Self::Pro => BrowserBudgetPreset::BalancedPro,
            Self::Ultra => BrowserBudgetPreset::PowerUltra,
        }
    }
}

impl fmt::Display for BrowserPlanTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BrowserPlanTier {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match normalize_enum_token(s).as_str() {
            "standard" | "free" | "basic" => Ok(Self::Standard),
            "pro"
            | "advanced"
            | "ai_pro"
            | "google_ai_pro"
            | "gemini_advanced"
            | "gemini_pro" => Ok(Self::Pro),
            "ultra"
            | "ai_ultra"
            | "ai_ultra_5x"
            | "ai_ultra_20x"
            | "google_ai_ultra"
            | "gemini_ultra"
            | "google_one_ai_ultra" => Ok(Self::Ultra),
            other => Err(format!(
                "invalid browser_plan_tier '{other}': expected standard, pro, or ultra"
            )),
        }
    }
}

/// Adaptive safe Browser-ACP budget preset clamped within immutable ToS safety bounds.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BrowserBudgetPreset {
    Conservative,
    BalancedPro,
    PowerUltra,
    #[default]
    Auto,
}

impl BrowserBudgetPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::BalancedPro => "balanced_pro",
            Self::PowerUltra => "power_ultra",
            Self::Auto => "auto",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Conservative => "Conservative (6/h, 20/d, 60s)",
            Self::BalancedPro => "Balanced Pro (10/h, 40/d, 45s)",
            Self::PowerUltra => "Power Ultra (12/h, 60/d, 45s)",
            Self::Auto => "Auto (Match Detected Plan)",
        }
    }

    pub fn resolve_concrete(self, detected_plan: Option<BrowserPlanTier>) -> Self {
        match self {
            Self::Auto => detected_plan
                .map(BrowserPlanTier::recommended_preset)
                .unwrap_or(Self::Conservative),
            other => other,
        }
    }

    /// Returns `(hourly_cap, daily_cap, min_launch_spacing_ms)` clamped within immutable ToS bounds.
    pub fn limits(self, detected_plan: Option<BrowserPlanTier>) -> (u32, u32, u64) {
        let (hourly, daily, spacing_ms) = match self.resolve_concrete(detected_plan) {
            Self::Conservative | Self::Auto => (6, 20, 60_000),
            Self::BalancedPro => (10, 40, 45_000),
            Self::PowerUltra => (12, 60, 45_000),
        };
        (
            hourly.clamp(1, BROWSER_TOS_MAX_HOURLY_CAP),
            daily.clamp(1, BROWSER_TOS_MAX_DAILY_CAP),
            spacing_ms.max(BROWSER_TOS_MIN_LAUNCH_SPACING_MS),
        )
    }
}

impl fmt::Display for BrowserBudgetPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BrowserBudgetPreset {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match normalize_enum_token(s).as_str() {
            "conservative" | "safe" => Ok(Self::Conservative),
            "balanced_pro" | "pro" | "balanced" | "balancedpro" => Ok(Self::BalancedPro),
            "power_ultra" | "ultra" | "power" | "powerultra" => Ok(Self::PowerUltra),
            "auto" | "auto_plan" | "autoplan" => Ok(Self::Auto),
            other => Err(format!(
                "invalid browser_budget_preset '{other}': expected conservative, balanced_pro, power_ultra, or auto"
            )),
        }
    }
}

/// Workload classification used to score subscription vs browser vs API surfaces.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    #[default]
    BrainTurn,
    DeepWorkcell,
    ResearchSynthesis,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BrainTurn => "brain_turn",
            Self::DeepWorkcell => "deep_workcell",
            Self::ResearchSynthesis => "research_synthesis",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::BrainTurn => "Brain Turn",
            Self::DeepWorkcell => "Deep Workcell",
            Self::ResearchSynthesis => "Research Synthesis",
        }
    }
}

impl fmt::Display for WorkloadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkloadKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match normalize_enum_token(s).as_str() {
            "brain_turn" | "brain" | "brainturn" => Ok(Self::BrainTurn),
            "deep_workcell" | "workcell" | "deep" | "deepworkcell" => Ok(Self::DeepWorkcell),
            "research_synthesis" | "research" | "synthesis" | "deep_research"
            | "researchsynthesis" => Ok(Self::ResearchSynthesis),
            other => Err(format!(
                "invalid workload_kind '{other}': expected brain_turn, deep_workcell, or research_synthesis"
            )),
        }
    }
}

/// Execution lane classification for cross-process quota & safety governance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceLaneKind {
    BrainDirectWire,
    BrainAcp,
    WorkcellAcp,
    WorkcellBrowser,
}

impl SurfaceLaneKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BrainDirectWire => "brain_direct_wire",
            Self::BrainAcp => "brain_acp",
            Self::WorkcellAcp => "workcell_acp",
            Self::WorkcellBrowser => "workcell_browser",
        }
    }
}

/// Conservative ToS-compliant concurrency, launch spacing, velocity, and circuit-breaker
/// safety envelope for a vendor surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceSafetyEnvelope {
    pub surface: PoolSurfaceKind,
    pub max_concurrent_inflight: u32,
    pub hard_max_concurrent_inflight: u32,
    pub min_launch_spacing_ms: u64,
    pub max_requests_per_minute: Option<u32>,
    pub max_requests_per_hour: Option<u32>,
    pub max_requests_per_day: Option<u32>,
    pub min_rate_limit_cooldown_secs: u64,
    pub min_exhaustion_cooldown_secs: u64,
    pub abuse_breaker_base_secs: u64,
    pub abuse_breaker_max_secs: u64,
    pub volume_tier: u8,
}

impl SurfaceSafetyEnvelope {
    pub fn default_for(kind: PoolSurfaceKind) -> Self {
        match kind {
            PoolSurfaceKind::GeminiWebTasks => Self {
                surface: kind,
                max_concurrent_inflight: BROWSER_TOS_MAX_CONCURRENT,
                hard_max_concurrent_inflight: BROWSER_TOS_MAX_CONCURRENT,
                min_launch_spacing_ms: 60_000,
                max_requests_per_minute: Some(BROWSER_TOS_MAX_PER_MINUTE),
                max_requests_per_hour: Some(6),
                max_requests_per_day: Some(20),
                min_rate_limit_cooldown_secs: 600,
                min_exhaustion_cooldown_secs: 3_600,
                abuse_breaker_base_secs: BROWSER_TOS_BREAKER_BASE_SECS,
                abuse_breaker_max_secs: BROWSER_TOS_BREAKER_MAX_SECS,
                volume_tier: 0,
            },
            PoolSurfaceKind::Antigravity
            | PoolSurfaceKind::GeminiCli
            | PoolSurfaceKind::ClaudeSubscription
            | PoolSurfaceKind::OpenCode
            | PoolSurfaceKind::CodexAcp => Self {
                surface: kind,
                max_concurrent_inflight: 2,
                hard_max_concurrent_inflight: 3,
                min_launch_spacing_ms: 3_000,
                max_requests_per_minute: Some(6),
                max_requests_per_hour: Some(60),
                max_requests_per_day: Some(300),
                min_rate_limit_cooldown_secs: 180,
                min_exhaustion_cooldown_secs: 1_800,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 1,
            },
            PoolSurfaceKind::ChatgptCodexResponses => Self {
                surface: kind,
                max_concurrent_inflight: 2,
                hard_max_concurrent_inflight: 3,
                min_launch_spacing_ms: 2_000,
                max_requests_per_minute: Some(8),
                max_requests_per_hour: Some(90),
                max_requests_per_day: Some(450),
                min_rate_limit_cooldown_secs: 120,
                min_exhaustion_cooldown_secs: 3_600,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 1,
            },
            PoolSurfaceKind::GeminiApiCredits | PoolSurfaceKind::PlatformApi => Self {
                surface: kind,
                max_concurrent_inflight: 6,
                hard_max_concurrent_inflight: 16,
                min_launch_spacing_ms: 250,
                max_requests_per_minute: Some(60),
                max_requests_per_hour: None,
                max_requests_per_day: None,
                min_rate_limit_cooldown_secs: 30,
                min_exhaustion_cooldown_secs: 1_800,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 2,
            },
            PoolSurfaceKind::AnthropicApiKey | PoolSurfaceKind::OpenRouterApi => Self {
                surface: kind,
                max_concurrent_inflight: 4,
                hard_max_concurrent_inflight: 12,
                min_launch_spacing_ms: 350,
                max_requests_per_minute: Some(45),
                max_requests_per_hour: None,
                max_requests_per_day: None,
                min_rate_limit_cooldown_secs: 30,
                min_exhaustion_cooldown_secs: 1_800,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 2,
            },
            PoolSurfaceKind::LocalLlm => Self {
                surface: kind,
                max_concurrent_inflight: 4,
                hard_max_concurrent_inflight: 32,
                min_launch_spacing_ms: 0,
                max_requests_per_minute: None,
                max_requests_per_hour: None,
                max_requests_per_day: None,
                min_rate_limit_cooldown_secs: 10,
                min_exhaustion_cooldown_secs: 60,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 3,
            },
            PoolSurfaceKind::ColabCu => Self {
                surface: kind,
                max_concurrent_inflight: 2,
                hard_max_concurrent_inflight: 16,
                min_launch_spacing_ms: 100,
                max_requests_per_minute: None,
                max_requests_per_hour: None,
                max_requests_per_day: None,
                min_rate_limit_cooldown_secs: 30,
                min_exhaustion_cooldown_secs: 1_800,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 3,
            },
            PoolSurfaceKind::RemoteEndpoint => Self {
                surface: kind,
                max_concurrent_inflight: 6,
                hard_max_concurrent_inflight: 64,
                min_launch_spacing_ms: 0,
                max_requests_per_minute: None,
                max_requests_per_hour: None,
                max_requests_per_day: None,
                min_rate_limit_cooldown_secs: 15,
                min_exhaustion_cooldown_secs: 300,
                abuse_breaker_base_secs: 21_600,
                abuse_breaker_max_secs: 86_400,
                volume_tier: 3,
            },
        }
    }

    /// Resolve effective safety envelope for `kind`, honoring hardware slot counts
    /// (`included_units` for self-hosted/paid manifests) and `AI_PERSONAS_SURFACE_MAX_CONCURRENCY_<SLUG>`
    /// strictly clamped within `1..=hard_max_concurrent_inflight`, while enforcing
    /// immutable ToS floors for `GeminiWebTasks` (defaulting to the Conservative browser preset).
    pub fn resolve(kind: PoolSurfaceKind, included_units: Option<f64>) -> Self {
        Self::resolve_with_browser_preset(
            kind,
            included_units,
            BrowserBudgetPreset::Conservative,
            None,
        )
    }

    /// Resolve effective safety envelope for `kind` with an adaptive `BrowserBudgetPreset`
    /// and optional detected `BrowserPlanTier`, always enforcing immutable ToS ceilings/floors
    /// (`max_concurrent=1`, `rpm=1`, `spacing>=45_000ms` [or `0` in `#[cfg(test)]`],
    /// `hourly in 1..=15`, `daily in 1..=75`, `breaker 6h..=24h`).
    pub fn resolve_with_browser_preset(
        kind: PoolSurfaceKind,
        included_units: Option<f64>,
        preset: BrowserBudgetPreset,
        detected_plan: Option<BrowserPlanTier>,
    ) -> Self {
        let mut env = Self::default_for(kind);

        if matches!(
            kind.privacy_tier(),
            PrivacyTier::SelfHostedPrivate | PrivacyTier::PaidApiZeroRetention
        ) {
            if let Some(units) = included_units.filter(|u| u.is_finite() && *u >= 1.0) {
                env.max_concurrent_inflight =
                    (units.floor() as u32).clamp(1, env.hard_max_concurrent_inflight);
            }
        }

        let env_key = format!(
            "AI_PERSONAS_SURFACE_MAX_CONCURRENCY_{}",
            kind.surface_slug().to_ascii_uppercase()
        );
        if let Ok(raw) = std::env::var(&env_key) {
            if let Ok(parsed) = raw.trim().parse::<u32>() {
                env.max_concurrent_inflight = parsed.clamp(1, env.hard_max_concurrent_inflight);
            }
        }

        if kind == PoolSurfaceKind::GeminiWebTasks {
            let (preset_hourly, preset_daily, preset_spacing_ms) = preset.limits(detected_plan);
            env.max_concurrent_inflight = BROWSER_TOS_MAX_CONCURRENT;
            env.hard_max_concurrent_inflight = BROWSER_TOS_MAX_CONCURRENT;
            env.min_launch_spacing_ms = preset_spacing_ms.max(BROWSER_TOS_MIN_LAUNCH_SPACING_MS);
            env.max_requests_per_minute = Some(BROWSER_TOS_MAX_PER_MINUTE);
            env.max_requests_per_hour = Some(preset_hourly.clamp(1, BROWSER_TOS_MAX_HOURLY_CAP));
            env.max_requests_per_day = Some(preset_daily.clamp(1, BROWSER_TOS_MAX_DAILY_CAP));

            if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_COOLDOWN_SECS") {
                if let Ok(secs) = raw.trim().parse::<u64>() {
                    #[cfg(test)]
                    {
                        if secs == 0 {
                            env.min_launch_spacing_ms = 0;
                        } else {
                            env.min_launch_spacing_ms = secs
                                .saturating_mul(1000)
                                .max(BROWSER_TOS_MIN_LAUNCH_SPACING_MS);
                        }
                    }
                    #[cfg(not(test))]
                    {
                        env.min_launch_spacing_ms = secs
                            .saturating_mul(1000)
                            .max(BROWSER_TOS_MIN_LAUNCH_SPACING_MS);
                    }
                }
            }
            if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_HOURLY_CAP") {
                if let Ok(cap) = raw.trim().parse::<u32>() {
                    env.max_requests_per_hour = Some(cap.clamp(1, BROWSER_TOS_MAX_HOURLY_CAP));
                }
            }
            if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_DAILY_CAP") {
                if let Ok(cap) = raw.trim().parse::<u32>() {
                    env.max_requests_per_day = Some(cap.clamp(1, BROWSER_TOS_MAX_DAILY_CAP));
                }
            }

            // Immutable ToS locks.
            env.max_concurrent_inflight = BROWSER_TOS_MAX_CONCURRENT;
            env.hard_max_concurrent_inflight = BROWSER_TOS_MAX_CONCURRENT;
            env.max_requests_per_minute = Some(BROWSER_TOS_MAX_PER_MINUTE);
            env.max_requests_per_hour = Some(
                env.max_requests_per_hour
                    .unwrap_or(preset_hourly)
                    .clamp(1, BROWSER_TOS_MAX_HOURLY_CAP),
            );
            env.max_requests_per_day = Some(
                env.max_requests_per_day
                    .unwrap_or(preset_daily)
                    .clamp(1, BROWSER_TOS_MAX_DAILY_CAP),
            );
            env.abuse_breaker_base_secs = env
                .abuse_breaker_base_secs
                .max(BROWSER_TOS_BREAKER_BASE_SECS);
            env.abuse_breaker_max_secs = env
                .abuse_breaker_max_secs
                .max(BROWSER_TOS_BREAKER_MAX_SECS)
                .max(env.abuse_breaker_base_secs);
        }

        env
    }
}

fn strip_partial_reasoning_excerpt(raw: &str) -> &str {
    raw.split_once("\n\nPartial reasoning excerpt:")
        .map_or(raw, |(head, _)| head)
        .trim()
}

fn has_ascii_word_token(lower: &str, needle: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == needle)
}

fn has_ascii_word_prefix(lower: &str, prefix: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok.starts_with(prefix))
}

/// Detect vendor anti-abuse, CAPTCHA, identity verification, or ToS enforcement signals
/// from an HTTP status and structured error text (ignoring appended raw LLM reasoning
/// excerpts after `"\n\nPartial reasoning excerpt:"`).
pub fn detect_abuse_or_tos_signal(
    http_status: Option<u16>,
    error_text: &str,
) -> Option<&'static str> {
    let header = strip_partial_reasoning_excerpt(error_text);
    if header.is_empty() {
        return None;
    }
    let low = header.to_ascii_lowercase();

    if low.contains("unusual traffic") || low.contains("unusual activity") {
        return Some("unusual_traffic");
    }
    if low.contains("recaptcha") {
        return Some("recaptcha");
    }
    if low.contains("captcha")
        || low.contains("hcaptcha")
        || low.contains("turnstile")
        || low.contains("are you a robot")
        || low.contains("not a robot")
    {
        return Some("captcha");
    }
    if low.contains("/sorry") {
        return Some("google_sorry_challenge");
    }
    if low.contains("verify your identity")
        || low.contains("verify identity")
        || low.contains("verify it's you")
        || low.contains("verify you are human")
        || low.contains("human verification")
        || low.contains("security check")
    {
        return Some("verify_identity");
    }
    if low.contains("account suspended")
        || low.contains("account has been suspended")
        || low.contains("suspended account")
        || low.contains("account disabled")
        || low.contains("account has been disabled")
        || low.contains("disabled account")
        || low.contains("account locked")
        || low.contains("account has been locked")
        || low.contains("locked account")
        || low.contains("account restricted")
        || low.contains("account has been restricted")
        || low.contains("restricted account")
        || low.contains("account banned")
        || low.contains("account terminated")
    {
        return Some("account_restricted");
    }
    if low.contains("terms of service")
        || low.contains("tos violation")
        || low.contains("violated our terms")
        || low.contains("violation of our terms")
        || low.contains("acceptable use policy")
    {
        return Some("terms_of_service");
    }
    if low.contains("automated queries")
        || low.contains("automated requests")
        || low.contains("automated access")
        || low.contains("automated traffic")
    {
        return Some("automated_queries");
    }
    if low.contains("bot detected")
        || low.contains("detected as a bot")
        || low.contains("bot protection")
        || low.contains("anti-bot")
    {
        return Some("bot_detected");
    }
    if low.contains("policy violation")
        || low.contains("abuse detected")
        || low.contains("abusive behavior")
        || low.contains("abusive traffic")
    {
        return Some("policy_violation");
    }
    if http_status == Some(403) {
        let strong_403_abuse = has_ascii_word_prefix(&low, "suspend")
            || has_ascii_word_token(&low, "ban")
            || has_ascii_word_prefix(&low, "bann")
            || has_ascii_word_prefix(&low, "terminat")
            || has_ascii_word_prefix(&low, "abuse");
        let has_account_context = has_ascii_word_token(&low, "account")
            || has_ascii_word_token(&low, "user")
            || has_ascii_word_token(&low, "organization")
            || has_ascii_word_token(&low, "org")
            || has_ascii_word_token(&low, "profile")
            || has_ascii_word_token(&low, "identity")
            || has_ascii_word_token(&low, "human")
            || has_ascii_word_token(&low, "phone");
        let contextual_403_restriction = has_account_context
            && (has_ascii_word_prefix(&low, "lock")
                || has_ascii_word_prefix(&low, "verif")
                || has_ascii_word_prefix(&low, "restrict")
                || has_ascii_word_prefix(&low, "disabl"));
        if strong_403_abuse || contextual_403_restriction {
            return Some("http_403_account_restriction");
        }
    }

    None
}

/// Live quota & health telemetry observation produced by a provider or workcell turn
/// and persisted into `fabric.sqlite` via `FabricRegistry::apply_live_quota_observation`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct LiveQuotaObservation {
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub headroom: Option<f64>,
    #[serde(default)]
    pub remaining_units: Option<f64>,
    #[serde(default)]
    pub total_units: Option<f64>,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub reset_at_unix: Option<u64>,
    #[serde(default)]
    pub server_clock_skew_secs: Option<i64>,
    #[serde(default)]
    pub latency_ms: Option<f64>,
    #[serde(default)]
    pub is_hard_quota: bool,
    #[serde(default)]
    pub error_summary: Option<String>,
}

/// Persisted escalating circuit-breaker state for a vendor surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceCircuitBreakerState {
    pub surface: String,
    #[serde(default)]
    pub pool_id: Option<QuotaPoolId>,
    pub tripped_unix: u64,
    pub reset_at_unix: u64,
    pub trip_count: u32,
    pub requires_manual_reset: bool,
    pub reason: String,
    pub last_signal: String,
}

/// Classified action persisted by `FabricRegistry::record_surface_outcome`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SurfaceOutcomeAction {
    Healthy,
    RateLimited { reset_at_unix: u64 },
    Exhausted { reset_at_unix: u64 },
    AbuseBreakerTripped(SurfaceCircuitBreakerState),
    Unauthenticated,
    Degraded,
}

/// Snapshot of persistent hourly/daily browser budgets, pacing cooldown, and abuse breaker
/// backed by `surface_usage_events`, `quota_windows`, and `surface_circuit_breakers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BrowserBudgetSnapshot {
    pub hourly_used: u32,
    pub hourly_cap: u32,
    pub daily_used: u32,
    pub daily_cap: u32,
    #[serde(default)]
    pub next_allowed_unix: Option<u64>,
    #[serde(default)]
    pub next_budget_slot_unix: Option<u64>,
    #[serde(default)]
    pub breaker_until_unix: Option<u64>,
    #[serde(default)]
    pub breaker_reason: Option<String>,
    #[serde(default)]
    pub breaker_cleared_at_unix: Option<u64>,
    #[serde(default)]
    pub min_spacing_secs: u64,
    #[serde(default)]
    pub plan_tier: String,
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub effective_preset: String,
}

/// Reason why a cross-process surface execution lease was denied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "denied", rename_all = "snake_case")]
pub enum SurfaceLeaseDenied {
    Disabled {
        surface: PoolSurfaceKind,
    },
    CircuitOpen {
        surface: PoolSurfaceKind,
        reset_at_unix: u64,
        requires_manual_reset: bool,
        reason: String,
    },
    Cooldown {
        surface: PoolSurfaceKind,
        reset_at_unix: u64,
        reason: String,
    },
    ConcurrencyFull {
        surface: PoolSurfaceKind,
        active: u32,
        max: u32,
    },
    VelocityBudgetExhausted {
        surface: PoolSurfaceKind,
        window: &'static str,
        used: u32,
        limit: u32,
        retry_after_ms: u64,
    },
    LaunchSpacingWait {
        surface: PoolSurfaceKind,
        wait_ms: u64,
    },
    RegistryError(String),
}

impl fmt::Display for SurfaceLeaseDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled { surface } => {
                write!(f, "surface '{}' is explicitly disabled", surface.surface_slug())
            }
            Self::CircuitOpen {
                surface,
                reset_at_unix,
                requires_manual_reset,
                reason,
            } => write!(
                f,
                "surface '{}' circuit breaker is open until {} (manual_reset={}): {}",
                surface.surface_slug(),
                reset_at_unix,
                requires_manual_reset,
                reason
            ),
            Self::Cooldown {
                surface,
                reset_at_unix,
                reason,
            } => write!(
                f,
                "surface '{}' in cooldown until {}: {}",
                surface.surface_slug(),
                reset_at_unix,
                reason
            ),
            Self::ConcurrencyFull {
                surface,
                active,
                max,
            } => write!(
                f,
                "surface '{}' concurrency full ({active}/{max})",
                surface.surface_slug()
            ),
            Self::VelocityBudgetExhausted {
                surface,
                window,
                used,
                limit,
                retry_after_ms,
            } => write!(
                f,
                "surface '{}' {window} velocity budget exhausted ({used}/{limit}, retry_after_ms={retry_after_ms})",
                surface.surface_slug()
            ),
            Self::LaunchSpacingWait { surface, wait_ms } => write!(
                f,
                "surface '{}' launch spacing active ({wait_ms}ms remaining)",
                surface.surface_slug()
            ),
            Self::RegistryError(err) => write!(f, "surface lease registry error: {err}"),
        }
    }
}

impl std::error::Error for SurfaceLeaseDenied {}

/// Lightweight cloneable handle for extending an active `SurfaceLeaseGuard` from
/// streaming callbacks without moving or holding the RAII guard itself.
#[derive(Clone, Debug)]
pub struct SurfaceLeaseRenewHandle {
    db_path: PathBuf,
    lease_id: String,
}

impl SurfaceLeaseRenewHandle {
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    pub fn heartbeat(&self, extend_ttl_secs: u64) -> Result<bool, String> {
        FabricRegistry::open(&self.db_path)?
            .heartbeat_surface_lease(&self.lease_id, extend_ttl_secs)
    }
}

/// Cross-process & in-process RAII lease guard backed by `surface_leases` and `surface_usage_events`.
#[derive(Debug)]
pub struct SurfaceLeaseGuard {
    db_path: PathBuf,
    pub lease_id: String,
    pub event_id: i64,
    pub surface: PoolSurfaceKind,
    pub pool_id: Option<QuotaPoolId>,
    pub lane_kind: SurfaceLaneKind,
    completed: bool,
}

impl SurfaceLeaseGuard {
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    pub fn surface(&self) -> PoolSurfaceKind {
        self.surface
    }

    pub fn pool_id(&self) -> Option<&QuotaPoolId> {
        self.pool_id.as_ref()
    }

    pub fn renew_handle(&self) -> SurfaceLeaseRenewHandle {
        SurfaceLeaseRenewHandle {
            db_path: self.db_path.clone(),
            lease_id: self.lease_id.clone(),
        }
    }

    pub fn heartbeat(&self, extend_ttl_secs: u64) -> Result<(), String> {
        FabricRegistry::open(&self.db_path)?
            .heartbeat_surface_lease(&self.lease_id, extend_ttl_secs)?;
        Ok(())
    }

    pub fn complete(mut self, outcome: &str, http_status: Option<u16>, detail: Option<&str>) {
        self.completed = true;
        let now_ms = now_unix_ms();
        let clean_detail = detail
            .map(|d| redact_and_truncate(d, 400))
            .filter(|s| !s.is_empty());
        if let Ok(reg) = FabricRegistry::open(&self.db_path) {
            let _ = reg.with_immediate_tx(|| {
                reg.db
                    .execute(
                        "DELETE FROM surface_leases WHERE lease_id=?1",
                        params![self.lease_id],
                    )
                    .map_err(|e| format!("delete surface_leases on complete failed: {e}"))?;
                reg.db
                    .execute(
                        "UPDATE surface_usage_events
                         SET outcome=?2,
                             completed_unix_ms=?3,
                             http_status=COALESCE(?4, http_status),
                             detail=COALESCE(?5, detail)
                         WHERE event_id=?1",
                        params![
                            self.event_id,
                            outcome,
                            u64_to_sql_i64(now_ms),
                            http_status.map(i64::from),
                            clean_detail.as_deref(),
                        ],
                    )
                    .map_err(|e| format!("update surface_usage_events on complete failed: {e}"))?;
                Ok(())
            });
        }
    }
}

impl Drop for SurfaceLeaseGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let now_ms = now_unix_ms();
        if let Ok(reg) = FabricRegistry::open(&self.db_path) {
            let _ = reg.with_immediate_tx(|| {
                reg.db
                    .execute(
                        "DELETE FROM surface_leases WHERE lease_id=?1",
                        params![self.lease_id],
                    )
                    .map_err(|e| format!("delete surface_leases on drop failed: {e}"))?;
                reg.db
                    .execute(
                        "UPDATE surface_usage_events
                         SET outcome='released', completed_unix_ms=?2
                         WHERE event_id=?1 AND completed_unix_ms IS NULL",
                        params![self.event_id, u64_to_sql_i64(now_ms)],
                    )
                    .map_err(|e| format!("update surface_usage_events on drop failed: {e}"))?;
                Ok(())
            });
        }
    }
}

/// Async helper that acquires a cross-process surface lease, waiting cleanly for bounded
/// launch spacing, short concurrency bursts, or short velocity rollovers up to `max_wait_ms`,
/// while failing immediately on hard blocks (`Disabled`, `CircuitOpen`, `Cooldown`).
pub async fn acquire_surface_lease_or_wait(
    db_path: PathBuf,
    surface: PoolSurfaceKind,
    lane_kind: SurfaceLaneKind,
    owner_label: String,
    ttl_secs: u64,
    max_wait_ms: u64,
) -> Result<SurfaceLeaseGuard, SurfaceLeaseDenied> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
    let mut attempt_num: u64 = 0;
    loop {
        attempt_num = attempt_num.saturating_add(1);
        let path_clone = db_path.clone();
        let owner_clone = owner_label.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            let reg =
                FabricRegistry::open(&path_clone).map_err(SurfaceLeaseDenied::RegistryError)?;
            reg.try_acquire_surface_lease(surface, lane_kind, &owner_clone, ttl_secs)
        })
        .await
        .map_err(|e| {
            SurfaceLeaseDenied::RegistryError(format!("lease acquire task join failed: {e}"))
        })?;
        match attempt {
            Ok(guard) => return Ok(guard),
            Err(SurfaceLeaseDenied::LaunchSpacingWait { surface, wait_ms }) => {
                let rem_ms = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                if rem_ms == 0 || wait_ms > rem_ms {
                    return Err(SurfaceLeaseDenied::LaunchSpacingWait { surface, wait_ms });
                }
                tokio::time::sleep(std::time::Duration::from_millis(
                    wait_ms.max(10).min(rem_ms),
                ))
                .await;
            }
            Err(SurfaceLeaseDenied::ConcurrencyFull {
                surface,
                active,
                max,
            }) => {
                let rem_ms = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                if rem_ms == 0 {
                    return Err(SurfaceLeaseDenied::ConcurrencyFull {
                        surface,
                        active,
                        max,
                    });
                }
                let jitter_ms =
                    (attempt_num.wrapping_mul(37).wrapping_add(u64::from(std::process::id()))) % 60;
                let sleep_ms = 180u64.saturating_add(jitter_ms).min(rem_ms);
                tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
            }
            Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                surface,
                window,
                used,
                limit,
                retry_after_ms,
            }) => {
                let rem_ms = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                if rem_ms == 0 || retry_after_ms > rem_ms {
                    return Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                        surface,
                        window,
                        used,
                        limit,
                        retry_after_ms,
                    });
                }
                tokio::time::sleep(std::time::Duration::from_millis(
                    retry_after_ms.max(10).min(rem_ms),
                ))
                .await;
            }
            Err(hard_block) => return Err(hard_block),
        }
    }
}

/// Real-time safety, velocity, concurrency, health, and circuit-breaker snapshot for one surface.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceSafetySnapshot {
    pub surface: PoolSurfaceKind,
    pub surface_slug: String,
    pub envelope: SurfaceSafetyEnvelope,
    pub active_inflight: u32,
    pub used_last_minute: u32,
    pub used_last_hour: u32,
    pub used_last_day: u32,
    #[serde(default)]
    pub last_launch_unix_ms: Option<u64>,
    pub spacing_wait_ms: u64,
    pub health: PoolHealthState,
    #[serde(default)]
    pub headroom: Option<f64>,
    #[serde(default)]
    pub remaining_units: Option<f64>,
    #[serde(default)]
    pub total_units: Option<f64>,
    #[serde(default)]
    pub reset_at_unix: Option<u64>,
    #[serde(default)]
    pub circuit_breaker: Option<SurfaceCircuitBreakerState>,
    pub explicitly_disabled: bool,
    #[serde(default)]
    pub next_velocity_slot_unix_ms: Option<u64>,
    #[serde(default)]
    pub velocity_capped_window: Option<String>,
}

impl SurfaceSafetySnapshot {
    /// Effective headroom at `now_unix`, returning `None` if `headroom` is absent or
    /// non-finite, and lifting expired routable windows to cautious probe headroom (`0.25`).
    pub fn effective_headroom_at(&self, now_unix: u64) -> Option<f64> {
        let raw = self.headroom.filter(|h| h.is_finite())?.clamp(0.0, 1.0);
        let window_expired = self.health.is_routable_at(now_unix)
            && (!matches!(self.health, PoolHealthState::Healthy)
                || self.reset_at_unix.is_some_and(|reset_at| now_unix >= reset_at));
        Some(if window_expired { raw.max(0.25) } else { raw })
    }
}

/// Request envelope for the Elastic Multi-Surface Spread Router.
#[derive(Clone, Debug)]
pub struct SafeSurfaceRequest {
    pub lane_kind: SurfaceLaneKind,
    pub needs: Vec<ModalityAndToolNeed>,
    pub confidential_workspace: bool,
    pub require_direct_wire: bool,
    pub require_structured_schema: bool,
    pub min_context_tokens: u64,
    pub min_headroom: f64,
    pub allowed_surfaces: Vec<PoolSurfaceKind>,
    pub excluded_surfaces: Vec<PoolSurfaceKind>,
    pub prefer_surface: Option<PoolSurfaceKind>,
    pub bulk_concurrency: bool,
    pub allow_wait_ms: u64,
    pub workload_kind: WorkloadKind,
    pub routing_strategy: Option<RoutingStrategy>,
}

impl Default for SafeSurfaceRequest {
    fn default() -> Self {
        Self {
            lane_kind: SurfaceLaneKind::WorkcellAcp,
            needs: Vec::new(),
            confidential_workspace: false,
            require_direct_wire: false,
            require_structured_schema: false,
            min_context_tokens: 0,
            min_headroom: 0.01,
            allowed_surfaces: Vec::new(),
            excluded_surfaces: Vec::new(),
            prefer_surface: None,
            bulk_concurrency: false,
            allow_wait_ms: 0,
            workload_kind: WorkloadKind::BrainTurn,
            routing_strategy: None,
        }
    }
}

impl SafeSurfaceRequest {
    pub fn is_confidential(&self) -> bool {
        self.confidential_workspace
            || self.needs.contains(&ModalityAndToolNeed::PrivateConfidential)
    }
}

/// Request envelope for the Subscription Portfolio Value Optimizer & Distinct-Vendor
/// Workcell Spread Planner (`FabricRegistry::plan_workcell_portfolio`).
#[derive(Clone, Debug)]
pub struct WorkcellPortfolioRequest {
    pub workload_kind: WorkloadKind,
    pub routing_strategy: Option<RoutingStrategy>,
    pub needs: Vec<ModalityAndToolNeed>,
    pub confidential_workspace: bool,
    pub browser_bridge_live: bool,
    pub include_direct_wire: bool,
    pub require_direct_wire: bool,
    pub require_structured_schema: bool,
    pub min_context_tokens: u64,
    pub min_headroom: f64,
    pub allowed_surfaces: Vec<PoolSurfaceKind>,
    pub excluded_surfaces: Vec<PoolSurfaceKind>,
    pub prefer_surface: Option<PoolSurfaceKind>,
    pub bulk_concurrency: bool,
    pub allow_wait_ms: u64,
    pub max_candidates: Option<usize>,
}

impl Default for WorkcellPortfolioRequest {
    fn default() -> Self {
        Self {
            workload_kind: WorkloadKind::DeepWorkcell,
            routing_strategy: None,
            needs: Vec::new(),
            confidential_workspace: false,
            browser_bridge_live: false,
            include_direct_wire: true,
            require_direct_wire: false,
            require_structured_schema: false,
            min_context_tokens: 0,
            min_headroom: 0.01,
            allowed_surfaces: Vec::new(),
            excluded_surfaces: Vec::new(),
            prefer_surface: None,
            bulk_concurrency: false,
            allow_wait_ms: 0,
            max_candidates: None,
        }
    }
}

impl WorkcellPortfolioRequest {
    pub fn for_workload(
        workload_kind: WorkloadKind,
        confidential_workspace: bool,
        browser_bridge_live: bool,
    ) -> Self {
        Self {
            workload_kind,
            confidential_workspace,
            browser_bridge_live,
            ..Self::default()
        }
    }

    pub fn is_confidential(&self) -> bool {
        self.confidential_workspace
            || self.needs.contains(&ModalityAndToolNeed::PrivateConfidential)
    }
}

/// Ranked candidate produced by the Subscription Portfolio Value Optimizer & Distinct-Vendor
/// Workcell Spread Planner.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WorkcellPortfolioCandidate {
    pub pool_id: QuotaPoolId,
    pub vendor: String,
    pub surface: PoolSurfaceKind,
    pub surface_slug: String,
    pub privacy_tier: PrivacyTier,
    pub role: ConstitutionalRole,
    pub lane_kind: SurfaceLaneKind,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub plan_slug: Option<String>,
    #[serde(default)]
    pub monthly_list_usd: Option<f64>,
    pub routing_strategy: RoutingStrategy,
    pub workload_kind: WorkloadKind,
    pub utility: f64,
    pub effective_score: f64,
    pub spread_adjusted_score: f64,
    pub vendor_slot_rank: u32,
    pub headroom: f64,
    pub active_inflight: u32,
    pub max_concurrent_inflight: u32,
    #[serde(default)]
    pub remaining_hourly_budget: Option<u32>,
    #[serde(default)]
    pub remaining_daily_budget: Option<u32>,
    pub spacing_wait_ms: u64,
    pub is_idle: bool,
    pub volume_tier: u8,
    pub reason: String,
}

/// Ranked candidate produced by the Elastic Multi-Surface Spread Router.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SafeSurfaceSelection {
    pub pool_id: QuotaPoolId,
    pub surface: PoolSurfaceKind,
    pub surface_slug: String,
    pub privacy_tier: PrivacyTier,
    pub role: ConstitutionalRole,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    pub utility: f64,
    pub effective_score: f64,
    pub spacing_wait_ms: u64,
    pub active_inflight: u32,
    pub max_concurrent_inflight: u32,
    pub volume_tier: u8,
    pub reason: String,
}

static LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn next_surface_lease_id(surface: PoolSurfaceKind, now_unix_ms: u64) -> String {
    let seq = LEASE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "lease:{}:{}:{}:{}",
        surface.surface_slug(),
        std::process::id(),
        now_unix_ms,
        seq
    )
}

#[cfg(unix)]
fn is_unix_pid_dead(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: kill(pid, 0) sends no signal; it only checks process existence.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_unix_pid_dead(_pid: u32) -> bool {
    false
}

struct TxRollbackGuard<'a> {
    db: &'a Connection,
    owns_tx: bool,
    committed: bool,
}

impl<'a> TxRollbackGuard<'a> {
    fn begin_immediate(db: &'a Connection) -> Result<Self, String> {
        if !db.is_autocommit() {
            return Ok(Self {
                db,
                owns_tx: false,
                committed: false,
            });
        }
        db.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("BEGIN IMMEDIATE failed: {e}"))?;
        Ok(Self {
            db,
            owns_tx: true,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<(), String> {
        if self.owns_tx {
            self.db
                .execute_batch("COMMIT")
                .map_err(|e| format!("COMMIT failed: {e}"))?;
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for TxRollbackGuard<'_> {
    fn drop(&mut self) {
        if self.owns_tx && !self.committed {
            let _ = self.db.execute_batch("ROLLBACK");
        }
    }
}

const FABRIC_SCHEMA_USER_VERSION: i32 = 2;

#[cfg(unix)]
fn tighten_sqlite_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::Permissions::from_mode(0o600);
    let _ = std::fs::set_permissions(path, mode.clone());
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    let _ = std::fs::set_permissions(Path::new(&wal), mode.clone());
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    let _ = std::fs::set_permissions(Path::new(&shm), mode);
}

#[cfg(not(unix))]
fn tighten_sqlite_file_permissions(_path: &Path) {}

fn active_limit_severity(health: &PoolHealthState, now_unix: u64) -> Option<(u8, u64)> {
    match health {
        PoolHealthState::CircuitOpen {
            reset_at_unix,
            requires_manual_reset,
            ..
        } if *requires_manual_reset || now_unix < *reset_at_unix => Some((4, *reset_at_unix)),
        PoolHealthState::Exhausted { reset_at_unix } if now_unix < *reset_at_unix => {
            Some((3, *reset_at_unix))
        }
        PoolHealthState::RateLimited { retry_after_unix } if now_unix < *retry_after_unix => {
            Some((2, *retry_after_unix))
        }
        PoolHealthState::Cooldown { reset_at_unix, .. } if now_unix < *reset_at_unix => {
            Some((1, *reset_at_unix))
        }
        _ => None,
    }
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
    fn with_immediate_tx<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce() -> Result<T, String>,
    {
        let tx = TxRollbackGuard::begin_immediate(&self.db)?;
        let out = f()?;
        tx.commit()?;
        Ok(out)
    }

    pub fn open_default() -> Result<Self, String> {
        let path = default_fabric_registry_path()
            .ok_or_else(|| "cannot resolve HOME or XDG_DATA_HOME for fabric.sqlite".to_owned())?;
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            crate::platform::create_private_dir_all(parent)
                .map_err(|e| format!("failed to create fabric dir {}: {e}", parent.display()))?;
        }
        let db = Connection::open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(|e| format!("busy_timeout failed: {e}"))?;
        db.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON;")
            .map_err(|e| format!("failed to set connection pragmas: {e}"))?;

        let current_version: i32 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);
        if current_version >= FABRIC_SCHEMA_USER_VERSION {
            let journal_mode: Option<String> = db
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .ok();
            let sync_pragma = if journal_mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("wal"))
            {
                "PRAGMA synchronous = NORMAL;"
            } else {
                "PRAGMA synchronous = FULL;"
            };
            db.execute_batch(sync_pragma)
                .map_err(|e| format!("failed to set synchronous pragma: {e}"))?;
            return Ok(Self {
                path: path.to_path_buf(),
                db,
            });
        }

        tighten_sqlite_file_permissions(path);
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

        {
            let tx = TxRollbackGuard::begin_immediate(&db)?;
            let locked_version: i32 = db
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap_or(0);
            if locked_version < FABRIC_SCHEMA_USER_VERSION {
                db.execute_batch(
                    "CREATE TABLE IF NOT EXISTS fabric_metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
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
                     CREATE INDEX IF NOT EXISTS idx_probed_capabilities_model_probed
                         ON probed_capabilities(model_id, probed_unix DESC);
                     CREATE TABLE IF NOT EXISTS surface_preferences(
                         surface TEXT PRIMARY KEY,
                         enabled INTEGER NOT NULL,
                         updated_unix INTEGER NOT NULL
                     );
                     CREATE TABLE IF NOT EXISTS surface_model_preferences(
                         surface TEXT PRIMARY KEY,
                         model TEXT NOT NULL,
                         updated_unix INTEGER NOT NULL
                     );
                     CREATE TABLE IF NOT EXISTS surface_usage_events(
                         event_id INTEGER PRIMARY KEY AUTOINCREMENT,
                         surface TEXT NOT NULL,
                         pool_id TEXT,
                         lane_kind TEXT NOT NULL,
                         outcome TEXT NOT NULL,
                         launched_unix_ms INTEGER NOT NULL,
                         completed_unix_ms INTEGER,
                         http_status INTEGER,
                         retry_after_secs INTEGER,
                         detail TEXT
                     );
                     CREATE INDEX IF NOT EXISTS idx_surface_usage_events_surface_launched
                         ON surface_usage_events(surface, launched_unix_ms);
                     CREATE INDEX IF NOT EXISTS idx_surface_usage_events_pool_launched
                         ON surface_usage_events(pool_id, launched_unix_ms);
                     CREATE INDEX IF NOT EXISTS idx_surface_usage_events_non_telemetry
                         ON surface_usage_events(surface, launched_unix_ms)
                         WHERE outcome NOT GLOB 'telemetry_*';
                     CREATE TABLE IF NOT EXISTS surface_leases(
                         lease_id TEXT PRIMARY KEY,
                         surface TEXT NOT NULL,
                         pool_id TEXT,
                         lane_kind TEXT NOT NULL,
                         owner_pid INTEGER NOT NULL,
                         owner_label TEXT NOT NULL,
                         acquired_unix_ms INTEGER NOT NULL,
                         heartbeat_unix_ms INTEGER NOT NULL,
                         expires_unix_ms INTEGER NOT NULL
                     );
                     CREATE INDEX IF NOT EXISTS idx_surface_leases_surface_expires
                         ON surface_leases(surface, expires_unix_ms);
                     CREATE TABLE IF NOT EXISTS surface_circuit_breakers(
                         surface TEXT PRIMARY KEY,
                         pool_id TEXT,
                         tripped_unix INTEGER NOT NULL,
                         reset_at_unix INTEGER NOT NULL,
                         trip_count INTEGER NOT NULL DEFAULT 1,
                         requires_manual_reset INTEGER NOT NULL DEFAULT 1,
                         reason TEXT NOT NULL,
                         last_signal TEXT NOT NULL,
                         cleared_unix INTEGER,
                         updated_unix INTEGER NOT NULL
                     );
                     PRAGMA user_version = 2;",
                )
                .map_err(|e| format!("failed to initialize fabric.sqlite schema: {e}"))?;
            }
            tx.commit()?;
        }
        tighten_sqlite_file_permissions(path);

        Ok(Self {
            path: path.to_path_buf(),
            db,
        })
    }

    pub fn upsert_pool(&self, pool: &EnrolledPool) -> Result<(), String> {
        self.with_immediate_tx(|| {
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
                        u64_to_sql_i64(pool.updated_unix),
                    ],
                )
                .map_err(|e| format!("upsert_pool failed: {e}"))?;
            self.seed_default_quota_window_if_none(pool)?;
            Ok(())
        })
    }

    pub fn upsert_discovered_pool(&self, pool: &EnrolledPool) -> Result<(), String> {
        self.with_immediate_tx(|| {
            let initial_enabled =
                if pool.enabled && !self.is_surface_explicitly_disabled(&pool.surface) {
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
                        u64_to_sql_i64(pool.updated_unix),
                    ],
                )
                .map_err(|e| format!("upsert_discovered_pool failed: {e}"))?;
            Ok(())
        })
    }

    fn get_metadata(&self, key: &str) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT value FROM fabric_metadata WHERE key=?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("read fabric_metadata '{key}' failed: {e}"))
    }

    fn set_metadata(&self, key: &str, value: &str) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO fabric_metadata(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )
            .map_err(|e| format!("write fabric_metadata '{key}' failed: {e}"))?;
        Ok(())
    }

    fn delete_metadata(&self, key: &str) -> Result<(), String> {
        self.db
            .execute("DELETE FROM fabric_metadata WHERE key=?1", params![key])
            .map_err(|e| format!("delete fabric_metadata '{key}' failed: {e}"))?;
        Ok(())
    }

    /// Resolve active routing strategy with provenance (`"env"`, `"fabric_metadata"`, or `"default"`).
    pub fn get_routing_strategy_with_source(&self) -> Result<(RoutingStrategy, &'static str), String> {
        if let Ok(raw) = std::env::var("AI_PERSONAS_ROUTING_STRATEGY") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = RoutingStrategy::from_str(trimmed) {
                    return Ok((parsed, "env"));
                }
            }
        }
        if let Some(raw) = self.get_metadata(META_KEY_ROUTING_STRATEGY)? {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = RoutingStrategy::from_str(trimmed) {
                    return Ok((parsed, "fabric_metadata"));
                }
            }
        }
        Ok((RoutingStrategy::default(), "default"))
    }

    /// Resolve active routing strategy (`AI_PERSONAS_ROUTING_STRATEGY` > `fabric_metadata` > `MaxSubscriptionValue`).
    pub fn get_routing_strategy(&self) -> Result<RoutingStrategy, String> {
        Ok(self.get_routing_strategy_with_source()?.0)
    }

    pub fn set_routing_strategy(&self, strategy: RoutingStrategy) -> Result<(), String> {
        self.set_metadata(META_KEY_ROUTING_STRATEGY, strategy.as_str())
    }

    pub fn clear_routing_strategy(&self) -> Result<(), String> {
        self.delete_metadata(META_KEY_ROUTING_STRATEGY)
    }

    /// Resolve configured browser budget preset with provenance (`"env"`, `"fabric_metadata"`, or `"default"`).
    pub fn get_browser_budget_preset_with_source(
        &self,
    ) -> Result<(BrowserBudgetPreset, &'static str), String> {
        if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_BUDGET_PRESET") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = BrowserBudgetPreset::from_str(trimmed) {
                    return Ok((parsed, "env"));
                }
            }
        }
        if let Some(raw) = self.get_metadata(META_KEY_BROWSER_BUDGET_PRESET)? {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = BrowserBudgetPreset::from_str(trimmed) {
                    return Ok((parsed, "fabric_metadata"));
                }
            }
        }
        Ok((BrowserBudgetPreset::Auto, "default"))
    }

    /// Resolve configured browser budget preset (`AI_PERSONAS_BROWSER_BUDGET_PRESET` > `fabric_metadata` > `Auto`).
    pub fn get_browser_budget_preset(&self) -> Result<BrowserBudgetPreset, String> {
        Ok(self.get_browser_budget_preset_with_source()?.0)
    }

    pub fn set_browser_budget_preset(&self, preset: BrowserBudgetPreset) -> Result<(), String> {
        self.set_metadata(META_KEY_BROWSER_BUDGET_PRESET, preset.as_str())
    }

    pub fn clear_browser_budget_preset(&self) -> Result<(), String> {
        self.delete_metadata(META_KEY_BROWSER_BUDGET_PRESET)
    }

    /// Read persisted detected browser subscription plan tier exclusively from `fabric_metadata`
    /// (`META_KEY_DETECTED_BROWSER_PLAN`). Never infers from pool `default_model` strings.
    pub fn get_detected_browser_plan(&self) -> Result<Option<BrowserPlanTier>, String> {
        let Some(raw) = self.get_metadata(META_KEY_DETECTED_BROWSER_PLAN)? else {
            return Ok(None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(BrowserPlanTier::from_str(trimmed).ok())
    }

    /// Persist a verified browser subscription plan tier into `fabric_metadata` without touching
    /// `quota_windows` or `surface_circuit_breakers`.
    pub fn record_detected_browser_plan(&self, plan_tier: BrowserPlanTier) -> Result<(), String> {
        self.with_immediate_tx(|| {
            self.set_metadata(META_KEY_DETECTED_BROWSER_PLAN, plan_tier.as_str())?;
            self.set_metadata(
                META_KEY_DETECTED_BROWSER_PLAN_UNIX,
                &now_unix_secs().to_string(),
            )?;
            Ok(())
        })
    }

    /// Resolve the concrete effective browser budget preset (`Auto` mapped from detected plan tier,
    /// defaulting to `Conservative` when no plan tier has been verified).
    pub fn effective_browser_budget_preset(&self) -> Result<BrowserBudgetPreset, String> {
        let configured = self.get_browser_budget_preset()?;
        let detected = self.get_detected_browser_plan()?;
        Ok(configured.resolve_concrete(detected))
    }

    /// Resolve the effective `SurfaceSafetyEnvelope` for `kind` using this registry's persisted
    /// adaptive browser budget preset and detected browser plan tier.
    pub fn resolve_surface_safety_envelope(
        &self,
        kind: PoolSurfaceKind,
        included_units: Option<f64>,
    ) -> SurfaceSafetyEnvelope {
        if kind == PoolSurfaceKind::GeminiWebTasks {
            let preset = self.get_browser_budget_preset().unwrap_or_default();
            let detected = self.get_detected_browser_plan().ok().flatten();
            SurfaceSafetyEnvelope::resolve_with_browser_preset(
                kind,
                included_units,
                preset,
                detected,
            )
        } else {
            SurfaceSafetyEnvelope::resolve_with_browser_preset(
                kind,
                included_units,
                BrowserBudgetPreset::Conservative,
                None,
            )
        }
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
        let now_ts = u64_to_sql_i64(now_unix_secs());
        let clean = model.map(str::trim).filter(|s| !s.is_empty());
        self.with_immediate_tx(|| {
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
                self.db
                    .execute(
                        "DELETE FROM surface_model_preferences WHERE surface=?1",
                        params![canon],
                    )
                    .map_err(|e| format!("delete surface_model_preferences failed: {e}"))?;
            }
            let updated = self
                .db
                .execute(
                    "UPDATE enrolled_pools SET default_model=?2, updated_unix=?3 WHERE surface=?1 OR surface=?4",
                    params![raw, clean, now_ts, canon],
                )
                .map_err(|e| format!("set_surface_default_model failed: {e}"))?;
            Ok(updated)
        })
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
                let health = parse_health_json_fail_closed(&health_raw);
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
        let now_ts = u64_to_sql_i64(now_unix_secs());
        let enabled_i = if enabled { 1i64 } else { 0i64 };
        self.with_immediate_tx(|| {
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
        })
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
                    window.reset_at_unix.map(u64_to_sql_i64),
                    window.server_clock_skew_secs,
                    health_json,
                    i64::from(window.queue_depth),
                    window.ewma_latency_ms,
                    window.marginal_usd,
                    u64_to_sql_i64(window.updated_unix),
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

    /// Upsert a `QuotaWindow` while preserving any active `CircuitOpen` or unexpired
    /// `RateLimited`/`Cooldown`/`Exhausted` limits already persisted for `(pool_id, window_name)`
    /// or active in `surface_circuit_breakers` for that surface.
    pub fn upsert_quota_window_preserving_active_limits(
        &self,
        window: &QuotaWindow,
        now_unix: u64,
    ) -> Result<(), String> {
        self.with_immediate_tx(|| {
            let mut merged = window.clone();

            let existing: Option<(f64, Option<f64>, Option<u64>, PoolHealthState)> = self
                .db
                .query_row(
                    "SELECT headroom, remaining_units, reset_at_unix, health_json
                     FROM quota_windows WHERE pool_id=?1 AND window_name=?2",
                    params![window.pool_id.as_str(), window.window_name],
                    |row| {
                        let headroom: f64 = row.get(0)?;
                        let remaining: Option<f64> = row.get(1)?;
                        let reset: Option<i64> = row.get(2)?;
                        let health_raw: String = row.get(3)?;
                        Ok((
                            headroom,
                            remaining,
                            reset.map(|v| v.max(0) as u64),
                            parse_health_json_fail_closed(&health_raw),
                        ))
                    },
                )
                .optional()
                .map_err(|e| format!("lookup existing quota_window failed: {e}"))?;

            if let Some((existing_headroom, existing_remaining, existing_reset, existing_health)) =
                existing
            {
                if let Some(existing_sev) = active_limit_severity(&existing_health, now_unix) {
                    let incoming_sev = active_limit_severity(&merged.health, now_unix);
                    let preserve_existing = match incoming_sev {
                        None => true,
                        Some(inc) => inc < existing_sev,
                    };
                    if preserve_existing {
                        merged.health = existing_health;
                        merged.reset_at_unix = existing_reset.or(Some(existing_sev.1));
                        merged.remaining_units = existing_remaining;
                        merged.headroom = if matches!(
                            merged.health,
                            PoolHealthState::CircuitOpen { .. }
                                | PoolHealthState::Exhausted { .. }
                                | PoolHealthState::RateLimited { .. }
                        ) {
                            0.0
                        } else {
                            let ex_hr = if existing_headroom.is_finite() {
                                existing_headroom.clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let in_hr = if merged.headroom.is_finite() {
                                merged.headroom.clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            ex_hr.min(in_hr)
                        };
                    }
                }
            }

            if let Some(cb) =
                self.active_surface_circuit_breaker(window.pool_id.surface(), now_unix)?
            {
                if !matches!(merged.health, PoolHealthState::CircuitOpen { .. }) {
                    merged.health = PoolHealthState::CircuitOpen {
                        tripped_unix: cb.tripped_unix,
                        reset_at_unix: cb.reset_at_unix,
                        trip_count: cb.trip_count,
                        requires_manual_reset: cb.requires_manual_reset,
                        reason: cb.reason,
                    };
                    merged.headroom = 0.0;
                    merged.reset_at_unix = Some(cb.reset_at_unix);
                }
            }

            self.upsert_quota_window(&merged)
        })
    }

    pub fn upsert_quota_window(&self, win: &QuotaWindow) -> Result<(), String> {
        let health_json = serde_json::to_string(&win.health)
            .map_err(|e| format!("serialize PoolHealthState failed: {e}"))?;
        let clean_headroom = if win.headroom.is_finite() {
            win.headroom.clamp(0.0, 1.0)
        } else {
            0.0
        };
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
                    clean_headroom,
                    win.remaining_units,
                    win.total_units,
                    win.reset_at_unix.map(u64_to_sql_i64),
                    win.server_clock_skew_secs,
                    health_json,
                    i64::from(win.queue_depth),
                    win.ewma_latency_ms,
                    win.marginal_usd,
                    u64_to_sql_i64(win.updated_unix),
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
                    cap.context_window.map(u64_to_sql_i64),
                    cap.max_output_tokens.map(u64_to_sql_i64),
                    if cap.supports_thinking { 1i64 } else { 0i64 },
                    if cap.supports_vision { 1i64 } else { 0i64 },
                    if cap.is_llama_cpp { 1i64 } else { 0i64 },
                    u64_to_sql_i64(cap.probed_unix),
                ],
            )
            .map_err(|e| format!("upsert_probed_capability failed: {e}"))?;
        Ok(())
    }

    /// Seed a default healthy quota window for `pool` only when no quota window exists
    /// for that `pool_id` yet, preserving any existing telemetry or cooldown state.
    pub fn seed_default_quota_window_if_none(&self, pool: &EnrolledPool) -> Result<(), String> {
        self.with_immediate_tx(|| {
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
            self.upsert_quota_window_preserving_active_limits(&window, pool.updated_unix)
        })
    }

    /// Load declarative provider manifests from `dir` (or `default_declarative_manifests_dir()`)
    /// and upsert them into `enrolled_pools` in `fabric.sqlite`, seeding a default healthy
    /// `QuotaWindow` when none exists yet for that pool.
    pub fn sync_declarative_manifests(&self, dir: Option<&Path>) -> Result<usize, String> {
        let manifests = load_declarative_manifests(dir)?;
        let now = now_unix_secs();
        self.with_immediate_tx(|| {
            for manifest in &manifests {
                let pool = manifest.to_enrolled_pool(now);
                self.upsert_discovered_pool(&pool)?;
                self.seed_default_quota_window_if_none(&pool)?;
            }
            Ok(manifests.len())
        })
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
    let min_headroom = sanitize_min_headroom(req.min_headroom);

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
        .filter(|c| c.window.effective_headroom_at(now_unix) >= min_headroom)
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
            let mut u = compute_pool_utility_with_headroom(
                &c.window,
                c.window.effective_headroom_at(now_unix),
                weights,
            );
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
                utility: if u.is_finite() { u } else { 0.0 },
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        b.utility
            .total_cmp(&a.utility)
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

/// Default cooldown window (1 hour) when a provider signals hard quota
/// exhaustion without an explicit reset timestamp.
pub const DEFAULT_QUOTA_EXHAUSTION_COOLDOWN_SECS: u64 = 3_600;

/// Cooldown window (24 hours) when a provider signals hard billing / credit
/// exhaustion (e.g., HTTP 402 Payment Required or insufficient credit balance)
/// that requires topping up funds rather than waiting for a short rolling reset.
pub const BILLING_EXHAUSTION_COOLDOWN_SECS: u64 = 86_400;

/// Failover broker persisting HTTP 429 rate-limit cooldowns and hard quota
/// exhaustion into `fabric.sqlite` and selecting the next highest-utility healthy organ.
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
        let min_cooldown = parse_surface_kind(failed_pool_id.surface())
            .map(|k| {
                self.registry
                    .resolve_surface_safety_envelope(k, None)
                    .min_rate_limit_cooldown_secs
            })
            .unwrap_or(0);
        let effective_retry_secs = retry_after_secs.max(min_cooldown);
        let retry_after_unix = now_unix.saturating_add(effective_retry_secs);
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
        failed_window.headroom = 0.0;
        failed_window.health = PoolHealthState::RateLimited { retry_after_unix };
        failed_window.reset_at_unix = Some(retry_after_unix);
        failed_window.updated_unix = now_unix;
        self.registry
            .upsert_quota_window_preserving_active_limits(&failed_window, now_unix)?;

        let mut effective_req = req.clone();
        if self.registry.get_routing_strategy().unwrap_or_default()
            == RoutingStrategy::StrictZeroRetention
        {
            effective_req.confidential_workspace = true;
        }

        let remaining: Vec<PoolCandidate> = candidates
            .iter()
            .filter(|c| &c.pool.pool_id != failed_pool_id)
            .cloned()
            .collect();
        Ok(select_best_organ(&remaining, &effective_req, now_unix))
    }

    /// Persist hard quota exhaustion (`PoolHealthState::Exhausted { reset_at_unix }`,
    /// `headroom = 0.0`) into `fabric.sqlite` for the failed DirectWire pool and rank
    /// remaining healthy enrolled `ConstitutionalRole::DirectWire` pools respecting
    /// `confidential_workspace` (`effective_privacy_tier` monotonic / `is_confidential_safe()`).
    pub fn record_quota_exhausted_and_select_next(
        &self,
        failed_pool_id: Option<&QuotaPoolId>,
        failed_surface: Option<PoolSurfaceKind>,
        resets_at_unix: Option<u64>,
        confidential_workspace: bool,
        now_unix: u64,
    ) -> Result<Vec<EnrolledPool>, String> {
        let effective_confidential = confidential_workspace
            || self.registry.get_routing_strategy().unwrap_or_default()
                == RoutingStrategy::StrictZeroRetention;
        let surface_min_cooldown = failed_surface
            .or_else(|| failed_pool_id.and_then(|id| parse_surface_kind(id.surface())))
            .map(|surf| {
                self.registry
                    .resolve_surface_safety_envelope(surf, None)
                    .min_exhaustion_cooldown_secs
            })
            .unwrap_or(0);
        let floor_reset = now_unix.saturating_add(surface_min_cooldown);
        let reset_at_unix = resets_at_unix
            .filter(|&ts| ts > now_unix)
            .map(|ts| ts.max(floor_reset))
            .unwrap_or_else(|| {
                now_unix
                    .saturating_add(DEFAULT_QUOTA_EXHAUSTION_COOLDOWN_SECS)
                    .max(floor_reset)
            });

        self.registry.with_immediate_tx(|| {
            let pools = self.registry.list_pools()?;
            let windows = self.registry.list_quota_windows()?;

            // If `failed_pool_id` matches an enrolled pool directly, exhaust only that exact
            // pool so distinct accounts/endpoints on the same surface stay eligible; otherwise
            // fall back to matching enrolled DirectWire pools on `failed_surface`.
            let mut exhausted_ids: std::collections::BTreeSet<QuotaPoolId> =
                std::collections::BTreeSet::new();
            let exact_match = failed_pool_id
                .filter(|id| pools.iter().any(|p| &p.pool_id == *id))
                .cloned();
            if let Some(id) = exact_match {
                exhausted_ids.insert(id);
            } else if let Some(surf) = failed_surface {
                for p in &pools {
                    if p.role == ConstitutionalRole::DirectWire
                        && PoolSurfaceKind::from_slug(&p.surface) == Some(surf)
                    {
                        exhausted_ids.insert(p.pool_id.clone());
                    }
                }
            }

            for id in &exhausted_ids {
                let matching_windows: Vec<&QuotaWindow> =
                    windows.iter().filter(|w| &w.pool_id == id).collect();
                if matching_windows.is_empty() {
                    let surface_name = pools
                        .iter()
                        .find(|p| &p.pool_id == id)
                        .map(|p| p.surface.trim())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("primary")
                        .to_owned();
                    let exhausted_win = QuotaWindow {
                        pool_id: id.clone(),
                        window_name: surface_name,
                        headroom: 0.0,
                        remaining_units: Some(0.0),
                        total_units: None,
                        reset_at_unix: Some(reset_at_unix),
                        server_clock_skew_secs: 0,
                        health: PoolHealthState::Exhausted { reset_at_unix },
                        queue_depth: 0,
                        ewma_latency_ms: default_ewma_ms(),
                        marginal_usd: 0.0,
                        updated_unix: now_unix,
                    };
                    self.registry
                        .upsert_quota_window_preserving_active_limits(&exhausted_win, now_unix)?;
                } else {
                    for existing in matching_windows {
                        if matches!(existing.health, PoolHealthState::Unauthenticated) {
                            continue;
                        }
                        let mut updated = (*existing).clone();
                        updated.headroom = 0.0;
                        updated.remaining_units = Some(0.0);
                        updated.reset_at_unix = Some(reset_at_unix);
                        updated.health = PoolHealthState::Exhausted { reset_at_unix };
                        updated.updated_unix = now_unix;
                        self.registry
                            .upsert_quota_window_preserving_active_limits(&updated, now_unix)?;
                    }
                }
            }

            let mut windows_by_pool: BTreeMap<QuotaPoolId, Vec<QuotaWindow>> = BTreeMap::new();
            for w in windows {
                windows_by_pool.entry(w.pool_id.clone()).or_default().push(w);
            }

            let mut pool_by_id: BTreeMap<QuotaPoolId, EnrolledPool> = BTreeMap::new();
            let mut candidates: Vec<PoolCandidate> = Vec::new();
            for pool in pools {
                if !pool.enabled || pool.role != ConstitutionalRole::DirectWire {
                    continue;
                }
                if exhausted_ids.contains(&pool.pool_id) {
                    continue;
                }
                if exhausted_ids.is_empty()
                    && failed_surface.is_some()
                    && PoolSurfaceKind::from_slug(&pool.surface) == failed_surface
                {
                    continue;
                }
                if self.registry.is_surface_explicitly_disabled(&pool.surface) {
                    continue;
                }
                if self
                    .registry
                    .active_surface_circuit_breaker(&pool.surface, now_unix)?
                    .is_some()
                {
                    continue;
                }
                let mut window = windows_by_pool
                    .get(&pool.pool_id)
                    .and_then(|list| {
                        list.iter()
                            .min_by(|a, b| {
                                let a_routable = a.health.is_routable_at(now_unix);
                                let b_routable = b.health.is_routable_at(now_unix);
                                a_routable.cmp(&b_routable).then_with(|| {
                                    a.effective_headroom_at(now_unix)
                                        .total_cmp(&b.effective_headroom_at(now_unix))
                                })
                            })
                            .cloned()
                    })
                    .unwrap_or_else(|| QuotaWindow {
                        pool_id: pool.pool_id.clone(),
                        window_name: if pool.surface.trim().is_empty() {
                            "primary".to_owned()
                        } else {
                            pool.surface.clone()
                        },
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
                    });
                // Lift expired Exhausted/RateLimited/Healthy-past-reset windows to cautious
                // probe headroom so fresh healthy pools still outrank them without deadlocking.
                window.headroom = window.effective_headroom_at(now_unix);
                let is_confidential_safe =
                    effective_privacy_tier(&pool).is_some_and(PrivacyTier::is_confidential_safe);
                pool_by_id.insert(pool.pool_id.clone(), pool.clone());
                candidates.push(PoolCandidate {
                    pool,
                    window,
                    capability: None,
                    is_confidential_safe,
                });
            }

            let req = OrganRoutingRequest {
                needs: if effective_confidential {
                    vec![
                        ModalityAndToolNeed::FastPersonaAppraisal,
                        ModalityAndToolNeed::PrivateConfidential,
                    ]
                } else {
                    vec![ModalityAndToolNeed::FastPersonaAppraisal]
                },
                confidential_workspace: effective_confidential,
                require_direct_wire: true,
                require_structured_schema: false,
                min_context_tokens: 0,
                min_headroom: 0.01,
                max_queue_depth: None,
                allow_expired_cooldown: true,
            };

            let ranked =
                rank_pools_for_needs(&candidates, &req, UtilityWeights::default(), now_unix);
            let mut ordered = Vec::with_capacity(ranked.len());
            for scored in ranked {
                if let Some(pool) = pool_by_id.remove(&scored.pool_id) {
                    ordered.push(pool);
                }
            }
            Ok(ordered)
        })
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
    registry.with_immediate_tx(|| {
        registry.upsert_discovered_pool(&pool)?;
        registry.upsert_quota_window_preserving_active_limits(&window, now_unix)?;
        Ok(pool_id)
    })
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
        let ep_trimmed = self.endpoint.trim();
        if ep_trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(format!(
                "manifest '{}': endpoint must not contain whitespace or control characters",
                self.manifest_id
            ));
        }
        let parsed_ep = url::Url::parse(ep_trimmed).map_err(|e| {
            format!(
                "manifest '{}': invalid endpoint URL '{}': {e}",
                self.manifest_id, self.endpoint
            )
        })?;
        if !matches!(parsed_ep.scheme(), "http" | "https") || parsed_ep.host_str().is_none() {
            return Err(format!(
                "manifest '{}': endpoint must use http:// or https:// with a host",
                self.manifest_id
            ));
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
        if let Some(section) = current_section.as_deref() {
            if section == "headers" {
                let header_name = parse_toml_key(&key)
                    .map_err(|e| format!("{source_label}:{line_no}: header key: {e}"))?;
                let header_val = parse_toml_string(&val)
                    .map_err(|e| format!("{source_label}:{line_no}: header '{header_name}': {e}"))?;
                headers.insert(header_name, header_val);
            }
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
        Some(v) => match v.trim() {
            "true" => true,
            "false" => false,
            other => {
                return Err(format!(
                    "{source_label}: key 'enabled': expected boolean 'true' or 'false', got '{other}'"
                ));
            }
        },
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
    if in_double || in_single {
        return Err(format!("unterminated string inside inline table '{s}'"));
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
        if inner.contains('\'') {
            return Err(format!("unexpected single quote inside literal string '{s}'"));
        }
        return Ok(inner.to_owned());
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(esc) = chars.next() else {
                    return Err(format!("unterminated escape sequence in string '{s}'"));
                };
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    other => {
                        return Err(format!(
                            "unsupported TOML escape '\\{other}' in string '{s}'"
                        ));
                    }
                }
            } else if ch == '"' {
                return Err(format!("unescaped quote inside basic string '{s}'"));
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    Err(format!("expected quoted string, got '{s}'"))
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    let s = raw.trim();
    let Some(inner) = s.strip_prefix('[').and_then(|t| t.strip_suffix(']')) else {
        return Err(format!("expected array '[...]', got '{s}'"));
    };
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
    if in_double || in_single {
        return Err(format!("unterminated string inside array '{s}'"));
    }
    parts.push(&inner[start..]);
    let mut items = Vec::new();
    for part in parts {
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

fn has_non_empty_env_var(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.to_string_lossy().trim().is_empty())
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
        if has_non_empty_env_var(var) {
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
        registry.upsert_quota_window_preserving_active_limits(&window, now_unix)
    } else {
        let existing_count: i64 = registry
            .db
            .query_row(
                "SELECT COUNT(*) FROM quota_windows WHERE pool_id=?1 AND window_name=?2",
                params![window.pool_id.as_str(), window.window_name],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if existing_count == 0 {
            registry.upsert_quota_window_preserving_active_limits(&window, now_unix)
        } else {
            Ok(())
        }
    };
    if let Err(err) = window_res {
        warnings.push(format!("failed to upsert quota window {}: {err}", pool_id));
    }
    let effective_health = registry
        .db
        .query_row(
            "SELECT health_json FROM quota_windows WHERE pool_id=?1 AND window_name=?2",
            params![window.pool_id.as_str(), window.window_name],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(|raw| parse_health_json_fail_closed(&raw))
        .unwrap_or(health);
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
        health: effective_health,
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

    let mut colab_enrolled = false;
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
                    (0.0, None, false)
                }
            };
            if colab_models.is_empty() {
                colab_models = default_models_for_surface(PoolSurfaceKind::ColabCu);
            }
            let default_colab_model = colab_server
                .active_model
                .clone()
                .or_else(|| colab_models.first().cloned());

            let (pool_id, colab_health, colab_headroom) = if usage_ok {
                let pool_id = match sync_colab_cu_to_fabric_registry_in(
                    registry,
                    &account_key,
                    balance_cu,
                    burn_rate,
                    true,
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
                let health = if colab_live || balance_cu > 0.0 {
                    PoolHealthState::Healthy
                } else {
                    PoolHealthState::Exhausted {
                        reset_at_unix: now_unix.saturating_add(3600),
                    }
                };
                let headroom = if balance_cu <= 0.0 {
                    Some(if colab_live { 1.0 } else { 0.0 })
                } else if let Some(rate) = burn_rate.filter(|r| r.is_finite() && *r > 0.0) {
                    Some(((balance_cu / rate) / 10.0).clamp(0.0, 1.0))
                } else {
                    Some(1.0)
                };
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
                (pool_id, health, headroom)
            } else {
                // Transient usage-probe failure: NEVER call `sync_colab_cu_to_fabric_registry_in`
                // with balance_cu=0.0 (which would erroneously mark a live :18081 tunnel Exhausted!).
                let health = if colab_live {
                    PoolHealthState::Healthy
                } else {
                    PoolHealthState::Disconnected {
                        since_unix: now_unix,
                        reason: "colab usage offline".to_owned(),
                    }
                };
                let headroom = if colab_live { Some(1.0) } else { Some(0.0) };
                let sub_res = enroll_discovered_pool(
                    registry,
                    PoolSurfaceKind::ColabCu,
                    &account_key,
                    &account_key,
                    format!("Colab CU ({account_key})"),
                    "colab-cli:oauth2".to_owned(),
                    Some(colab_endpoint.clone()),
                    default_colab_model.clone(),
                    colab_models.clone(),
                    None,
                    headroom,
                    None,
                    colab_live,
                    health,
                    now_unix,
                    &mut report.warnings,
                );
                (sub_res.pool_id, sub_res.health, headroom)
            };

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
            colab_enrolled = true;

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
    }
    if !colab_enrolled && colab_live {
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
        let acp_chrome_default =
            crate::neural::web_handoff::default_acp_chrome_profile_dir().join("Default");
        let web_source = home
            .as_ref()
            .and_then(|home_dir| {
                let gemini_oauth = home_dir.join(".gemini/oauth_creds.json");
                let chrome_default = home_dir.join(".config/google-chrome/Default");
                let chromium_default = home_dir.join(".config/chromium/Default");
                if is_non_empty_regular_file(&gemini_oauth) {
                    Some("file:~/.gemini/oauth_creds.json".to_owned())
                } else if acp_chrome_default.is_dir() {
                    Some(format!("dir:{}", acp_chrome_default.display()))
                } else if chrome_default.is_dir() {
                    Some("dir:~/.config/google-chrome/Default".to_owned())
                } else if chromium_default.is_dir() {
                    Some("dir:~/.config/chromium/Default".to_owned())
                } else {
                    None
                }
            })
            .or_else(|| {
                acp_chrome_default
                    .is_dir()
                    .then(|| format!("dir:{}", acp_chrome_default.display()))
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
        let is_auto_alias = |id: &str| {
            let low = id.trim().to_ascii_lowercase();
            low == "auto" || low.starts_with("auto-")
        };
        let models: Vec<String> = cached
            .as_ref()
            .map(|m| {
                m.model_ids()
                    .into_iter()
                    .filter(|id| !is_auto_alias(id))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec!["gemini-3-flash-preview".to_owned()]);
        let default_model = cached
            .as_ref()
            .and_then(|m| {
                m.current_model_id
                    .as_deref()
                    .filter(|c| !is_auto_alias(c))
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
            && matches!(
                agent.transport,
                crate::protocol::acp::AcpTransport::StdioAcp
                    | crate::protocol::acp::AcpTransport::CodexAppServer
            )
    }) {
        let cached = if codex_agent.transport == crate::protocol::acp::AcpTransport::StdioAcp {
            crate::protocol::acp::get_or_probe_acp_models(
                codex_agent,
                false,
                std::time::Duration::from_secs(4),
            )
            .and_then(Result::ok)
        } else {
            None
        };
        let default_model = cached
            .as_ref()
            .and_then(|m| m.current_model_id.clone())
            .or_else(|| Some("gpt-5.4".to_owned()));
        let models = cached
            .as_ref()
            .map(|m| m.model_ids())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec!["gpt-5.4".to_owned(), "gpt-5.4-mini".to_owned()]);
        let source =
            if codex_agent.transport == crate::protocol::acp::AcpTransport::CodexAppServer {
                "codex:app-server".to_owned()
            } else {
                "acp:codex".to_owned()
            };
        let sub = enroll_discovered_pool(
            registry,
            PoolSurfaceKind::CodexAcp,
            "local_codex_acp",
            "codex-acp",
            "Codex ACP Workcell".to_owned(),
            source,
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

fn cli_acp_fallback_rank(kind: PoolSurfaceKind) -> Option<u8> {
    match kind {
        PoolSurfaceKind::OpenCode => Some(0),
        PoolSurfaceKind::Antigravity => Some(1),
        PoolSurfaceKind::GeminiCli => Some(2),
        PoolSurfaceKind::ClaudeSubscription => Some(3),
        PoolSurfaceKind::CodexAcp => Some(4),
        _ => None,
    }
}

pub fn parse_installed_cli_acp_surface(raw: &str) -> Option<PoolSurfaceKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" | "antigravity_acp" | "antigravity-acp" => {
            Some(PoolSurfaceKind::Antigravity)
        }
        "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" | "gemini" => {
            Some(PoolSurfaceKind::GeminiCli)
        }
        "opencode" | "opencode_acp" | "opencode-acp" | "opencode_cli" | "opencode-cli" => {
            Some(PoolSurfaceKind::OpenCode)
        }
        "claude"
        | "claude_code"
        | "claude-code"
        | "claude_cli"
        | "claude-cli"
        | "claude_subscription"
        | "claude_acp"
        | "claude-acp" => Some(PoolSurfaceKind::ClaudeSubscription),
        "codex"
        | "codex_acp"
        | "codex-acp"
        | "codex_app_server"
        | "codex_cli"
        | "codex-cli" => Some(PoolSurfaceKind::CodexAcp),
        _ => None,
    }
}

fn installed_cli_acp_failover_rank(kind: PoolSurfaceKind) -> Option<u8> {
    match kind {
        PoolSurfaceKind::Antigravity => Some(0),
        PoolSurfaceKind::GeminiCli => Some(1),
        PoolSurfaceKind::ClaudeSubscription => Some(2),
        PoolSurfaceKind::CodexAcp => Some(3),
        PoolSurfaceKind::OpenCode => Some(4),
        _ => None,
    }
}

fn is_window_exhausted_until_future(win: &QuotaWindow, now_unix: u64) -> bool {
    let zero_headroom = !win.headroom.is_finite() || win.headroom <= 0.0;
    let zero_remaining = win
        .remaining_units
        .is_some_and(|r| !r.is_finite() || r <= 0.0);
    (zero_headroom || zero_remaining) && win.reset_at_unix.is_some_and(|r| r > now_unix)
}

/// Select the healthiest enabled CLI `StdioAcp` fallback pool (`OpenCode`, `Antigravity`,
/// `GeminiCli`, `ClaudeSubscription`, `CodexAcp`) and its default model, consulting
/// `windows` health/headroom at `now_unix`. Strictly excludes `PrivacyTier::ConsumerPlan`
/// pools when `confidential_workspace` is `true`.
pub fn select_best_acp_fallback_surface_with_windows(
    pools: &[EnrolledPool],
    windows: &[QuotaWindow],
    confidential_workspace: bool,
    now_unix: u64,
) -> Option<(PoolSurfaceKind, Option<String>)> {
    struct Candidate<'a> {
        kind: PoolSurfaceKind,
        rank: u8,
        explicitly_healthy: bool,
        headroom: f64,
        pool: &'a EnrolledPool,
    }

    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for pool in pools {
        if !pool.enabled {
            continue;
        }
        let Some(kind) = PoolSurfaceKind::from_slug(&pool.surface) else {
            continue;
        };
        let Some(rank) = cli_acp_fallback_rank(kind) else {
            continue;
        };
        if confidential_workspace
            && !effective_privacy_tier(pool)
                .unwrap_or_else(|| kind.privacy_tier())
                .is_confidential_safe()
        {
            continue;
        }

        let mut matched_any = false;
        let mut all_routable = true;
        let mut all_explicitly_healthy = true;
        let mut min_headroom = 1.0f64;

        for win in windows {
            if win.pool_id != pool.pool_id {
                continue;
            }
            matched_any = true;
            if !win.health.is_routable_at(now_unix)
                || is_window_exhausted_until_future(win, now_unix)
            {
                all_routable = false;
                break;
            }
            if !matches!(win.health, PoolHealthState::Healthy) {
                all_explicitly_healthy = false;
            }
            let hr = win.effective_headroom_at(now_unix);
            if hr.total_cmp(&min_headroom).is_lt() {
                min_headroom = hr;
            }
        }

        if matched_any && !all_routable {
            continue;
        }

        let (explicitly_healthy, headroom) = if matched_any {
            (all_explicitly_healthy, min_headroom)
        } else {
            (true, 1.0)
        };

        candidates.push(Candidate {
            kind,
            rank,
            explicitly_healthy,
            headroom,
            pool,
        });
    }

    candidates.sort_by(|a, b| {
        b.explicitly_healthy
            .cmp(&a.explicitly_healthy)
            .then_with(|| b.headroom.total_cmp(&a.headroom))
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| b.pool.updated_unix.cmp(&a.pool.updated_unix))
            .then_with(|| a.pool.pool_id.cmp(&b.pool.pool_id))
    });

    candidates.into_iter().next().map(|c| {
        let model = c
            .pool
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (c.kind, model)
    })
}

/// Select the best enabled CLI `StdioAcp` fallback pool (`OpenCode`, `Antigravity`,
/// `GeminiCli`, `ClaudeSubscription`, `CodexAcp`) and its default model from `pools`.
/// Strictly returns `None` when `confidential_workspace` is `true` because CLI ACP
/// subscription pools are `PrivacyTier::ConsumerPlan`.
pub fn select_best_acp_fallback_surface(
    pools: &[EnrolledPool],
    confidential_workspace: bool,
) -> Option<(PoolSurfaceKind, Option<String>)> {
    select_best_acp_fallback_surface_with_windows(
        pools,
        &[],
        confidential_workspace,
        now_unix_secs(),
    )
}

impl FabricRegistry {
    /// Return the healthiest enabled CLI `StdioAcp` pool (`OpenCode`, `Antigravity`,
    /// `GeminiCli`, `ClaudeSubscription`, `CodexAcp`) and its preferred/default model,
    /// consulting persisted `quota_windows` health/headroom, `surface_circuit_breakers`,
    /// `surface_preferences`, and the active `RoutingStrategy`.
    /// Excludes `PrivacyTier::ConsumerPlan` surfaces when `confidential_workspace` is `true`
    /// or when the active routing strategy is `RoutingStrategy::StrictZeroRetention`.
    pub fn select_best_acp_fallback_surface(
        &self,
        confidential_workspace: bool,
    ) -> Option<(PoolSurfaceKind, Option<String>)> {
        let exclude_consumer = confidential_workspace
            || self.get_routing_strategy().unwrap_or_default()
                == RoutingStrategy::StrictZeroRetention;
        let now_unix = now_unix_secs();
        let pools: Vec<EnrolledPool> = self
            .list_pools()
            .ok()?
            .into_iter()
            .filter(|p| {
                p.enabled
                    && (!exclude_consumer
                        || effective_privacy_tier(p)
                            .is_some_and(PrivacyTier::is_confidential_safe))
                    && !self.is_surface_explicitly_disabled(&p.surface)
                    && self
                        .active_surface_circuit_breaker(&p.surface, now_unix)
                        .ok()
                        .flatten()
                        .is_none()
            })
            .collect();
        let windows = self.list_quota_windows().unwrap_or_default();
        let (kind, model) = select_best_acp_fallback_surface_with_windows(
            &pools,
            &windows,
            exclude_consumer,
            now_unix,
        )?;
        let preferred = self
            .preferred_surface_model(kind.surface_slug())
            .or(model);
        Some((kind, preferred))
    }

    /// Select the best healthy installed CLI `StdioAcp` fallback surface and preferred/default
    /// model across `installed_slugs`, consulting persisted `enrolled_pools`, `quota_windows`,
    /// `surface_circuit_breakers`, `surface_preferences`, hard hourly/daily velocity caps,
    /// `confidential_workspace`, and `RoutingStrategy::StrictZeroRetention`.
    ///
    /// Explicitly ignores transient `active_inflight >= max_concurrent_inflight` and
    /// `spacing_wait_ms > 0` because momentarily busy ACP harnesses remain valid failover
    /// targets (the ACP stdio provider handles local pacing/queueing). Installed CLI binaries
    /// with no enrolled pool row yet in `fabric.sqlite` are treated as healthy fallback
    /// candidates with `model: None` (unless a surface model preference is configured).
    pub fn select_best_acp_fallback_surface_for_installed(
        &self,
        installed_slugs: &[&str],
        confidential_workspace: bool,
    ) -> Option<(PoolSurfaceKind, Option<String>)> {
        self.select_best_acp_fallback_surface_for_installed_at(
            installed_slugs,
            confidential_workspace,
            now_unix_ms(),
        )
    }

    fn select_best_acp_fallback_surface_for_installed_at(
        &self,
        installed_slugs: &[&str],
        confidential_workspace: bool,
        now_unix_ms: u64,
    ) -> Option<(PoolSurfaceKind, Option<String>)> {
        if installed_slugs.is_empty() {
            return None;
        }
        let exclude_consumer = confidential_workspace
            || self.get_routing_strategy().unwrap_or_default()
                == RoutingStrategy::StrictZeroRetention;
        let now_unix = now_unix_ms / 1000;

        let mut unique_surfaces: Vec<PoolSurfaceKind> = Vec::new();
        for raw in installed_slugs {
            if let Some(kind) = parse_installed_cli_acp_surface(raw) {
                if !unique_surfaces.contains(&kind) {
                    unique_surfaces.push(kind);
                }
            }
        }
        if unique_surfaces.is_empty() {
            return None;
        }

        let all_pools = self.list_pools().ok()?;
        let all_windows = self.list_quota_windows().unwrap_or_default();

        struct InstalledCandidate {
            kind: PoolSurfaceKind,
            rank: u8,
            enrolled: bool,
            explicitly_healthy: bool,
            headroom: f64,
            updated_unix: u64,
            pool_id: String,
            model: Option<String>,
        }

        let mut candidates: Vec<InstalledCandidate> = Vec::new();

        for kind in unique_surfaces {
            let Some(rank) = installed_cli_acp_failover_rank(kind) else {
                continue;
            };
            if exclude_consumer && !kind.privacy_tier().is_confidential_safe() {
                continue;
            }
            let slug = kind.surface_slug();
            if self.is_surface_explicitly_disabled(slug) {
                continue;
            }
            if self
                .active_surface_circuit_breaker(slug, now_unix)
                .ok()
                .flatten()
                .is_some()
            {
                continue;
            }

            // Enforce hard hourly/daily velocity caps while explicitly ignoring transient
            // `active_inflight >= max_concurrent_inflight` and `spacing_wait_ms > 0`.
            let Ok(snap) = self.surface_safety_snapshot_with_data(
                kind,
                None,
                now_unix_ms,
                &all_pools,
                &all_windows,
            ) else {
                continue;
            };
            if snap.explicitly_disabled || snap.circuit_breaker.is_some() {
                continue;
            }
            if snap
                .envelope
                .max_requests_per_hour
                .is_some_and(|cap| cap > 0 && snap.used_last_hour >= cap)
                || snap
                    .envelope
                    .max_requests_per_day
                    .is_some_and(|cap| cap > 0 && snap.used_last_day >= cap)
            {
                continue;
            }

            let surface_pools: Vec<&EnrolledPool> = all_pools
                .iter()
                .filter(|p| PoolSurfaceKind::from_slug(&p.surface) == Some(kind))
                .collect();

            if surface_pools.is_empty() {
                candidates.push(InstalledCandidate {
                    kind,
                    rank,
                    enrolled: false,
                    explicitly_healthy: true,
                    headroom: 1.0,
                    updated_unix: 0,
                    pool_id: String::new(),
                    model: self.preferred_surface_model(slug),
                });
                continue;
            }

            for pool in surface_pools {
                if !pool.enabled {
                    continue;
                }
                if exclude_consumer
                    && !effective_privacy_tier(pool)
                        .unwrap_or_else(|| kind.privacy_tier())
                        .is_confidential_safe()
                {
                    continue;
                }

                let pool_windows: Vec<&QuotaWindow> = all_windows
                    .iter()
                    .filter(|w| w.pool_id == pool.pool_id)
                    .collect();

                let (explicitly_healthy, headroom) = if pool_windows.is_empty() {
                    (true, 1.0)
                } else {
                    let mut all_routable = true;
                    let mut all_explicitly_healthy = true;
                    let mut min_headroom = 1.0f64;

                    for win in &pool_windows {
                        if !win.health.is_routable_at(now_unix)
                            || is_window_exhausted_until_future(win, now_unix)
                        {
                            all_routable = false;
                            break;
                        }
                        if !matches!(win.health, PoolHealthState::Healthy) {
                            all_explicitly_healthy = false;
                        }
                        let hr = win.effective_headroom_at(now_unix);
                        if hr.total_cmp(&min_headroom).is_lt() {
                            min_headroom = hr;
                        }
                    }

                    if !all_routable {
                        continue;
                    }
                    (all_explicitly_healthy, min_headroom)
                };

                let model = self.preferred_surface_model(slug).or_else(|| {
                    pool.default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });

                candidates.push(InstalledCandidate {
                    kind,
                    rank,
                    enrolled: true,
                    explicitly_healthy,
                    headroom,
                    updated_unix: pool.updated_unix,
                    pool_id: pool.pool_id.as_str().to_owned(),
                    model,
                });
            }
        }

        candidates.sort_by(|a, b| {
            b.explicitly_healthy
                .cmp(&a.explicitly_healthy)
                .then_with(|| b.enrolled.cmp(&a.enrolled))
                .then_with(|| b.headroom.total_cmp(&a.headroom))
                .then_with(|| a.rank.cmp(&b.rank))
                .then_with(|| b.updated_unix.cmp(&a.updated_unix))
                .then_with(|| a.pool_id.cmp(&b.pool_id))
        });

        candidates.into_iter().next().map(|c| (c.kind, c.model))
    }

    /// Resolve the best matching enrolled `QuotaPoolId` for `(surface, endpoint, account_sha256)`.
    pub fn resolve_pool_id(
        &self,
        surface: PoolSurfaceKind,
        endpoint: Option<&str>,
        account_sha256: Option<&str>,
    ) -> Option<QuotaPoolId> {
        let pools = self.list_pools().ok()?;
        let norm_ep = endpoint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_ascii_lowercase());
        let norm_acct = account_sha256
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let hashed_acct = norm_acct.as_deref().map(account_hash_prefix);

        let mut candidates: Vec<(u8, bool, u64, QuotaPoolId)> = pools
            .into_iter()
            .filter(|p| PoolSurfaceKind::from_slug(&p.surface) == Some(surface))
            .map(|p| {
                let ep_match = norm_ep.as_deref().is_some_and(|ep| {
                    p.endpoint
                        .as_deref()
                        .map(|pe| pe.trim().trim_end_matches('/').to_ascii_lowercase())
                        .is_some_and(|pe| pe == ep)
                });
                let acct_match = norm_acct.as_deref().is_some_and(|acct| {
                    let pid_acct = p.pool_id.account_hash().to_ascii_lowercase();
                    let hint = p.account_hint.trim().to_ascii_lowercase();
                    pid_acct == acct
                        || acct.starts_with(&pid_acct)
                        || hashed_acct.as_deref() == Some(pid_acct.as_str())
                        || hint == acct
                });
                let priority = match (ep_match, acct_match) {
                    (true, true) => 4,
                    (false, true) => 3,
                    (true, false) => 2,
                    (false, false) => 1,
                };
                (priority, p.enabled, p.updated_unix, p.pool_id)
            })
            .collect();

        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        candidates.into_iter().next().map(|c| c.3)
    }

    fn ensure_target_pools_for_surface(
        &self,
        canon_slug: &str,
        pool_id: Option<&QuotaPoolId>,
        now_unix: u64,
    ) -> Result<Vec<QuotaPoolId>, String> {
        let existing_pools = self.list_pools()?;
        if let Some(pid) = pool_id {
            if !existing_pools.iter().any(|p| &p.pool_id == pid) {
                let kind = parse_surface_kind(pid.surface()).or_else(|| parse_surface_kind(canon_slug));
                let role = kind
                    .map(PoolSurfaceKind::constitutional_role)
                    .unwrap_or(ConstitutionalRole::DelegatedWorkcell);
                let plan_slug = kind.map(|k| k.privacy_tier().as_str().to_owned());
                let pool = EnrolledPool {
                    pool_id: pid.clone(),
                    vendor: pid.vendor().to_owned(),
                    surface: pid.surface().to_owned(),
                    role,
                    label: format!("{} ({})", pid.surface(), pid.account_hash()),
                    account_hint: pid.account_hash().to_owned(),
                    endpoint: None,
                    default_model: None,
                    plan_slug,
                    monthly_list_usd: None,
                    included_units: None,
                    enabled: true,
                    updated_unix: now_unix,
                };
                self.upsert_discovered_pool(&pool)?;
            }
            return Ok(vec![pid.clone()]);
        }

        let matched: Vec<QuotaPoolId> = existing_pools
            .into_iter()
            .filter(|p| PoolSurfaceKind::canonical_preference_slug(&p.surface) == canon_slug)
            .map(|p| p.pool_id)
            .collect();
        if !matched.is_empty() {
            return Ok(matched);
        }

        let kind = parse_surface_kind(canon_slug);
        let (vendor, surface_slug, role, plan_slug) = match kind {
            Some(k) => (
                k.vendor_slug().to_owned(),
                k.surface_slug().to_owned(),
                k.constitutional_role(),
                Some(k.privacy_tier().as_str().to_owned()),
            ),
            None => (
                "custom".to_owned(),
                canon_slug.to_owned(),
                ConstitutionalRole::DelegatedWorkcell,
                None,
            ),
        };
        let pid = QuotaPoolId::new(&vendor, &surface_slug, "local");
        let pool = EnrolledPool {
            pool_id: pid.clone(),
            vendor,
            surface: surface_slug.clone(),
            role,
            label: surface_slug,
            account_hint: "local".to_owned(),
            endpoint: None,
            default_model: None,
            plan_slug,
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: now_unix,
        };
        self.upsert_discovered_pool(&pool)?;
        Ok(vec![pid])
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_telemetry_usage_event(
        &self,
        surface: &str,
        pool_id: Option<&QuotaPoolId>,
        lane_kind: SurfaceLaneKind,
        outcome: &str,
        now_unix_ms: u64,
        http_status: Option<u16>,
        retry_after_secs: Option<u64>,
        detail: Option<&str>,
    ) {
        let clean_detail = detail
            .map(|d| redact_and_truncate(d, 400))
            .filter(|s| !s.is_empty());
        let _ = self.db.execute(
            "INSERT INTO surface_usage_events(
                surface, pool_id, lane_kind, outcome, launched_unix_ms, completed_unix_ms,
                http_status, retry_after_secs, detail
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                surface,
                pool_id.map(QuotaPoolId::as_str),
                lane_kind.as_str(),
                outcome,
                u64_to_sql_i64(now_unix_ms),
                u64_to_sql_i64(now_unix_ms),
                http_status.map(i64::from),
                retry_after_secs.map(u64_to_sql_i64),
                clean_detail.as_deref(),
            ],
        );
    }

    fn windows_for_pool_or_default(
        &self,
        pool_id: &QuotaPoolId,
        canon_slug: &str,
        now_unix: u64,
    ) -> Result<Vec<QuotaWindow>, String> {
        let all = self.list_quota_windows()?;
        let existing: Vec<QuotaWindow> = all
            .into_iter()
            .filter(|w| &w.pool_id == pool_id)
            .collect();
        if !existing.is_empty() {
            return Ok(existing);
        }
        let window_name = if canon_slug.trim().is_empty() {
            "primary".to_owned()
        } else {
            canon_slug.to_owned()
        };
        Ok(vec![QuotaWindow {
            pool_id: pool_id.clone(),
            window_name,
            headroom: 1.0,
            remaining_units: None,
            total_units: None,
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: now_unix,
        }])
    }

    /// Persist a live provider/workcell quota observation into `fabric.sqlite`,
    /// updating headroom, EWMA latency, rate-limit/exhaustion cooldowns, or tripping
    /// the escalating abuse circuit breaker if an anti-abuse/ToS signal is detected.
    pub fn apply_live_quota_observation(
        &self,
        surface: PoolSurfaceKind,
        endpoint: Option<&str>,
        account_sha256: Option<&str>,
        obs: &LiveQuotaObservation,
        now_unix: u64,
    ) -> Result<(), String> {
        let slug = surface.surface_slug();
        self.with_immediate_tx(|| {
            let pool_id = match self.resolve_pool_id(surface, endpoint, account_sha256) {
                Some(pid) => pid,
                None => {
                    let acct_key = account_sha256
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| endpoint.map(str::trim).filter(|s| !s.is_empty()))
                        .unwrap_or("default");
                    let pid = QuotaPoolId::new(surface.vendor_slug(), slug, acct_key);
                    let pool = EnrolledPool {
                        pool_id: pid.clone(),
                        vendor: surface.vendor_slug().to_owned(),
                        surface: slug.to_owned(),
                        role: surface.constitutional_role(),
                        label: format!("{slug} ({acct_key})"),
                        account_hint: acct_key.to_owned(),
                        endpoint: endpoint
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned),
                        default_model: None,
                        plan_slug: Some(surface.privacy_tier().as_str().to_owned()),
                        monthly_list_usd: None,
                        included_units: None,
                        enabled: true,
                        updated_unix: now_unix,
                    };
                    self.upsert_discovered_pool(&pool)?;
                    pid
                }
            };

            if let Some(err_txt) = obs.error_summary.as_deref() {
                if let Some(signal) = detect_abuse_or_tos_signal(obs.http_status, err_txt) {
                    let reason = format!("{signal}: {}", strip_partial_reasoning_excerpt(err_txt));
                    self.record_surface_abuse_breaker_at(slug, Some(&pool_id), &reason, now_unix)?;
                    return Ok(());
                }
            }

            let env = self.resolve_surface_safety_envelope(surface, None);
            let normalized_reset = obs.reset_at_unix.map(|ts| {
                if ts > 1_000_000_000_000 {
                    ts / 1000
                } else {
                    ts
                }
            });
            let extracted_reset = normalized_reset
                .or_else(|| obs.retry_after_secs.map(|s| now_unix.saturating_add(s)))
                .or_else(|| {
                    obs.error_summary.as_deref().and_then(|txt| {
                        extract_retry_unix_from_text(
                            txt,
                            now_unix,
                            obs.server_clock_skew_secs.unwrap_or(0),
                        )
                    })
                });

            let windows = self.windows_for_pool_or_default(&pool_id, slug, now_unix)?;
            let active_breaker = self.active_surface_circuit_breaker(slug, now_unix)?;
            let has_err_summary = obs
                .error_summary
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let has_valid_live_latency =
                obs.latency_ms.is_some_and(|v| v.is_finite() && v > 0.0);
            // Passive HTTP 200 metadata/balance probes (which have no positive finite live
            // inference latency, or report non-positive/non-finite remaining quota/headroom)
            // must never erase an active unexpired `Exhausted`/`RateLimited`/`Cooldown`
            // window. A genuine live inference turn (`latency_ms: Some(ms > 0)`) can still
            // recover non-breaker limits.
            let is_ok_status = !obs.is_hard_quota
                && !has_err_summary
                && (obs.http_status.is_some_and(|s| (200..=299).contains(&s))
                    || obs.http_status.is_none());
            let is_passive_ok_probe = is_ok_status
                && (!has_valid_live_latency
                    || obs
                        .remaining_units
                        .is_some_and(|r| !r.is_finite() || r <= 0.0)
                    || obs.headroom.is_some_and(|h| !h.is_finite() || h <= 0.0));

            let err_header_low = obs
                .error_summary
                .as_deref()
                .map(strip_partial_reasoning_excerpt)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);
            let is_billing =
                is_billing_exhaustion_error(obs.http_status, obs.error_summary.as_deref());
            let is_text_exhaustion = err_header_low
                .as_deref()
                .is_some_and(|low| is_exhaustion_error_text(low, obs.http_status));

            for mut win in windows {
                let preserve_hard_breaker = active_breaker.is_some()
                    || (win.health.is_hard_breaker() && !win.health.is_routable_at(now_unix));
                let has_active_limit = active_limit_severity(&win.health, now_unix).is_some()
                    || (win.remaining_units.is_some_and(|r| r <= 0.0)
                        && win.reset_at_unix.is_some_and(|r| r > now_unix));
                let preserve_active_limit =
                    preserve_hard_breaker || (is_passive_ok_probe && has_active_limit);

                if let Some(lat) = obs.latency_ms.filter(|v| v.is_finite() && *v > 0.0) {
                    let prev = if win.ewma_latency_ms.is_finite() && win.ewma_latency_ms > 0.0 {
                        win.ewma_latency_ms
                    } else {
                        default_ewma_ms()
                    };
                    win.ewma_latency_ms = 0.7 * prev + 0.3 * lat;
                }
                if let Some(skew) = obs.server_clock_skew_secs {
                    win.server_clock_skew_secs = skew;
                }

                if !preserve_active_limit {
                    let mut units_updated = false;
                    if let Some(rem) = obs.remaining_units.filter(|v| v.is_finite()) {
                        win.remaining_units = Some(rem.max(0.0));
                        units_updated = true;
                    }
                    if let Some(tot) = obs.total_units.filter(|v| v.is_finite()) {
                        win.total_units = Some(tot.max(0.0));
                        units_updated = true;
                    }
                    if let Some(hr) = obs.headroom.filter(|v| v.is_finite()) {
                        win.headroom = hr.clamp(0.0, 1.0);
                    } else if units_updated {
                        if let (Some(rem), Some(tot)) = (win.remaining_units, win.total_units) {
                            if tot > 0.0 {
                                win.headroom = (rem / tot).clamp(0.0, 1.0);
                            } else if rem <= 0.0 {
                                win.headroom = 0.0;
                            }
                        } else if win.remaining_units.is_some_and(|r| r <= 0.0) {
                            win.headroom = 0.0;
                        }
                    }
                    if obs
                        .remaining_units
                        .is_some_and(|r| r.is_finite() && r <= 0.0)
                    {
                        win.headroom = 0.0;
                    }

                    // Classify hard quota exhaustion (including HTTP 429 with exhaustion error
                    // text like `insufficient_quota` / `daily limit`) BEFORE short 429 rate-limit.
                    let is_hard_quota = obs.is_hard_quota
                        || is_billing
                        || is_text_exhaustion
                        || (obs.http_status == Some(429)
                            && obs
                                .remaining_units
                                .is_some_and(|r| r.is_finite() && r <= 0.0));

                    if is_hard_quota {
                        let min_cooldown = if is_billing {
                            env.min_exhaustion_cooldown_secs
                                .max(BILLING_EXHAUSTION_COOLDOWN_SECS)
                        } else {
                            env.min_exhaustion_cooldown_secs
                        };
                        let floor = now_unix.saturating_add(min_cooldown);
                        let existing_until = win.health.active_limit_until(now_unix).unwrap_or(0);
                        let reset_at = extracted_reset
                            .filter(|&ts| ts > now_unix)
                            .unwrap_or(floor)
                            .max(floor)
                            .max(existing_until);
                        win.health = PoolHealthState::Exhausted {
                            reset_at_unix: reset_at,
                        };
                        win.headroom = 0.0;
                        win.remaining_units = Some(0.0);
                        win.reset_at_unix = Some(reset_at);
                    } else if matches!(obs.http_status, Some(429 | 529)) {
                        let floor = now_unix.saturating_add(env.min_rate_limit_cooldown_secs);
                        let retry_until = extracted_reset
                            .filter(|&ts| ts > now_unix)
                            .unwrap_or(floor)
                            .max(floor);
                        win.health = PoolHealthState::RateLimited {
                            retry_after_unix: retry_until,
                        };
                        win.headroom = 0.0;
                        win.reset_at_unix = Some(retry_until);
                    } else if matches!(obs.http_status, Some(401 | 403)) {
                        win.health = PoolHealthState::Unauthenticated;
                        win.headroom = 0.0;
                        win.reset_at_unix = None;
                    } else if matches!(obs.http_status, Some(502..=504)) {
                        let default_cooldown_secs = env.min_rate_limit_cooldown_secs.clamp(10, 30);
                        let reset_at_unix = extracted_reset
                            .filter(|&ts| ts > now_unix)
                            .unwrap_or_else(|| now_unix.saturating_add(default_cooldown_secs));
                        let clean_reason = obs
                            .error_summary
                            .as_deref()
                            .map(|s| redact_and_truncate(strip_partial_reasoning_excerpt(s), 400))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("HTTP {}", obs.http_status.unwrap_or(503)));
                        win.health = PoolHealthState::Cooldown {
                            reset_at_unix,
                            reason: clean_reason,
                        };
                        win.reset_at_unix = Some(reset_at_unix);
                    } else if !has_err_summary
                        && (obs.http_status.is_some_and(|s| (200..=299).contains(&s))
                            || obs.http_status.is_none())
                    {
                        let recovering_from_limit = !matches!(win.health, PoolHealthState::Healthy)
                            || (win.remaining_units.is_some_and(|r| r <= 0.0)
                                && win.reset_at_unix.is_some_and(|r| now_unix >= r));
                        win.health = PoolHealthState::Healthy;
                        if recovering_from_limit && obs.remaining_units.is_none() {
                            win.remaining_units = None;
                        }
                        if obs.headroom.is_none()
                            && obs.remaining_units.is_none()
                            && (!win.headroom.is_finite() || win.headroom <= 0.0)
                        {
                            win.headroom = 1.0;
                        }
                        win.reset_at_unix = normalized_reset;
                    } else if let Some(low) = err_header_low.as_deref() {
                        if is_rate_limit_error_text(low, obs.http_status) {
                            let floor = now_unix.saturating_add(env.min_rate_limit_cooldown_secs);
                            let retry_until = extracted_reset
                                .filter(|&ts| ts > now_unix)
                                .unwrap_or(floor)
                                .max(floor);
                            win.health = PoolHealthState::RateLimited {
                                retry_after_unix: retry_until,
                            };
                            win.headroom = 0.0;
                            win.reset_at_unix = Some(retry_until);
                        } else if is_auth_error_text(low, obs.http_status) {
                            win.health = PoolHealthState::Unauthenticated;
                            win.headroom = 0.0;
                            win.reset_at_unix = None;
                        } else if matches!(win.health, PoolHealthState::Healthy) {
                            let base = if win.headroom.is_finite() {
                                win.headroom.clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            win.headroom = (base * 0.5).clamp(0.1, 0.5);
                        }
                    }
                }

                win.updated_unix = now_unix;
                let allow_override_active_limits =
                    !preserve_hard_breaker && !is_passive_ok_probe && is_ok_status;
                if allow_override_active_limits {
                    self.upsert_quota_window(&win)?;
                } else {
                    self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                }
            }
            Ok(())
        })
    }

    pub fn record_surface_rate_limit(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        retry_after_secs: Option<u64>,
        reason: &str,
    ) -> Result<u64, String> {
        self.record_surface_rate_limit_at(slug, pool_id, retry_after_secs, reason, now_unix_secs())
    }

    fn record_surface_rate_limit_at(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        retry_after_secs: Option<u64>,
        reason: &str,
        now_unix: u64,
    ) -> Result<u64, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        self.with_immediate_tx(|| {
            let min_secs = parse_surface_kind(&canon)
                .map(|k| self.resolve_surface_safety_envelope(k, None).min_rate_limit_cooldown_secs)
                .unwrap_or(180);
            let effective_secs = retry_after_secs.unwrap_or(min_secs).max(min_secs);
            let mut reset_at_unix = now_unix.saturating_add(effective_secs);

            let target_pools = self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
            for pid in &target_pools {
                for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                    if let Some(until) = win.health.active_limit_until(now_unix) {
                        if until > reset_at_unix {
                            reset_at_unix = until;
                        }
                    }
                    win.health = PoolHealthState::RateLimited {
                        retry_after_unix: reset_at_unix,
                    };
                    win.headroom = 0.0;
                    win.reset_at_unix = Some(reset_at_unix);
                    win.updated_unix = now_unix;
                    self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                }
            }

            let lane_kind = default_lane_for_slug(&canon);
            self.insert_telemetry_usage_event(
                &canon,
                pool_id.or_else(|| target_pools.first()),
                lane_kind,
                "telemetry_rate_limited",
                now_unix.saturating_mul(1000),
                Some(429),
                Some(reset_at_unix.saturating_sub(now_unix)),
                Some(reason),
            );
            Ok(reset_at_unix)
        })
    }

    pub fn record_surface_quota_exhausted(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        reset_at_unix: Option<u64>,
        reason: &str,
    ) -> Result<u64, String> {
        self.record_surface_quota_exhausted_at(
            slug,
            pool_id,
            reset_at_unix,
            reason,
            now_unix_secs(),
        )
    }

    fn record_surface_quota_exhausted_at(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        reset_at_unix: Option<u64>,
        reason: &str,
        now_unix: u64,
    ) -> Result<u64, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        self.with_immediate_tx(|| {
            let base_min_secs = parse_surface_kind(&canon)
                .map(|k| self.resolve_surface_safety_envelope(k, None).min_exhaustion_cooldown_secs)
                .unwrap_or(DEFAULT_QUOTA_EXHAUSTION_COOLDOWN_SECS);
            let min_secs = if is_billing_exhaustion_error(None, Some(reason)) {
                base_min_secs.max(BILLING_EXHAUSTION_COOLDOWN_SECS)
            } else {
                base_min_secs
            };
            let floor_reset = now_unix.saturating_add(min_secs);
            let mut effective_reset = reset_at_unix
                .map(|ts| if ts > 1_000_000_000_000 { ts / 1000 } else { ts })
                .filter(|&ts| ts > now_unix)
                .unwrap_or(floor_reset)
                .max(floor_reset);

            let target_pools = self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
            for pid in &target_pools {
                for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                    if let Some(until) = win.health.active_limit_until(now_unix) {
                        if until > effective_reset {
                            effective_reset = until;
                        }
                    }
                    win.health = PoolHealthState::Exhausted {
                        reset_at_unix: effective_reset,
                    };
                    win.headroom = 0.0;
                    win.remaining_units = Some(0.0);
                    win.reset_at_unix = Some(effective_reset);
                    win.updated_unix = now_unix;
                    self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                }
            }

            let lane_kind = default_lane_for_slug(&canon);
            self.insert_telemetry_usage_event(
                &canon,
                pool_id.or_else(|| target_pools.first()),
                lane_kind,
                "telemetry_exhausted",
                now_unix.saturating_mul(1000),
                Some(429),
                Some(effective_reset.saturating_sub(now_unix)),
                Some(reason),
            );
            Ok(effective_reset)
        })
    }

    /// Trip the persistent escalating abuse/ToS circuit breaker (`6h -> 12h -> 24h` within 7d,
    /// `requires_manual_reset = true`) for `slug` in both `surface_circuit_breakers` and `quota_windows`.
    pub fn record_surface_abuse_breaker(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        reason: &str,
    ) -> Result<SurfaceCircuitBreakerState, String> {
        self.record_surface_abuse_breaker_at(slug, pool_id, reason, now_unix_secs())
    }

    fn record_surface_abuse_breaker_at(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        reason: &str,
        now_unix: u64,
    ) -> Result<SurfaceCircuitBreakerState, String> {
        const SEVEN_DAYS_SECS: u64 = 7 * 86_400;

        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        let last_signal = detect_abuse_or_tos_signal(None, reason)
            .unwrap_or("abuse_signal")
            .to_owned();
        let clean_reason = redact_and_truncate(strip_partial_reasoning_excerpt(reason), 400);

        self.with_immediate_tx(|| {
            let env =
                parse_surface_kind(&canon).map(|k| self.resolve_surface_safety_envelope(k, None));
            let base_secs = env.map(|e| e.abuse_breaker_base_secs).unwrap_or(21_600);
            let max_secs = env.map(|e| e.abuse_breaker_max_secs).unwrap_or(86_400);

            let prev: Option<(u64, u32)> = self
                .db
                .query_row(
                    "SELECT tripped_unix, trip_count FROM surface_circuit_breakers WHERE surface=?1",
                    params![canon],
                    |row| {
                        let tripped: i64 = row.get(0)?;
                        let count: i64 = row.get(1)?;
                        Ok((tripped.max(0) as u64, count.max(0) as u32))
                    },
                )
                .optional()
                .map_err(|e| format!("query surface_circuit_breakers failed: {e}"))?;

            let trip_count = match prev {
                Some((prev_tripped, prev_count))
                    if now_unix.saturating_sub(prev_tripped) <= SEVEN_DAYS_SECS =>
                {
                    prev_count.saturating_add(1).max(1)
                }
                _ => 1,
            };

            let shift = trip_count.saturating_sub(1).min(10);
            let duration_secs = base_secs.saturating_mul(1u64 << shift).min(max_secs);
            let reset_at_unix = now_unix.saturating_add(duration_secs);
            let target_pools = self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
            let effective_pool_id = pool_id.cloned().or_else(|| target_pools.first().cloned());

            self.db
                .execute(
                    "INSERT INTO surface_circuit_breakers(
                        surface, pool_id, tripped_unix, reset_at_unix, trip_count,
                        requires_manual_reset, reason, last_signal, cleared_unix, updated_unix
                     ) VALUES(?1,?2,?3,?4,?5,1,?6,?7,NULL,?8)
                     ON CONFLICT(surface) DO UPDATE SET
                        pool_id=COALESCE(excluded.pool_id, surface_circuit_breakers.pool_id),
                        tripped_unix=excluded.tripped_unix,
                        reset_at_unix=excluded.reset_at_unix,
                        trip_count=excluded.trip_count,
                        requires_manual_reset=1,
                        reason=excluded.reason,
                        last_signal=excluded.last_signal,
                        cleared_unix=NULL,
                        updated_unix=excluded.updated_unix",
                    params![
                        canon,
                        effective_pool_id.as_ref().map(QuotaPoolId::as_str),
                        u64_to_sql_i64(now_unix),
                        u64_to_sql_i64(reset_at_unix),
                        i64::from(trip_count),
                        clean_reason,
                        last_signal,
                        u64_to_sql_i64(now_unix),
                    ],
                )
                .map_err(|e| format!("upsert surface_circuit_breakers failed: {e}"))?;

            for pid in &target_pools {
                for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                    win.health = PoolHealthState::CircuitOpen {
                        tripped_unix: now_unix,
                        reset_at_unix,
                        trip_count,
                        requires_manual_reset: true,
                        reason: clean_reason.clone(),
                    };
                    win.headroom = 0.0;
                    win.reset_at_unix = Some(reset_at_unix);
                    win.updated_unix = now_unix;
                    self.upsert_quota_window(&win)?;
                }
            }

            let lane_kind = default_lane_for_slug(&canon);
            self.insert_telemetry_usage_event(
                &canon,
                effective_pool_id.as_ref(),
                lane_kind,
                "telemetry_circuit_open",
                now_unix.saturating_mul(1000),
                None,
                Some(duration_secs),
                Some(&clean_reason),
            );

            Ok(SurfaceCircuitBreakerState {
                surface: canon,
                pool_id: effective_pool_id,
                tripped_unix: now_unix,
                reset_at_unix,
                trip_count,
                requires_manual_reset: true,
                reason: clean_reason,
                last_signal,
            })
        })
    }

    /// Return the currently active circuit breaker for `slug` at `now_unix`, if any.
    /// Breakers with `requires_manual_reset == true` remain active even after `reset_at_unix`
    /// until explicitly cleared via `clear_surface_circuit_breaker`.
    pub fn active_surface_circuit_breaker(
        &self,
        slug: &str,
        now_unix: u64,
    ) -> Result<Option<SurfaceCircuitBreakerState>, String> {
        struct CircuitBreakerRow {
            pool_id: Option<String>,
            tripped_unix: i64,
            reset_at_unix: i64,
            trip_count: i64,
            requires_manual_reset: i64,
            reason: String,
            last_signal: String,
            cleared_unix: Option<i64>,
        }

        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        let row: Option<CircuitBreakerRow> = self
            .db
            .query_row(
                "SELECT pool_id, tripped_unix, reset_at_unix, trip_count,
                        requires_manual_reset, reason, last_signal, cleared_unix
                 FROM surface_circuit_breakers WHERE surface=?1",
                params![canon],
                |r| {
                    Ok(CircuitBreakerRow {
                        pool_id: r.get(0)?,
                        tripped_unix: r.get(1)?,
                        reset_at_unix: r.get(2)?,
                        trip_count: r.get(3)?,
                        requires_manual_reset: r.get(4)?,
                        reason: r.get(5)?,
                        last_signal: r.get(6)?,
                        cleared_unix: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("active_surface_circuit_breaker query failed: {e}"))?;

        let Some(cb_row) = row else {
            return Ok(None);
        };

        if cb_row.cleared_unix.is_some() {
            return Ok(None);
        }

        let requires_manual_reset = cb_row.requires_manual_reset != 0;
        let reset_at_u64 = cb_row.reset_at_unix.max(0) as u64;
        if !requires_manual_reset && now_unix >= reset_at_u64 {
            return Ok(None);
        }

        Ok(Some(SurfaceCircuitBreakerState {
            surface: canon,
            pool_id: cb_row.pool_id.and_then(|s| QuotaPoolId::from_raw(s).ok()),
            tripped_unix: cb_row.tripped_unix.max(0) as u64,
            reset_at_unix: reset_at_u64,
            trip_count: cb_row.trip_count.max(1) as u32,
            requires_manual_reset,
            reason: cb_row.reason,
            last_signal: cb_row.last_signal,
        }))
    }

    /// Explicitly clear an open circuit breaker AND reset any active `RateLimited`,
    /// `Cooldown`, or `Exhausted` quota windows for `slug` back to `Healthy`.
    /// Retains the 7-day escalation counter in `surface_circuit_breakers` so repeat
    /// abuse signals within 7 days continue escalating `6h -> 12h -> 24h`.
    pub fn clear_surface_circuit_breaker(&self, slug: &str) -> Result<bool, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        let now_unix = now_unix_secs();

        self.with_immediate_tx(|| {
            let cb_cleared = self
                .db
                .execute(
                    "UPDATE surface_circuit_breakers
                     SET cleared_unix=?2, updated_unix=?2
                     WHERE surface=?1 AND cleared_unix IS NULL",
                    params![canon, u64_to_sql_i64(now_unix)],
                )
                .map_err(|e| format!("clear_surface_circuit_breaker update failed: {e}"))?;

            let mut changed = cb_cleared > 0;
            let matching_pool_ids: BTreeSet<QuotaPoolId> = self
                .list_pools()?
                .into_iter()
                .filter(|p| PoolSurfaceKind::canonical_preference_slug(&p.surface) == canon)
                .map(|p| p.pool_id)
                .collect();

            for mut win in self.list_quota_windows()? {
                if !matching_pool_ids.contains(&win.pool_id) {
                    continue;
                }
                if matches!(
                    win.health,
                    PoolHealthState::CircuitOpen { .. }
                        | PoolHealthState::RateLimited { .. }
                        | PoolHealthState::Cooldown { .. }
                        | PoolHealthState::Exhausted { .. }
                        | PoolHealthState::Disconnected { .. }
                        | PoolHealthState::Unauthenticated
                ) {
                    win.health = PoolHealthState::Healthy;
                    win.headroom = 1.0;
                    win.remaining_units = None;
                    win.reset_at_unix = None;
                    win.updated_unix = now_unix;
                    self.upsert_quota_window(&win)?;
                    changed = true;
                }
            }

            Ok(changed)
        })
    }

    /// Classify and persist a surface execution outcome (healthy, rate limited, exhausted,
    /// abuse circuit breaker tripped, unauthenticated, or degraded) into `fabric.sqlite`.
    pub fn record_surface_outcome(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        lane_kind: SurfaceLaneKind,
        err: Option<&str>,
        retry_after_secs: Option<u64>,
        http_status: Option<u16>,
    ) -> Result<SurfaceOutcomeAction, String> {
        self.record_surface_outcome_at(
            slug,
            pool_id,
            lane_kind,
            err,
            retry_after_secs,
            http_status,
            now_unix_secs(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_surface_outcome_at(
        &self,
        slug: &str,
        pool_id: Option<&QuotaPoolId>,
        lane_kind: SurfaceLaneKind,
        err: Option<&str>,
        retry_after_secs: Option<u64>,
        http_status: Option<u16>,
        now_unix: u64,
    ) -> Result<SurfaceOutcomeAction, String> {
        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        let trimmed_err = err.map(str::trim).filter(|s| !s.is_empty());

        self.with_immediate_tx(|| {
            if trimmed_err.is_none() && http_status.is_none_or(|s| (200..=299).contains(&s)) {
                if let Some(cb) = self.active_surface_circuit_breaker(&canon, now_unix)? {
                    return Ok(SurfaceOutcomeAction::AbuseBreakerTripped(cb));
                }
                let target_pools =
                    self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
                for pid in &target_pools {
                    for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                        if !win.health.is_hard_breaker() {
                            if !matches!(win.health, PoolHealthState::Healthy)
                                || win.remaining_units.is_some_and(|r| r <= 0.0)
                            {
                                win.remaining_units = None;
                            }
                            win.health = PoolHealthState::Healthy;
                            win.headroom = 1.0;
                            win.reset_at_unix = None;
                            win.updated_unix = now_unix;
                            self.upsert_quota_window(&win)?;
                        }
                    }
                }
                self.insert_telemetry_usage_event(
                    &canon,
                    pool_id.or_else(|| target_pools.first()),
                    lane_kind,
                    "telemetry_healthy",
                    now_unix.saturating_mul(1000),
                    http_status,
                    None,
                    None,
                );
                return Ok(SurfaceOutcomeAction::Healthy);
            }

            let header = trimmed_err
                .map(strip_partial_reasoning_excerpt)
                .unwrap_or("");
            if let Some(signal) = detect_abuse_or_tos_signal(http_status, header) {
                let reason = if header.is_empty() {
                    format!("{signal} (HTTP {})", http_status.unwrap_or(403))
                } else {
                    format!("{signal}: {header}")
                };
                let cb =
                    self.record_surface_abuse_breaker_at(&canon, pool_id, &reason, now_unix)?;
                return Ok(SurfaceOutcomeAction::AbuseBreakerTripped(cb));
            }

            let extracted_reset = (!header.is_empty())
                .then(|| extract_retry_unix_from_text(header, now_unix, 0))
                .flatten();
            let effective_retry_secs = retry_after_secs.or_else(|| {
                extracted_reset.and_then(|ts| (ts > now_unix).then_some(ts - now_unix))
            });

            let low = header.to_ascii_lowercase();
            if is_exhaustion_error_text(&low, http_status) {
                let is_billing = is_billing_exhaustion_error(http_status, Some(header));
                let explicit_reset = extracted_reset
                    .or_else(|| retry_after_secs.map(|s| now_unix.saturating_add(s)));
                let explicit_reset = if is_billing {
                    let billing_floor = now_unix.saturating_add(BILLING_EXHAUSTION_COOLDOWN_SECS);
                    Some(explicit_reset.map_or(billing_floor, |ts| ts.max(billing_floor)))
                } else {
                    explicit_reset
                };
                let reset_at_unix = self.record_surface_quota_exhausted_at(
                    &canon,
                    pool_id,
                    explicit_reset,
                    if header.is_empty() {
                        if is_billing {
                            "HTTP 402 payment required"
                        } else {
                            "quota exhausted"
                        }
                    } else {
                        header
                    },
                    now_unix,
                )?;
                return Ok(SurfaceOutcomeAction::Exhausted { reset_at_unix });
            }

            if is_rate_limit_error_text(&low, http_status) {
                let reset_at_unix = self.record_surface_rate_limit_at(
                    &canon,
                    pool_id,
                    effective_retry_secs,
                    if header.is_empty() {
                        "rate limited"
                    } else {
                        header
                    },
                    now_unix,
                )?;
                return Ok(SurfaceOutcomeAction::RateLimited { reset_at_unix });
            }

            if is_auth_error_text(&low, http_status) {
                let target_pools =
                    self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
                for pid in &target_pools {
                    for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                        if !win.health.is_hard_breaker() {
                            win.health = PoolHealthState::Unauthenticated;
                            win.headroom = 0.0;
                            win.reset_at_unix = None;
                            win.updated_unix = now_unix;
                            self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                        }
                    }
                }
                self.insert_telemetry_usage_event(
                    &canon,
                    pool_id.or_else(|| target_pools.first()),
                    lane_kind,
                    "telemetry_unauthenticated",
                    now_unix.saturating_mul(1000),
                    http_status,
                    None,
                    Some(header),
                );
                return Ok(SurfaceOutcomeAction::Unauthenticated);
            }

            let target_pools = self.ensure_target_pools_for_surface(&canon, pool_id, now_unix)?;
            for pid in &target_pools {
                for mut win in self.windows_for_pool_or_default(pid, &canon, now_unix)? {
                    if matches!(win.health, PoolHealthState::Healthy) {
                        let base = if win.headroom.is_finite() {
                            win.headroom.clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        win.headroom = (base * 0.5).clamp(0.1, 0.5);
                        win.updated_unix = now_unix;
                        self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                    }
                }
            }
            self.insert_telemetry_usage_event(
                &canon,
                pool_id.or_else(|| target_pools.first()),
                lane_kind,
                "telemetry_degraded",
                now_unix.saturating_mul(1000),
                http_status,
                None,
                Some(header),
            );
            Ok(SurfaceOutcomeAction::Degraded)
        })
    }

    /// Persist a cross-process browser pacing cooldown for `"gemini_web_tasks"` respecting
    /// the adaptive ToS spacing floor (`>= 45s` / active browser preset floor in production;
    /// `0s` only in `#[cfg(test)]` with `AI_PERSONAS_BROWSER_COOLDOWN_SECS=0`).
    pub fn record_browser_pacing(&self, cooldown_secs: u64, now_unix: u64) -> Result<u64, String> {
        let slug = PoolSurfaceKind::GeminiWebTasks.surface_slug();
        self.with_immediate_tx(|| {
            let env =
                self.resolve_surface_safety_envelope(PoolSurfaceKind::GeminiWebTasks, None);
            let floor_secs = env.min_launch_spacing_ms.div_ceil(1000);
            let effective_secs = cooldown_secs.max(floor_secs);
            if effective_secs == 0 {
                return Ok(now_unix);
            }

            let mut next_allowed = now_unix.saturating_add(effective_secs);
            let target_pools = self.ensure_target_pools_for_surface(slug, None, now_unix)?;
            for pid in &target_pools {
                for mut win in self.windows_for_pool_or_default(pid, slug, now_unix)? {
                    if let Some(until) = win.health.active_limit_until(now_unix) {
                        if until > next_allowed {
                            next_allowed = until;
                        }
                    }
                    win.health = PoolHealthState::Cooldown {
                        reset_at_unix: next_allowed,
                        reason: "browser inter-task pacing cooldown".to_owned(),
                    };
                    win.reset_at_unix = Some(next_allowed);
                    win.updated_unix = now_unix;
                    self.upsert_quota_window_preserving_active_limits(&win, now_unix)?;
                }
            }
            Ok(next_allowed)
        })
    }

    /// Record a browser task dispatch into `surface_usage_events` for `"gemini_web_tasks"`
    /// so rolling hourly/daily caps and cross-process launch spacing persist across restarts.
    pub fn record_browser_dispatch(&self, task_id: &str, now_unix: u64) -> Result<(), String> {
        let slug = PoolSurfaceKind::GeminiWebTasks.surface_slug();
        let pool_id = self.resolve_pool_id(PoolSurfaceKind::GeminiWebTasks, None, None);
        let now_ms = now_unix.saturating_mul(1000);
        self.db
            .execute(
                "INSERT INTO surface_usage_events(
                    surface, pool_id, lane_kind, outcome, launched_unix_ms, detail
                 ) VALUES(?1,?2,?3,'browser_dispatch',?4,?5)",
                params![
                    slug,
                    pool_id.as_ref().map(QuotaPoolId::as_str),
                    SurfaceLaneKind::WorkcellBrowser.as_str(),
                    u64_to_sql_i64(now_ms),
                    truncate_utf8(task_id.trim(), 200),
                ],
            )
            .map_err(|e| format!("record_browser_dispatch failed: {e}"))?;
        Ok(())
    }

    /// Compute the persistent rolling hourly/daily browser budget, pacing cooldown,
    /// adaptive plan/preset metadata, and circuit-breaker snapshot for `"gemini_web_tasks"` at `now_unix`.
    pub fn browser_budget_snapshot(&self, now_unix: u64) -> Result<BrowserBudgetSnapshot, String> {
        let slug = PoolSurfaceKind::GeminiWebTasks.surface_slug();
        let detected_plan = self.get_detected_browser_plan()?;
        let configured_preset = self.get_browser_budget_preset()?;
        let effective_preset = configured_preset.resolve_concrete(detected_plan);
        let env = self.resolve_surface_safety_envelope(PoolSurfaceKind::GeminiWebTasks, None);
        let hourly_cap = env
            .max_requests_per_hour
            .unwrap_or(6)
            .clamp(1, BROWSER_TOS_MAX_HOURLY_CAP);
        let daily_cap = env
            .max_requests_per_day
            .unwrap_or(20)
            .clamp(1, BROWSER_TOS_MAX_DAILY_CAP);
        let min_spacing_secs = env.min_launch_spacing_ms.div_ceil(1000);

        let now_ms = now_unix.saturating_mul(1000);
        let day_cutoff_ms = now_ms.saturating_sub(86_400_000);
        let hour_cutoff_ms = now_ms.saturating_sub(3_600_000);

        let mut stmt = self
            .db
            .prepare(
                "SELECT launched_unix_ms FROM surface_usage_events
                 WHERE surface=?1 AND outcome NOT GLOB 'telemetry_*' AND launched_unix_ms > ?2
                 ORDER BY launched_unix_ms ASC",
            )
            .map_err(|e| format!("browser_budget_snapshot prepare failed: {e}"))?;
        let daily_ts: Vec<u64> = stmt
            .query_map(params![slug, u64_to_sql_i64(day_cutoff_ms)], |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as u64)
            })
            .map_err(|e| format!("browser_budget_snapshot query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("browser_budget_snapshot row failed: {e}"))?;

        let hourly_ts: Vec<u64> = daily_ts
            .iter()
            .copied()
            .filter(|&ts| ts > hour_cutoff_ms)
            .collect();

        let hourly_used = hourly_ts.len() as u32;
        let daily_used = daily_ts.len() as u32;

        let mut next_budget_slot_unix: Option<u64> = None;
        if hourly_used >= hourly_cap && hourly_cap > 0 {
            let idx = hourly_ts.len().saturating_sub(hourly_cap as usize);
            let slot = hourly_ts[idx]
                .min(now_ms)
                .saturating_add(3_600_000)
                .div_ceil(1000);
            next_budget_slot_unix = Some(next_budget_slot_unix.map_or(slot, |cur| cur.max(slot)));
        }
        if daily_used >= daily_cap && daily_cap > 0 {
            let idx = daily_ts.len().saturating_sub(daily_cap as usize);
            let slot = daily_ts[idx]
                .min(now_ms)
                .saturating_add(86_400_000)
                .div_ceil(1000);
            next_budget_slot_unix = Some(next_budget_slot_unix.map_or(slot, |cur| cur.max(slot)));
        }

        let mut next_allowed_unix: Option<u64> = next_budget_slot_unix;

        if env.min_launch_spacing_ms > 0 {
            let last_launch_ms: Option<u64> = daily_ts.last().copied().or_else(|| {
                self.db
                    .query_row(
                        "SELECT MAX(launched_unix_ms) FROM surface_usage_events
                         WHERE surface=?1 AND outcome NOT GLOB 'telemetry_*'",
                        params![slug],
                        |r| Ok(r.get::<_, Option<i64>>(0)?.map(|v| v.max(0) as u64)),
                    )
                    .ok()
                    .flatten()
            });
            if let Some(last_ms) = last_launch_ms {
                let spacing_until = last_ms
                    .min(now_ms)
                    .saturating_add(env.min_launch_spacing_ms)
                    .div_ceil(1000);
                if spacing_until > now_unix {
                    next_allowed_unix =
                        Some(next_allowed_unix.map_or(spacing_until, |cur| cur.max(spacing_until)));
                }
            }
        }

        let matching_pool_ids: BTreeSet<QuotaPoolId> = self
            .list_pools()?
            .into_iter()
            .filter(|p| PoolSurfaceKind::from_slug(&p.surface) == Some(PoolSurfaceKind::GeminiWebTasks))
            .map(|p| p.pool_id)
            .collect();
        for win in self.list_quota_windows()? {
            if !matching_pool_ids.contains(&win.pool_id) {
                continue;
            }
            if let Some(until) = win.health.active_limit_until(now_unix) {
                if until > now_unix {
                    next_allowed_unix = Some(next_allowed_unix.map_or(until, |cur| cur.max(until)));
                }
            }
        }

        let cb_row: Option<(i64, i64, String, Option<i64>)> = self
            .db
            .query_row(
                "SELECT reset_at_unix, requires_manual_reset, reason, cleared_unix
                 FROM surface_circuit_breakers WHERE surface=?1",
                params![slug],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| format!("browser_budget_snapshot cb query failed: {e}"))?;

        let (breaker_until_unix, breaker_reason, breaker_cleared_at_unix) = match cb_row {
            Some((reset_at, manual_i, reason, None)) => {
                let until = reset_at.max(0) as u64;
                let active = manual_i != 0 || now_unix < until;
                if active {
                    next_allowed_unix = Some(next_allowed_unix.map_or(until, |cur| cur.max(until)));
                    (Some(until), Some(reason), None)
                } else {
                    (None, None, None)
                }
            }
            Some((_, _, _, Some(cleared))) => (None, None, Some(cleared.max(0) as u64)),
            None => (None, None, None),
        };

        Ok(BrowserBudgetSnapshot {
            hourly_used,
            hourly_cap,
            daily_used,
            daily_cap,
            next_allowed_unix,
            next_budget_slot_unix,
            breaker_until_unix,
            breaker_reason,
            breaker_cleared_at_unix,
            min_spacing_secs,
            plan_tier: detected_plan.unwrap_or_default().as_str().to_owned(),
            preset: configured_preset.as_str().to_owned(),
            effective_preset: effective_preset.as_str().to_owned(),
        })
    }

    fn reap_stale_surface_leases(
        &self,
        surface_filter: Option<&str>,
        now_unix_ms: u64,
    ) -> Result<usize, String> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut reaped = match surface_filter {
            Some(slug) => self
                .db
                .execute(
                    "DELETE FROM surface_leases WHERE surface=?1 AND expires_unix_ms <= ?2",
                    params![slug, u64_to_sql_i64(now_unix_ms)],
                )
                .map_err(|e| format!("reap expired surface_leases failed: {e}"))?,
            None => self
                .db
                .execute(
                    "DELETE FROM surface_leases WHERE expires_unix_ms <= ?1",
                    params![u64_to_sql_i64(now_unix_ms)],
                )
                .map_err(|e| format!("reap expired surface_leases failed: {e}"))?,
        };

        #[cfg(unix)]
        {
            let current_pid = std::process::id();
            let live_rows: Vec<(String, i64)> = match surface_filter {
                Some(slug) => {
                    let mut stmt = self
                        .db
                        .prepare("SELECT lease_id, owner_pid FROM surface_leases WHERE surface=?1")
                        .map_err(|e| format!("select live leases failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![slug], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(|e| format!("query live leases failed: {e}"))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("collect live leases failed: {e}"))?
                }
                None => {
                    let mut stmt = self
                        .db
                        .prepare("SELECT lease_id, owner_pid FROM surface_leases")
                        .map_err(|e| format!("select live leases failed: {e}"))?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(|e| format!("query live leases failed: {e}"))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("collect live leases failed: {e}"))?
                }
            };
            for (lease_id, owner_pid) in live_rows {
                if owner_pid > 0 {
                    let pid = owner_pid as u32;
                    if pid != current_pid && is_unix_pid_dead(pid) {
                        reaped += self
                            .db
                            .execute(
                                "DELETE FROM surface_leases WHERE lease_id=?1",
                                params![lease_id],
                            )
                            .map_err(|e| format!("reap dead-PID lease failed: {e}"))?;
                    }
                }
            }
        }

        Ok(reaped)
    }

    fn count_active_leases_for_surface(
        &self,
        slug: &str,
        now_unix_ms: u64,
    ) -> Result<u32, String> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT owner_pid FROM surface_leases
                 WHERE surface=?1 AND expires_unix_ms > ?2",
            )
            .map_err(|e| format!("count_active_leases prepare failed: {e}"))?;
        let current_pid = std::process::id();
        let pids = stmt
            .query_map(params![slug, u64_to_sql_i64(now_unix_ms)], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| format!("count_active_leases query failed: {e}"))?;
        let mut count = 0u32;
        for row in pids {
            let pid_i = row.map_err(|e| format!("count_active_leases row failed: {e}"))?;
            if pid_i > 0 {
                let pid = pid_i as u32;
                if pid != current_pid && is_unix_pid_dead(pid) {
                    continue;
                }
            }
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    fn query_launch_timestamps_since(
        &self,
        slug: &str,
        since_unix_ms: u64,
    ) -> Result<Vec<u64>, String> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT launched_unix_ms FROM surface_usage_events
                 WHERE surface=?1 AND outcome NOT GLOB 'telemetry_*' AND launched_unix_ms > ?2
                 ORDER BY launched_unix_ms ASC",
            )
            .map_err(|e| format!("query_launch_timestamps prepare failed: {e}"))?;
        let rows = stmt
            .query_map(params![slug, u64_to_sql_i64(since_unix_ms)], |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as u64)
            })
            .map_err(|e| format!("query_launch_timestamps query failed: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("query_launch_timestamps collect failed: {e}"))
    }

    /// Extend an active `surface_leases` row's heartbeat and expiry timestamps.
    /// Returns `Ok(true)` if the lease row was updated, or `Ok(false)` if already released/reaped.
    pub fn heartbeat_surface_lease(
        &self,
        lease_id: &str,
        extend_ttl_secs: u64,
    ) -> Result<bool, String> {
        let now_ms = now_unix_ms();
        let expires_ms = now_ms.saturating_add(extend_ttl_secs.max(1).saturating_mul(1000));
        let updated = self
            .db
            .execute(
                "UPDATE surface_leases SET heartbeat_unix_ms=?2, expires_unix_ms=?3 WHERE lease_id=?1",
                params![
                    lease_id,
                    u64_to_sql_i64(now_ms),
                    u64_to_sql_i64(expires_ms),
                ],
            )
            .map_err(|e| format!("surface lease heartbeat failed: {e}"))?;
        Ok(updated > 0)
    }

    /// Atomically validate surface enablement, circuit breakers, cooldowns, concurrency cap,
    /// rolling RPM/RPH/RPD velocity budgets, and deterministic launch spacing, acquiring
    /// a cross-process RAII `SurfaceLeaseGuard` inside a SQLite `BEGIN IMMEDIATE` transaction.
    pub fn try_acquire_surface_lease(
        &self,
        surface: PoolSurfaceKind,
        lane_kind: SurfaceLaneKind,
        owner_label: &str,
        ttl_secs: u64,
    ) -> Result<SurfaceLeaseGuard, SurfaceLeaseDenied> {
        self.try_acquire_surface_lease_at(surface, lane_kind, owner_label, ttl_secs, now_unix_ms())
    }

    fn try_acquire_surface_lease_at(
        &self,
        surface: PoolSurfaceKind,
        lane_kind: SurfaceLaneKind,
        owner_label: &str,
        ttl_secs: u64,
        now_unix_ms: u64,
    ) -> Result<SurfaceLeaseGuard, SurfaceLeaseDenied> {
        self.try_acquire_surface_lease_for_pool_at(
            surface,
            lane_kind,
            owner_label,
            ttl_secs,
            None,
            now_unix_ms,
        )
    }

    fn try_acquire_surface_lease_for_pool_at(
        &self,
        surface: PoolSurfaceKind,
        lane_kind: SurfaceLaneKind,
        owner_label: &str,
        ttl_secs: u64,
        preferred_pool_id: Option<&QuotaPoolId>,
        now_unix_ms: u64,
    ) -> Result<SurfaceLeaseGuard, SurfaceLeaseDenied> {
        let slug = surface.surface_slug();
        let now_unix = now_unix_ms / 1000;

        let tx = TxRollbackGuard::begin_immediate(&self.db)
            .map_err(SurfaceLeaseDenied::RegistryError)?;

        if self.is_surface_explicitly_disabled(slug) {
            return Err(SurfaceLeaseDenied::Disabled { surface });
        }

        if let Some(cb) = self
            .active_surface_circuit_breaker(slug, now_unix)
            .map_err(SurfaceLeaseDenied::RegistryError)?
        {
            return Err(SurfaceLeaseDenied::CircuitOpen {
                surface,
                reset_at_unix: cb.reset_at_unix,
                requires_manual_reset: cb.requires_manual_reset,
                reason: cb.reason,
            });
        }

        let pools = self
            .list_pools()
            .map_err(SurfaceLeaseDenied::RegistryError)?;
        let all_surface_pools: Vec<EnrolledPool> = pools
            .into_iter()
            .filter(|p| PoolSurfaceKind::from_slug(&p.surface) == Some(surface))
            .collect();
        let matching_pools: Vec<EnrolledPool> = all_surface_pools
            .iter()
            .filter(|p| p.enabled)
            .cloned()
            .collect();
        if !all_surface_pools.is_empty() && matching_pools.is_empty() {
            return Err(SurfaceLeaseDenied::Disabled { surface });
        }
        let windows = self
            .list_quota_windows()
            .map_err(SurfaceLeaseDenied::RegistryError)?;

        let mut any_pool_has_window = false;
        let mut any_pool_routable = false;
        let mut earliest_cooldown: Option<(u64, String)> = None;
        let mut selected_pool_id: Option<QuotaPoolId> = None;
        let mut max_included_units: Option<f64> = None;

        for pool in &matching_pools {
            let pool_wins: Vec<&QuotaWindow> = windows
                .iter()
                .filter(|w| w.pool_id == pool.pool_id)
                .collect();
            for w in &pool_wins {
                if let PoolHealthState::CircuitOpen {
                    reset_at_unix,
                    requires_manual_reset,
                    reason,
                    ..
                } = &w.health
                {
                    if *requires_manual_reset || now_unix < *reset_at_unix {
                        return Err(SurfaceLeaseDenied::CircuitOpen {
                            surface,
                            reset_at_unix: *reset_at_unix,
                            requires_manual_reset: *requires_manual_reset,
                            reason: reason.clone(),
                        });
                    }
                }
            }
            if pool_wins.is_empty() {
                any_pool_routable = true;
                if selected_pool_id.is_none() || preferred_pool_id == Some(&pool.pool_id) {
                    selected_pool_id = Some(pool.pool_id.clone());
                }
                if let Some(u) = pool.included_units.filter(|u| u.is_finite() && *u >= 1.0) {
                    max_included_units = Some(max_included_units.map_or(u, |cur| cur.max(u)));
                }
            } else {
                any_pool_has_window = true;
                let pool_routable = pool_wins.iter().all(|w| {
                    w.health.is_routable_at(now_unix)
                        && !is_window_exhausted_until_future(w, now_unix)
                });
                if pool_routable {
                    any_pool_routable = true;
                    if selected_pool_id.is_none() || preferred_pool_id == Some(&pool.pool_id) {
                        selected_pool_id = Some(pool.pool_id.clone());
                    }
                    if let Some(u) = pool.included_units.filter(|u| u.is_finite() && *u >= 1.0) {
                        max_included_units = Some(max_included_units.map_or(u, |cur| cur.max(u)));
                    }
                } else {
                    let mut pool_until: Option<(u64, String)> = None;
                    for w in &pool_wins {
                        let exhausted_future = is_window_exhausted_until_future(w, now_unix);
                        if w.health.is_routable_at(now_unix) && !exhausted_future {
                            continue;
                        }
                        let (until, reason) = if exhausted_future
                            && matches!(w.health, PoolHealthState::Healthy)
                        {
                            (
                                w.reset_at_unix
                                    .unwrap_or_else(|| now_unix.saturating_add(60)),
                                "quota window exhausted".to_owned(),
                            )
                        } else {
                            match &w.health {
                                PoolHealthState::RateLimited { retry_after_unix } => {
                                    (*retry_after_unix, "rate limited (HTTP 429)".to_owned())
                                }
                                PoolHealthState::Cooldown {
                                    reset_at_unix,
                                    reason,
                                } => (
                                    *reset_at_unix,
                                    if reason.is_empty() {
                                        "cooldown active".to_owned()
                                    } else {
                                        reason.clone()
                                    },
                                ),
                                PoolHealthState::Exhausted { reset_at_unix } => {
                                    (*reset_at_unix, "quota window exhausted".to_owned())
                                }
                                PoolHealthState::Unauthenticated => {
                                    (now_unix.saturating_add(300), "unauthenticated".to_owned())
                                }
                                PoolHealthState::Disconnected { reason, .. } => {
                                    (now_unix.saturating_add(60), reason.clone())
                                }
                                PoolHealthState::Healthy | PoolHealthState::CircuitOpen { .. } => {
                                    continue
                                }
                            }
                        };
                        match &pool_until {
                            None => pool_until = Some((until, reason)),
                            Some((cur_until, _)) if until > *cur_until => {
                                pool_until = Some((until, reason))
                            }
                            _ => {}
                        }
                    }
                    if let Some((until, reason)) = pool_until {
                        match &earliest_cooldown {
                            None => earliest_cooldown = Some((until, reason)),
                            Some((cur_until, _)) if until < *cur_until => {
                                earliest_cooldown = Some((until, reason))
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        if any_pool_has_window && !any_pool_routable {
            let (reset_at_unix, reason) = earliest_cooldown
                .unwrap_or_else(|| (now_unix.saturating_add(60), "surface not routable".to_owned()));
            return Err(SurfaceLeaseDenied::Cooldown {
                surface,
                reset_at_unix,
                reason,
            });
        }

        let env = self.resolve_surface_safety_envelope(surface, max_included_units);

        self.reap_stale_surface_leases(Some(slug), now_unix_ms)
            .map_err(SurfaceLeaseDenied::RegistryError)?;

        let active = self
            .count_active_leases_for_surface(slug, now_unix_ms)
            .map_err(SurfaceLeaseDenied::RegistryError)?;
        if active >= env.max_concurrent_inflight {
            return Err(SurfaceLeaseDenied::ConcurrencyFull {
                surface,
                active,
                max: env.max_concurrent_inflight,
            });
        }

        let day_ts = self
            .query_launch_timestamps_since(slug, now_unix_ms.saturating_sub(86_400_000))
            .map_err(SurfaceLeaseDenied::RegistryError)?;

        if let Some(limit) = env.max_requests_per_day {
            if day_ts.len() as u32 >= limit && limit > 0 {
                let idx = day_ts.len().saturating_sub(limit as usize);
                let retry_after_ms = day_ts[idx]
                    .min(now_unix_ms)
                    .saturating_add(86_400_000)
                    .saturating_sub(now_unix_ms)
                    .max(1);
                return Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                    surface,
                    window: "day",
                    used: day_ts.len() as u32,
                    limit,
                    retry_after_ms,
                });
            }
        }

        let hour_cutoff = now_unix_ms.saturating_sub(3_600_000);
        let hour_ts: Vec<u64> = day_ts.iter().copied().filter(|&t| t > hour_cutoff).collect();
        if let Some(limit) = env.max_requests_per_hour {
            if hour_ts.len() as u32 >= limit && limit > 0 {
                let idx = hour_ts.len().saturating_sub(limit as usize);
                let retry_after_ms = hour_ts[idx]
                    .min(now_unix_ms)
                    .saturating_add(3_600_000)
                    .saturating_sub(now_unix_ms)
                    .max(1);
                return Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                    surface,
                    window: "hour",
                    used: hour_ts.len() as u32,
                    limit,
                    retry_after_ms,
                });
            }
        }

        if env.min_launch_spacing_ms > 0 {
            let last_launch_ms = day_ts.last().copied().or_else(|| {
                self.db
                    .query_row(
                        "SELECT MAX(launched_unix_ms) FROM surface_usage_events
                         WHERE surface=?1 AND outcome NOT GLOB 'telemetry_*'",
                        params![slug],
                        |r| Ok(r.get::<_, Option<i64>>(0)?.map(|v| v.max(0) as u64)),
                    )
                    .ok()
                    .flatten()
            });
            if let Some(last_ms) = last_launch_ms {
                let elapsed = now_unix_ms.saturating_sub(last_ms);
                if elapsed < env.min_launch_spacing_ms {
                    return Err(SurfaceLeaseDenied::LaunchSpacingWait {
                        surface,
                        wait_ms: env.min_launch_spacing_ms - elapsed,
                    });
                }
            }
        }

        let min_cutoff = now_unix_ms.saturating_sub(60_000);
        let min_ts: Vec<u64> = hour_ts.iter().copied().filter(|&t| t > min_cutoff).collect();
        if let Some(limit) = env.max_requests_per_minute {
            if min_ts.len() as u32 >= limit && limit > 0 {
                let idx = min_ts.len().saturating_sub(limit as usize);
                let retry_after_ms = min_ts[idx]
                    .min(now_unix_ms)
                    .saturating_add(60_000)
                    .saturating_sub(now_unix_ms)
                    .max(1);
                return Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                    surface,
                    window: "minute",
                    used: min_ts.len() as u32,
                    limit,
                    retry_after_ms,
                });
            }
        }

        let lease_id = next_surface_lease_id(surface, now_unix_ms);
        let expires_unix_ms = now_unix_ms.saturating_add(ttl_secs.max(1).saturating_mul(1000));
        let clean_label = truncate_utf8(owner_label.trim(), 160);

        self.db
            .execute(
                "INSERT INTO surface_leases(
                    lease_id, surface, pool_id, lane_kind, owner_pid, owner_label,
                    acquired_unix_ms, heartbeat_unix_ms, expires_unix_ms
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    lease_id,
                    slug,
                    selected_pool_id.as_ref().map(QuotaPoolId::as_str),
                    lane_kind.as_str(),
                    i64::from(std::process::id()),
                    clean_label,
                    u64_to_sql_i64(now_unix_ms),
                    u64_to_sql_i64(now_unix_ms),
                    u64_to_sql_i64(expires_unix_ms),
                ],
            )
            .map_err(|e| SurfaceLeaseDenied::RegistryError(format!("insert surface_leases failed: {e}")))?;

        self.db
            .execute(
                "INSERT INTO surface_usage_events(
                    surface, pool_id, lane_kind, outcome, launched_unix_ms, detail
                 ) VALUES(?1,?2,?3,'inflight',?4,?5)",
                params![
                    slug,
                    selected_pool_id.as_ref().map(QuotaPoolId::as_str),
                    lane_kind.as_str(),
                    u64_to_sql_i64(now_unix_ms),
                    clean_label,
                ],
            )
            .map_err(|e| {
                SurfaceLeaseDenied::RegistryError(format!("insert surface_usage_events failed: {e}"))
            })?;
        let event_id = self.db.last_insert_rowid();

        // Periodically prune usage events older than 30 days inside the existing write transaction
        // so `surface_usage_events` remains bounded without touching active windows or hot reads.
        const USAGE_RETENTION_MS: u64 = 30 * 86_400_000;
        if (LEASE_SEQUENCE.load(Ordering::Relaxed) & 63) == 0 && now_unix_ms > USAGE_RETENTION_MS {
            let retention_cutoff_ms = now_unix_ms - USAGE_RETENTION_MS;
            let _ = self.db.execute(
                "DELETE FROM surface_usage_events WHERE surface=?1 AND launched_unix_ms < ?2",
                params![slug, u64_to_sql_i64(retention_cutoff_ms)],
            );
        }

        tx.commit().map_err(SurfaceLeaseDenied::RegistryError)?;

        Ok(SurfaceLeaseGuard {
            db_path: self.path.clone(),
            lease_id,
            event_id,
            surface,
            pool_id: selected_pool_id,
            lane_kind,
            completed: false,
        })
    }

    /// Build a live pure-read safety snapshot (concurrency, rolling RPM/RPH/RPD, launch spacing
    /// wait, health, headroom, circuit breaker, and disable status) for `surface` without
    /// acquiring any SQLite write lock.
    pub fn surface_safety_snapshot(
        &self,
        surface: PoolSurfaceKind,
        included_units: Option<f64>,
        now_unix_ms: u64,
    ) -> Result<SurfaceSafetySnapshot, String> {
        let all_pools = self.list_pools()?;
        let all_windows = self.list_quota_windows()?;
        self.surface_safety_snapshot_with_data(
            surface,
            included_units,
            now_unix_ms,
            &all_pools,
            &all_windows,
        )
    }

    fn surface_safety_snapshot_with_data(
        &self,
        surface: PoolSurfaceKind,
        included_units: Option<f64>,
        now_unix_ms: u64,
        all_pools: &[EnrolledPool],
        all_windows: &[QuotaWindow],
    ) -> Result<SurfaceSafetySnapshot, String> {
        let slug = surface.surface_slug();
        let now_unix = now_unix_ms / 1000;

        let pools: Vec<&EnrolledPool> = all_pools
            .iter()
            .filter(|p| PoolSurfaceKind::from_slug(&p.surface) == Some(surface))
            .collect();
        let effective_included = included_units.or_else(|| {
            pools
                .iter()
                .filter(|p| p.enabled)
                .filter_map(|p| p.included_units)
                .filter(|u| u.is_finite() && *u >= 1.0)
                .reduce(f64::max)
        });
        let envelope = self.resolve_surface_safety_envelope(surface, effective_included);

        let active_inflight = self.count_active_leases_for_surface(slug, now_unix_ms)?;
        let day_ts =
            self.query_launch_timestamps_since(slug, now_unix_ms.saturating_sub(86_400_000))?;
        let hour_cutoff = now_unix_ms.saturating_sub(3_600_000);
        let min_cutoff = now_unix_ms.saturating_sub(60_000);
        let used_last_day = day_ts.len() as u32;
        let used_last_hour = day_ts.iter().filter(|&&t| t > hour_cutoff).count() as u32;
        let used_last_minute = day_ts.iter().filter(|&&t| t > min_cutoff).count() as u32;
        let (next_velocity_slot_unix_ms, velocity_capped_window) =
            match compute_next_velocity_slot_ms(&day_ts, &envelope, now_unix_ms) {
                Some((slot_ms, window)) => (Some(slot_ms), Some(window.to_owned())),
                None => (None, None),
            };

        let last_launch_unix_ms = day_ts.last().copied().or_else(|| {
            self.db
                .query_row(
                    "SELECT MAX(launched_unix_ms) FROM surface_usage_events
                     WHERE surface=?1 AND outcome NOT GLOB 'telemetry_*'",
                    params![slug],
                    |r| Ok(r.get::<_, Option<i64>>(0)?.map(|v| v.max(0) as u64)),
                )
                .ok()
                .flatten()
        });

        let spacing_wait_ms = if envelope.min_launch_spacing_ms > 0 {
            match last_launch_unix_ms {
                Some(last_ms) => envelope
                    .min_launch_spacing_ms
                    .saturating_sub(now_unix_ms.saturating_sub(last_ms)),
                None => 0,
            }
        } else {
            0
        };

        let circuit_breaker = self.active_surface_circuit_breaker(slug, now_unix)?;
        let explicitly_disabled = self.is_surface_explicitly_disabled(slug)
            || (!pools.is_empty() && pools.iter().all(|p| !p.enabled));

        let pool_ids: BTreeSet<&QuotaPoolId> = pools
            .iter()
            .filter(|p| p.enabled)
            .map(|p| &p.pool_id)
            .collect();
        let mut windows_by_pool: BTreeMap<&QuotaPoolId, Vec<&QuotaWindow>> = BTreeMap::new();
        for w in all_windows {
            if pool_ids.contains(&w.pool_id) {
                windows_by_pool.entry(&w.pool_id).or_default().push(w);
            }
        }

        let worst_per_pool: Vec<&QuotaWindow> = windows_by_pool
            .values()
            .filter_map(|pool_wins| {
                pool_wins.iter().copied().min_by(|a, b| {
                    let a_routable = a.health.is_routable_at(now_unix);
                    let b_routable = b.health.is_routable_at(now_unix);
                    a_routable
                        .cmp(&b_routable)
                        .then_with(|| {
                            a.effective_headroom_at(now_unix)
                                .total_cmp(&b.effective_headroom_at(now_unix))
                        })
                        .then_with(|| {
                            active_limit_severity(&b.health, now_unix)
                                .cmp(&active_limit_severity(&a.health, now_unix))
                        })
                        .then_with(|| {
                            let a_h = matches!(a.health, PoolHealthState::Healthy);
                            let b_h = matches!(b.health, PoolHealthState::Healthy);
                            a_h.cmp(&b_h)
                        })
                })
            })
            .collect();

        let (mut health, mut headroom, remaining_units, total_units, mut reset_at_unix) =
            if let Some(best_win) = worst_per_pool.into_iter().max_by(|a, b| {
                let a_routable = a.health.is_routable_at(now_unix);
                let b_routable = b.health.is_routable_at(now_unix);
                a_routable
                    .cmp(&b_routable)
                    .then_with(|| {
                        let a_h = matches!(a.health, PoolHealthState::Healthy);
                        let b_h = matches!(b.health, PoolHealthState::Healthy);
                        a_h.cmp(&b_h)
                    })
                    .then_with(|| {
                        a.effective_headroom_at(now_unix)
                            .total_cmp(&b.effective_headroom_at(now_unix))
                    })
                    .then_with(|| a.updated_unix.cmp(&b.updated_unix))
            }) {
                let raw_hr = if best_win.headroom.is_finite() {
                    best_win.headroom.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (
                    best_win.health.clone(),
                    Some(raw_hr),
                    best_win.remaining_units,
                    best_win.total_units,
                    best_win.reset_at_unix,
                )
            } else {
                (PoolHealthState::Healthy, Some(1.0), None, None, None)
            };

        if let Some(ref cb) = circuit_breaker {
            health = PoolHealthState::CircuitOpen {
                tripped_unix: cb.tripped_unix,
                reset_at_unix: cb.reset_at_unix,
                trip_count: cb.trip_count,
                requires_manual_reset: cb.requires_manual_reset,
                reason: cb.reason.clone(),
            };
            headroom = Some(0.0);
            reset_at_unix = Some(cb.reset_at_unix);
        }

        Ok(SurfaceSafetySnapshot {
            surface,
            surface_slug: slug.to_owned(),
            envelope,
            active_inflight,
            used_last_minute,
            used_last_hour,
            used_last_day,
            last_launch_unix_ms,
            spacing_wait_ms,
            health,
            headroom,
            remaining_units,
            total_units,
            reset_at_unix,
            circuit_breaker,
            explicitly_disabled,
            next_velocity_slot_unix_ms,
            velocity_capped_window,
        })
    }

    fn lookup_probed_capability_for_pool(
        &self,
        model: &str,
        endpoint: Option<&str>,
    ) -> Option<ProbedCapability> {
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ProbedCapability> {
            let mode_s: String = row.get(2)?;
            let ctx: Option<i64> = row.get(3)?;
            let max_out: Option<i64> = row.get(4)?;
            let thinking: i64 = row.get(5)?;
            let vision: i64 = row.get(6)?;
            let llama: i64 = row.get(7)?;
            let probed: i64 = row.get(8)?;
            Ok(ProbedCapability {
                wire_profile_id: row.get(0)?,
                endpoint_sha256: row.get(1)?,
                model_id: model.to_owned(),
                structured_output_mode: StructuredOutputMode::from_db_str(&mode_s),
                context_window: ctx.map(|v| v.max(0) as u64),
                max_output_tokens: max_out.map(|v| v.max(0) as u64),
                supports_thinking: thinking != 0,
                supports_vision: vision != 0,
                is_llama_cpp: llama != 0,
                probed_unix: probed.max(0) as u64,
            })
        };

        if let Some(ep) = endpoint.map(str::trim).filter(|s| !s.is_empty()) {
            let hash_of = |s: &str| {
                let mut hasher = Sha256::new();
                hasher.update(s.as_bytes());
                hex::encode(hasher.finalize())
            };
            let ep_exact = hash_of(ep);
            let ep_trimmed = hash_of(ep.trim_end_matches('/'));
            return self
                .db
                .query_row(
                    "SELECT wire_profile_id, endpoint_sha256, structured_output_mode,
                            context_window, max_output_tokens, supports_thinking,
                            supports_vision, is_llama_cpp, probed_unix
                     FROM probed_capabilities
                     WHERE model_id=?1 AND (endpoint_sha256=?2 OR endpoint_sha256=?3)
                     ORDER BY probed_unix DESC LIMIT 1",
                    params![model, ep_exact, ep_trimmed],
                    map_row,
                )
                .optional()
                .ok()
                .flatten();
        }

        self.db
            .query_row(
                "SELECT wire_profile_id, endpoint_sha256, structured_output_mode,
                        context_window, max_output_tokens, supports_thinking,
                        supports_vision, is_llama_cpp, probed_unix
                 FROM probed_capabilities
                 WHERE model_id=?1
                 ORDER BY probed_unix DESC LIMIT 1",
                params![model],
                map_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    /// List safety snapshots for all surfaces referenced in `enrolled_pools`,
    /// `surface_circuit_breakers`, `surface_leases`, `surface_usage_events`, or `surface_preferences`.
    pub fn list_surface_safety(&self, now_unix_ms: u64) -> Result<Vec<SurfaceSafetySnapshot>, String> {
        const ALL_POOL_SURFACES: [PoolSurfaceKind; 14] = [
            PoolSurfaceKind::GeminiApiCredits,
            PoolSurfaceKind::ColabCu,
            PoolSurfaceKind::Antigravity,
            PoolSurfaceKind::GeminiCli,
            PoolSurfaceKind::GeminiWebTasks,
            PoolSurfaceKind::ChatgptCodexResponses,
            PoolSurfaceKind::CodexAcp,
            PoolSurfaceKind::AnthropicApiKey,
            PoolSurfaceKind::ClaudeSubscription,
            PoolSurfaceKind::OpenCode,
            PoolSurfaceKind::OpenRouterApi,
            PoolSurfaceKind::PlatformApi,
            PoolSurfaceKind::LocalLlm,
            PoolSurfaceKind::RemoteEndpoint,
        ];

        let all_pools = self.list_pools()?;
        let all_windows = self.list_quota_windows()?;
        let mut surfaces: BTreeSet<PoolSurfaceKind> = BTreeSet::new();

        for pool in &all_pools {
            if let Some(kind) = PoolSurfaceKind::from_slug(&pool.surface) {
                surfaces.insert(kind);
            }
        }
        for sql in [
            "SELECT DISTINCT surface FROM surface_circuit_breakers",
            "SELECT DISTINCT surface FROM surface_leases",
            "SELECT DISTINCT surface FROM surface_preferences",
        ] {
            let mut stmt = self
                .db
                .prepare(sql)
                .map_err(|e| format!("list_surface_safety prepare failed: {e}"))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| format!("list_surface_safety query failed: {e}"))?;
            for raw in rows.flatten() {
                if let Some(kind) = PoolSurfaceKind::from_slug(&raw) {
                    surfaces.insert(kind);
                }
            }
        }
        for kind in ALL_POOL_SURFACES {
            if surfaces.contains(&kind) {
                continue;
            }
            let has_events: bool = self
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM surface_usage_events WHERE surface=?1 LIMIT 1)",
                    params![kind.surface_slug()],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .map_err(|e| format!("list_surface_safety usage probe failed: {e}"))?;
            if has_events {
                surfaces.insert(kind);
            }
        }

        let mut out = Vec::with_capacity(surfaces.len());
        for kind in surfaces {
            out.push(self.surface_safety_snapshot_with_data(
                kind,
                None,
                now_unix_ms,
                &all_pools,
                &all_windows,
            )?);
        }
        Ok(out)
    }

    /// Rank eligible pools using the ToS-compliant Subscription Portfolio Value Optimizer &
    /// Elastic Multi-Surface Spread Router: enforces confidentiality and `StrictZeroRetention`
    /// (`ConsumerPlan` strictly excluded), circuit breakers, cooldowns, concurrency caps,
    /// rolling velocity budgets, and launch spacing, while honoring `RoutingStrategy` and
    /// `WorkloadKind`.
    pub fn rank_safe_surfaces(
        &self,
        req: &SafeSurfaceRequest,
        weights: UtilityWeights,
        now_unix_ms: u64,
    ) -> Result<Vec<SafeSurfaceSelection>, String> {
        let now_unix = now_unix_ms / 1000;
        let strategy = match req.routing_strategy {
            Some(s) => s,
            None => self.get_routing_strategy()?,
        };
        let is_confidential = req.is_confidential();
        let exclude_consumer = is_confidential || strategy == RoutingStrategy::StrictZeroRetention;
        let min_headroom = sanitize_min_headroom(req.min_headroom);
        let require_direct_wire =
            req.require_direct_wire || req.lane_kind == SurfaceLaneKind::BrainDirectWire;
        let browser_explicitly_requested = req.lane_kind == SurfaceLaneKind::WorkcellBrowser
            || req.allowed_surfaces.contains(&PoolSurfaceKind::GeminiWebTasks);

        let pools = self.list_pools()?;
        let windows = self.list_quota_windows()?;
        let mut windows_by_pool: BTreeMap<&QuotaPoolId, Vec<&QuotaWindow>> = BTreeMap::new();
        for w in &windows {
            windows_by_pool.entry(&w.pool_id).or_default().push(w);
        }

        let mut snapshot_cache: BTreeMap<PoolSurfaceKind, SurfaceSafetySnapshot> = BTreeMap::new();
        let mut ranked: Vec<SafeSurfaceSelection> = Vec::new();

        for pool in &pools {
            if !pool.enabled {
                continue;
            }
            let Some(surface) = PoolSurfaceKind::from_slug(&pool.surface) else {
                continue;
            };
            if require_direct_wire && pool.role != ConstitutionalRole::DirectWire {
                continue;
            }
            if !req.allowed_surfaces.is_empty() {
                if !req.allowed_surfaces.contains(&surface) {
                    continue;
                }
            } else {
                match req.lane_kind {
                    SurfaceLaneKind::BrainDirectWire => {
                        if pool.role != ConstitutionalRole::DirectWire {
                            continue;
                        }
                    }
                    SurfaceLaneKind::BrainAcp | SurfaceLaneKind::WorkcellAcp => {
                        if cli_acp_fallback_rank(surface).is_none() {
                            continue;
                        }
                    }
                    SurfaceLaneKind::WorkcellBrowser => {
                        if surface != PoolSurfaceKind::GeminiWebTasks {
                            continue;
                        }
                    }
                }
            }
            if req.excluded_surfaces.contains(&surface) {
                continue;
            }

            let Some(privacy_tier) = effective_privacy_tier(pool) else {
                continue;
            };
            if exclude_consumer && !privacy_tier.is_confidential_safe() {
                continue;
            }

            let snap = if let Some(cached) = snapshot_cache.get(&surface) {
                cached.clone()
            } else {
                let s = self.surface_safety_snapshot_with_data(
                    surface,
                    None,
                    now_unix_ms,
                    &pools,
                    &windows,
                )?;
                snapshot_cache.insert(surface, s.clone());
                s
            };

            if snap.explicitly_disabled || snap.circuit_breaker.is_some() {
                continue;
            }

            let pool_env = self.resolve_surface_safety_envelope(surface, pool.included_units);
            if snap.active_inflight >= pool_env.max_concurrent_inflight {
                continue;
            }
            if pool_env
                .max_requests_per_minute
                .is_some_and(|lim| snap.used_last_minute >= lim)
            {
                continue;
            }
            if pool_env
                .max_requests_per_hour
                .is_some_and(|lim| snap.used_last_hour >= lim)
            {
                continue;
            }
            if pool_env
                .max_requests_per_day
                .is_some_and(|lim| snap.used_last_day >= lim)
            {
                continue;
            }
            if snap.spacing_wait_ms > req.allow_wait_ms {
                continue;
            }

            let mut window = windows_by_pool
                .get(&pool.pool_id)
                .and_then(|list| {
                    list.iter()
                        .copied()
                        .min_by(|a, b| {
                            let a_routable = a.health.is_routable_at(now_unix);
                            let b_routable = b.health.is_routable_at(now_unix);
                            a_routable.cmp(&b_routable).then_with(|| {
                                a.effective_headroom_at(now_unix)
                                    .total_cmp(&b.effective_headroom_at(now_unix))
                            })
                        })
                        .cloned()
                })
                .unwrap_or_else(|| QuotaWindow {
                    pool_id: pool.pool_id.clone(),
                    window_name: surface.surface_slug().to_owned(),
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
                });

            if window.health.is_hard_breaker() || !window.health.is_routable_at(now_unix) {
                continue;
            }
            window.headroom = window.effective_headroom_at(now_unix);
            if window.headroom < min_headroom {
                continue;
            }

            let default_model = self
                .preferred_surface_model(surface.surface_slug())
                .or_else(|| {
                    pool.default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });

            let probed_cap: Option<ProbedCapability> = default_model
                .as_deref()
                .and_then(|model| self.lookup_probed_capability_for_pool(model, pool.endpoint.as_deref()));

            if req.min_context_tokens > 0 {
                if let Some(ctx) = probed_cap.as_ref().and_then(|c| c.context_window) {
                    if ctx < req.min_context_tokens {
                        continue;
                    }
                }
            }

            let mut base_utility = compute_pool_utility(&window, weights)
                * modality_affinity_multiplier(
                    Some(surface),
                    pool.role,
                    probed_cap.as_ref(),
                    &req.needs,
                    exclude_consumer,
                );
            if req.require_structured_schema
                && probed_cap
                    .as_ref()
                    .is_some_and(|c| c.structured_output_mode == StructuredOutputMode::JsonObjectOnly)
            {
                base_utility *= 0.85;
            }

            let load_ratio = f64::from(snap.active_inflight)
                / f64::from(pool_env.max_concurrent_inflight.max(1));
            let min_frac = pool_env
                .max_requests_per_minute
                .map(|l| f64::from(snap.used_last_minute) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let hr_frac = pool_env
                .max_requests_per_hour
                .map(|l| f64::from(snap.used_last_hour) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let day_frac = pool_env
                .max_requests_per_day
                .map(|l| f64::from(snap.used_last_day) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let velocity_pressure = min_frac.max(hr_frac).max(day_frac).clamp(0.0, 0.99);

            let tier_mult = compute_surface_tier_multiplier(
                strategy,
                req.bulk_concurrency,
                privacy_tier,
                surface,
                pool_env.volume_tier,
                req.workload_kind,
                browser_explicitly_requested,
                pool.monthly_list_usd,
                window.headroom,
                velocity_pressure,
            );

            let (inflight_mult, velocity_mult) = match privacy_tier {
                PrivacyTier::ConsumerPlan => (
                    1.0 / (1.0 + 3.0 * f64::from(snap.active_inflight)),
                    1.0 - 0.50 * velocity_pressure,
                ),
                PrivacyTier::PaidApiZeroRetention | PrivacyTier::SelfHostedPrivate => (
                    1.0 / (1.0 + 0.35 * load_ratio),
                    1.0 - 0.25 * velocity_pressure,
                ),
            };

            let spacing_mult = if snap.spacing_wait_ms > 0 {
                1.0 / (1.0 + (snap.spacing_wait_ms as f64) / 2000.0)
            } else {
                1.0
            };

            let prefer_mult = if req.prefer_surface == Some(surface) {
                1.15
            } else {
                1.0
            };

            let effective_score = base_utility
                * tier_mult
                * inflight_mult
                * velocity_mult
                * spacing_mult
                * prefer_mult;
            let effective_score = if effective_score.is_finite() {
                effective_score
            } else {
                0.0
            };

            let reason = format!(
                "strategy={} workload={} tier={} inflight={}/{} spacing={}ms headroom={:.2}",
                strategy.as_str(),
                req.workload_kind.as_str(),
                privacy_tier.as_str(),
                snap.active_inflight,
                pool_env.max_concurrent_inflight,
                snap.spacing_wait_ms,
                window.headroom
            );

            ranked.push(SafeSurfaceSelection {
                pool_id: pool.pool_id.clone(),
                surface,
                surface_slug: surface.surface_slug().to_owned(),
                privacy_tier,
                role: pool.role,
                default_model,
                endpoint: pool.endpoint.clone(),
                utility: base_utility,
                effective_score,
                spacing_wait_ms: snap.spacing_wait_ms,
                active_inflight: snap.active_inflight,
                max_concurrent_inflight: pool_env.max_concurrent_inflight,
                volume_tier: pool_env.volume_tier,
                reason,
            });
        }

        ranked.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| a.active_inflight.cmp(&b.active_inflight))
                .then_with(|| b.volume_tier.cmp(&a.volume_tier))
                .then_with(|| a.spacing_wait_ms.cmp(&b.spacing_wait_ms))
                .then_with(|| {
                    cli_acp_fallback_rank(a.surface)
                        .unwrap_or(u8::MAX)
                        .cmp(&cli_acp_fallback_rank(b.surface).unwrap_or(u8::MAX))
                })
                .then_with(|| a.pool_id.cmp(&b.pool_id))
        });

        Ok(ranked)
    }

    /// Plan a multi-surface workcell portfolio at the current timestamp using the
    /// Subscription Portfolio Value Optimizer & greedy distinct-vendor spread.
    pub fn plan_workcell_portfolio(
        &self,
        req: &WorkcellPortfolioRequest,
    ) -> Result<Vec<WorkcellPortfolioCandidate>, String> {
        self.plan_workcell_portfolio_at(req, UtilityWeights::default(), now_unix_ms())
    }

    /// Plan a multi-surface workcell portfolio at `now_unix_ms` using the Subscription
    /// Portfolio Value Optimizer, cross-surface vendor load damping, and greedy
    /// distinct-vendor spread (`spread_adjusted_score = effective_score / (1.0 + 0.25 * vendor_picks)`),
    /// respecting `max_concurrent_inflight` (`GeminiWebTasks` emitted at most once per concurrent
    /// plan and only when `req.browser_bridge_live && matches!(req.workload_kind, DeepWorkcell | ResearchSynthesis)`).
    pub fn plan_workcell_portfolio_at(
        &self,
        req: &WorkcellPortfolioRequest,
        weights: UtilityWeights,
        now_unix_ms: u64,
    ) -> Result<Vec<WorkcellPortfolioCandidate>, String> {
        let now_unix = now_unix_ms / 1000;
        let strategy = match req.routing_strategy {
            Some(s) => s,
            None => self.get_routing_strategy()?,
        };
        let is_confidential = req.is_confidential();
        let exclude_consumer = is_confidential || strategy == RoutingStrategy::StrictZeroRetention;
        let min_headroom = sanitize_min_headroom(req.min_headroom);

        let pools = self.list_pools()?;
        let windows = self.list_quota_windows()?;
        let mut windows_by_pool: BTreeMap<&QuotaPoolId, Vec<&QuotaWindow>> = BTreeMap::new();
        for w in &windows {
            windows_by_pool.entry(&w.pool_id).or_default().push(w);
        }

        let mut snapshot_cache: BTreeMap<PoolSurfaceKind, SurfaceSafetySnapshot> = BTreeMap::new();
        let mut vendor_surface_inflight: BTreeMap<(String, PoolSurfaceKind), u32> = BTreeMap::new();
        for pool in &pools {
            if !pool.enabled {
                continue;
            }
            let Some(surface) = PoolSurfaceKind::from_slug(&pool.surface) else {
                continue;
            };
            let snap = if let Some(cached) = snapshot_cache.get(&surface) {
                cached.clone()
            } else {
                let s = self.surface_safety_snapshot_with_data(
                    surface,
                    None,
                    now_unix_ms,
                    &pools,
                    &windows,
                )?;
                snapshot_cache.insert(surface, s.clone());
                s
            };
            let vkey = if pool.vendor.trim().is_empty() {
                surface.vendor_slug().to_owned()
            } else {
                pool.vendor.trim().to_ascii_lowercase()
            };
            vendor_surface_inflight
                .entry((vkey, surface))
                .or_insert(snap.active_inflight);
        }

        let mut vendor_inflight_totals: BTreeMap<String, u32> = BTreeMap::new();
        for ((vkey, _surface), inflight) in &vendor_surface_inflight {
            *vendor_inflight_totals.entry(vkey.clone()).or_insert(0) += *inflight;
        }

        struct RawPortfolioCandidate {
            pool_id: QuotaPoolId,
            vendor: String,
            surface: PoolSurfaceKind,
            privacy_tier: PrivacyTier,
            role: ConstitutionalRole,
            lane_kind: SurfaceLaneKind,
            default_model: Option<String>,
            endpoint: Option<String>,
            plan_slug: Option<String>,
            monthly_list_usd: Option<f64>,
            utility: f64,
            effective_score: f64,
            headroom: f64,
            active_inflight: u32,
            max_concurrent_inflight: u32,
            remaining_hourly_budget: Option<u32>,
            remaining_daily_budget: Option<u32>,
            spacing_wait_ms: u64,
            is_idle: bool,
            volume_tier: u8,
            surface_remaining_slots: u32,
        }

        let mut candidates: Vec<RawPortfolioCandidate> = Vec::new();

        for pool in &pools {
            if !pool.enabled {
                continue;
            }
            let Some(surface) = PoolSurfaceKind::from_slug(&pool.surface) else {
                continue;
            };
            if surface == PoolSurfaceKind::GeminiWebTasks
                && (!req.browser_bridge_live
                    || !matches!(
                        req.workload_kind,
                        WorkloadKind::DeepWorkcell | WorkloadKind::ResearchSynthesis
                    ))
            {
                continue;
            }
            if req.require_direct_wire && pool.role != ConstitutionalRole::DirectWire {
                continue;
            }
            if !req.include_direct_wire && pool.role == ConstitutionalRole::DirectWire {
                continue;
            }
            if !req.allowed_surfaces.is_empty() && !req.allowed_surfaces.contains(&surface) {
                continue;
            }
            if req.excluded_surfaces.contains(&surface) {
                continue;
            }

            let Some(privacy_tier) = effective_privacy_tier(pool) else {
                continue;
            };
            if exclude_consumer && !privacy_tier.is_confidential_safe() {
                continue;
            }

            let snap = if let Some(cached) = snapshot_cache.get(&surface) {
                cached.clone()
            } else {
                let s = self.surface_safety_snapshot_with_data(
                    surface,
                    None,
                    now_unix_ms,
                    &pools,
                    &windows,
                )?;
                snapshot_cache.insert(surface, s.clone());
                s
            };

            if snap.explicitly_disabled || snap.circuit_breaker.is_some() {
                continue;
            }

            let pool_env = self.resolve_surface_safety_envelope(surface, pool.included_units);
            if snap.active_inflight >= pool_env.max_concurrent_inflight {
                continue;
            }
            if pool_env
                .max_requests_per_minute
                .is_some_and(|lim| snap.used_last_minute >= lim)
            {
                continue;
            }
            if pool_env
                .max_requests_per_hour
                .is_some_and(|lim| snap.used_last_hour >= lim)
            {
                continue;
            }
            if pool_env
                .max_requests_per_day
                .is_some_and(|lim| snap.used_last_day >= lim)
            {
                continue;
            }
            if snap.spacing_wait_ms > req.allow_wait_ms {
                continue;
            }

            let remaining_hourly_budget = pool_env
                .max_requests_per_hour
                .map(|lim| lim.saturating_sub(snap.used_last_hour));
            let remaining_daily_budget = pool_env
                .max_requests_per_day
                .map(|lim| lim.saturating_sub(snap.used_last_day));

            let mut surface_remaining_slots = pool_env
                .max_concurrent_inflight
                .saturating_sub(snap.active_inflight);
            if let Some(rem_h) = remaining_hourly_budget {
                surface_remaining_slots = surface_remaining_slots.min(rem_h);
            }
            if let Some(rem_d) = remaining_daily_budget {
                surface_remaining_slots = surface_remaining_slots.min(rem_d);
            }
            if surface == PoolSurfaceKind::GeminiWebTasks {
                surface_remaining_slots = surface_remaining_slots.min(BROWSER_TOS_MAX_CONCURRENT);
            }
            if surface_remaining_slots == 0 {
                continue;
            }

            let mut window = windows_by_pool
                .get(&pool.pool_id)
                .and_then(|list| {
                    list.iter()
                        .copied()
                        .min_by(|a, b| {
                            let a_routable = a.health.is_routable_at(now_unix);
                            let b_routable = b.health.is_routable_at(now_unix);
                            a_routable.cmp(&b_routable).then_with(|| {
                                a.effective_headroom_at(now_unix)
                                    .total_cmp(&b.effective_headroom_at(now_unix))
                            })
                        })
                        .cloned()
                })
                .unwrap_or_else(|| QuotaWindow {
                    pool_id: pool.pool_id.clone(),
                    window_name: surface.surface_slug().to_owned(),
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
                });

            if window.health.is_hard_breaker() || !window.health.is_routable_at(now_unix) {
                continue;
            }
            window.headroom = window.effective_headroom_at(now_unix);
            if window.headroom < min_headroom {
                continue;
            }

            let default_model = self
                .preferred_surface_model(surface.surface_slug())
                .or_else(|| {
                    pool.default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });

            let probed_cap: Option<ProbedCapability> = default_model
                .as_deref()
                .and_then(|model| self.lookup_probed_capability_for_pool(model, pool.endpoint.as_deref()));

            if req.min_context_tokens > 0 {
                if let Some(ctx) = probed_cap.as_ref().and_then(|c| c.context_window) {
                    if ctx < req.min_context_tokens {
                        continue;
                    }
                }
            }

            let mut base_utility = compute_pool_utility(&window, weights)
                * modality_affinity_multiplier(
                    Some(surface),
                    pool.role,
                    probed_cap.as_ref(),
                    &req.needs,
                    exclude_consumer,
                );
            if req.require_structured_schema
                && probed_cap
                    .as_ref()
                    .is_some_and(|c| c.structured_output_mode == StructuredOutputMode::JsonObjectOnly)
            {
                base_utility *= 0.85;
            }

            let load_ratio = f64::from(snap.active_inflight)
                / f64::from(pool_env.max_concurrent_inflight.max(1));
            let min_frac = pool_env
                .max_requests_per_minute
                .map(|l| f64::from(snap.used_last_minute) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let hr_frac = pool_env
                .max_requests_per_hour
                .map(|l| f64::from(snap.used_last_hour) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let day_frac = pool_env
                .max_requests_per_day
                .map(|l| f64::from(snap.used_last_day) / f64::from(l.max(1)))
                .unwrap_or(0.0);
            let velocity_pressure = min_frac.max(hr_frac).max(day_frac).clamp(0.0, 0.99);

            let tier_mult = compute_surface_tier_multiplier(
                strategy,
                req.bulk_concurrency,
                privacy_tier,
                surface,
                pool_env.volume_tier,
                req.workload_kind,
                req.browser_bridge_live,
                pool.monthly_list_usd,
                window.headroom,
                velocity_pressure,
            );

            let (inflight_mult, velocity_mult) = match privacy_tier {
                PrivacyTier::ConsumerPlan => (
                    1.0 / (1.0 + 3.0 * f64::from(snap.active_inflight)),
                    1.0 - 0.50 * velocity_pressure,
                ),
                PrivacyTier::PaidApiZeroRetention | PrivacyTier::SelfHostedPrivate => (
                    1.0 / (1.0 + 0.35 * load_ratio),
                    1.0 - 0.25 * velocity_pressure,
                ),
            };

            let vendor = if pool.vendor.trim().is_empty() {
                surface.vendor_slug().to_owned()
            } else {
                pool.vendor.trim().to_ascii_lowercase()
            };
            let vendor_total_inflight = *vendor_inflight_totals.get(&vendor).unwrap_or(&0);
            let vendor_other_inflight = vendor_total_inflight.saturating_sub(snap.active_inflight);
            let vendor_load_mult = match privacy_tier {
                PrivacyTier::ConsumerPlan => {
                    1.0 / (1.0 + 0.30 * f64::from(vendor_other_inflight))
                }
                PrivacyTier::PaidApiZeroRetention => {
                    1.0 / (1.0 + 0.10 * f64::from(vendor_other_inflight))
                }
                PrivacyTier::SelfHostedPrivate => {
                    1.0 / (1.0 + 0.05 * f64::from(vendor_other_inflight))
                }
            };

            let spacing_mult = if snap.spacing_wait_ms > 0 {
                1.0 / (1.0 + (snap.spacing_wait_ms as f64) / 2000.0)
            } else {
                1.0
            };

            let prefer_mult = if req.prefer_surface == Some(surface) {
                1.15
            } else {
                1.0
            };

            let effective_score = base_utility
                * tier_mult
                * inflight_mult
                * velocity_mult
                * vendor_load_mult
                * spacing_mult
                * prefer_mult;
            let effective_score = if effective_score.is_finite() {
                effective_score
            } else {
                0.0
            };

            candidates.push(RawPortfolioCandidate {
                pool_id: pool.pool_id.clone(),
                vendor,
                surface,
                privacy_tier,
                role: pool.role,
                lane_kind: portfolio_lane_for_surface(surface, req.workload_kind),
                default_model,
                endpoint: pool.endpoint.clone(),
                plan_slug: pool.plan_slug.clone(),
                monthly_list_usd: pool.monthly_list_usd,
                utility: base_utility,
                effective_score,
                headroom: window.headroom.clamp(0.0, 1.0),
                active_inflight: snap.active_inflight,
                max_concurrent_inflight: pool_env.max_concurrent_inflight,
                remaining_hourly_budget,
                remaining_daily_budget,
                spacing_wait_ms: snap.spacing_wait_ms,
                is_idle: snap.active_inflight == 0,
                volume_tier: pool_env.volume_tier,
                surface_remaining_slots,
            });
        }

        let mut vendor_picks: BTreeMap<String, u32> = BTreeMap::new();
        let mut surface_picks: BTreeMap<PoolSurfaceKind, u32> = BTreeMap::new();
        let mut selected: Vec<WorkcellPortfolioCandidate> = Vec::with_capacity(candidates.len());

        while !candidates.is_empty() {
            if let Some(limit) = req.max_candidates {
                if selected.len() >= limit {
                    break;
                }
            }
            let best_idx = {
                let mut best: Option<(usize, f64, u32, u8, u64, u8, &QuotaPoolId)> = None;
                for (idx, c) in candidates.iter().enumerate() {
                    let already_surface = *surface_picks.get(&c.surface).unwrap_or(&0);
                    if already_surface >= c.surface_remaining_slots {
                        continue;
                    }
                    let v_picks = *vendor_picks.get(&c.vendor).unwrap_or(&0);
                    let spread_score = c.effective_score / (1.0 + 0.25 * f64::from(v_picks));
                    let tie_rank = cli_acp_fallback_rank(c.surface).unwrap_or(u8::MAX);
                    let is_better = match best {
                        None => true,
                        Some((
                            _,
                            b_score,
                            b_inflight,
                            b_vol,
                            b_spacing,
                            b_rank,
                            b_pool_id,
                        )) => {
                            spread_score
                                .total_cmp(&b_score)
                                .then_with(|| b_inflight.cmp(&c.active_inflight))
                                .then_with(|| c.volume_tier.cmp(&b_vol))
                                .then_with(|| b_spacing.cmp(&c.spacing_wait_ms))
                                .then_with(|| b_rank.cmp(&tie_rank))
                                .then_with(|| b_pool_id.cmp(&c.pool_id))
                                == std::cmp::Ordering::Greater
                        }
                    };
                    if is_better {
                        best = Some((
                            idx,
                            spread_score,
                            c.active_inflight,
                            c.volume_tier,
                            c.spacing_wait_ms,
                            tie_rank,
                            &c.pool_id,
                        ));
                    }
                }
                best.map(|b| b.0)
            };

            let Some(idx) = best_idx else {
                break;
            };
            let chosen = candidates.swap_remove(idx);
            let v_picks = *vendor_picks.get(&chosen.vendor).unwrap_or(&0);
            let spread_adjusted_score =
                chosen.effective_score / (1.0 + 0.25 * f64::from(v_picks));
            *vendor_picks.entry(chosen.vendor.clone()).or_insert(0) += 1;
            *surface_picks.entry(chosen.surface).or_insert(0) += 1;

            let reason = format!(
                "strategy={} workload={} tier={} vendor_rank={} inflight={}/{} spacing={}ms headroom={:.2}",
                strategy.as_str(),
                req.workload_kind.as_str(),
                chosen.privacy_tier.as_str(),
                v_picks,
                chosen.active_inflight,
                chosen.max_concurrent_inflight,
                chosen.spacing_wait_ms,
                chosen.headroom
            );

            selected.push(WorkcellPortfolioCandidate {
                pool_id: chosen.pool_id,
                vendor: chosen.vendor,
                surface: chosen.surface,
                surface_slug: chosen.surface.surface_slug().to_owned(),
                privacy_tier: chosen.privacy_tier,
                role: chosen.role,
                lane_kind: chosen.lane_kind,
                default_model: chosen.default_model,
                endpoint: chosen.endpoint,
                plan_slug: chosen.plan_slug,
                monthly_list_usd: chosen.monthly_list_usd,
                routing_strategy: strategy,
                workload_kind: req.workload_kind,
                utility: chosen.utility,
                effective_score: chosen.effective_score,
                spread_adjusted_score,
                vendor_slot_rank: v_picks,
                headroom: chosen.headroom,
                active_inflight: chosen.active_inflight,
                max_concurrent_inflight: chosen.max_concurrent_inflight,
                remaining_hourly_budget: chosen.remaining_hourly_budget,
                remaining_daily_budget: chosen.remaining_daily_budget,
                spacing_wait_ms: chosen.spacing_wait_ms,
                is_idle: chosen.is_idle,
                volume_tier: chosen.volume_tier,
                reason,
            });
        }

        Ok(selected)
    }

    /// Select the single highest-ranked safe surface at the current timestamp.
    pub fn select_next_safe_surface(
        &self,
        req: &SafeSurfaceRequest,
    ) -> Result<Option<SafeSurfaceSelection>, String> {
        Ok(self
            .rank_safe_surfaces(req, UtilityWeights::default(), now_unix_ms())?
            .into_iter()
            .next())
    }

    /// Rank safe surfaces and atomically acquire a cross-process lease on the highest-ranked
    /// available candidate, falling through cleanly if another process grabs a slot concurrently.
    pub fn select_and_acquire_next_safe_surface(
        &self,
        req: &SafeSurfaceRequest,
        owner_label: &str,
        ttl_secs: u64,
    ) -> Result<Option<(SafeSurfaceSelection, SurfaceLeaseGuard)>, String> {
        self.select_and_acquire_next_safe_surface_at(req, owner_label, ttl_secs, now_unix_ms())
    }

    fn select_and_acquire_next_safe_surface_at(
        &self,
        req: &SafeSurfaceRequest,
        owner_label: &str,
        ttl_secs: u64,
        now_unix_ms: u64,
    ) -> Result<Option<(SafeSurfaceSelection, SurfaceLeaseGuard)>, String> {
        let ranked = self.rank_safe_surfaces(req, UtilityWeights::default(), now_unix_ms)?;
        let mut attempted_surfaces: BTreeSet<PoolSurfaceKind> = BTreeSet::new();
        for selection in ranked {
            if !attempted_surfaces.insert(selection.surface) {
                continue;
            }
            match self.try_acquire_surface_lease_for_pool_at(
                selection.surface,
                req.lane_kind,
                owner_label,
                ttl_secs,
                Some(&selection.pool_id),
                now_unix_ms,
            ) {
                Ok(guard) => return Ok(Some((selection, guard))),
                Err(SurfaceLeaseDenied::RegistryError(err)) => return Err(err),
                Err(_) => continue,
            }
        }
        Ok(None)
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn redact_and_truncate(raw: &str, max_bytes: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    let redacted = crate::secret_hygiene::redact_text(trimmed, &live).text;
    truncate_utf8(&redacted, max_bytes)
}

fn portfolio_lane_for_surface(
    surface: PoolSurfaceKind,
    workload_kind: WorkloadKind,
) -> SurfaceLaneKind {
    match surface {
        PoolSurfaceKind::GeminiWebTasks => SurfaceLaneKind::WorkcellBrowser,
        k if k.constitutional_role() == ConstitutionalRole::DirectWire => {
            SurfaceLaneKind::BrainDirectWire
        }
        _ => match workload_kind {
            WorkloadKind::BrainTurn => SurfaceLaneKind::BrainAcp,
            WorkloadKind::DeepWorkcell | WorkloadKind::ResearchSynthesis => {
                SurfaceLaneKind::WorkcellAcp
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_surface_tier_multiplier(
    strategy: RoutingStrategy,
    bulk_concurrency: bool,
    privacy_tier: PrivacyTier,
    surface: PoolSurfaceKind,
    volume_tier: u8,
    workload_kind: WorkloadKind,
    browser_bridge_live: bool,
    monthly_list_usd: Option<f64>,
    headroom: f64,
    velocity_pressure: f64,
) -> f64 {
    let is_browser = surface == PoolSurfaceKind::GeminiWebTasks || volume_tier == 0;
    match strategy {
        RoutingStrategy::StrictZeroRetention => match privacy_tier {
            PrivacyTier::SelfHostedPrivate => {
                if bulk_concurrency {
                    1.55
                } else {
                    1.65
                }
            }
            PrivacyTier::PaidApiZeroRetention => {
                if bulk_concurrency {
                    1.35
                } else {
                    1.20
                }
            }
            PrivacyTier::ConsumerPlan => 0.0,
        },
        RoutingStrategy::BalancedElastic => match privacy_tier {
            PrivacyTier::SelfHostedPrivate => {
                if bulk_concurrency {
                    1.55
                } else {
                    1.35
                }
            }
            PrivacyTier::PaidApiZeroRetention => {
                if bulk_concurrency {
                    1.35
                } else {
                    1.20
                }
            }
            PrivacyTier::ConsumerPlan if is_browser => {
                if !bulk_concurrency
                    && browser_bridge_live
                    && matches!(
                        workload_kind,
                        WorkloadKind::DeepWorkcell | WorkloadKind::ResearchSynthesis
                    )
                {
                    1.00
                } else {
                    0.45
                }
            }
            PrivacyTier::ConsumerPlan => {
                if bulk_concurrency {
                    0.80
                } else {
                    1.00
                }
            }
        },
        RoutingStrategy::MaxSubscriptionValue => {
            if bulk_concurrency {
                match privacy_tier {
                    PrivacyTier::SelfHostedPrivate => 1.55,
                    PrivacyTier::PaidApiZeroRetention => 1.35,
                    PrivacyTier::ConsumerPlan if is_browser => 0.45,
                    PrivacyTier::ConsumerPlan => 0.80,
                }
            } else {
                match privacy_tier {
                    PrivacyTier::SelfHostedPrivate => 1.65,
                    PrivacyTier::PaidApiZeroRetention => 0.75,
                    PrivacyTier::ConsumerPlan => {
                        let cost_weight = monthly_list_usd
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .map(|usd| (usd / 250.0).clamp(0.0, 1.0))
                            .unwrap_or(0.0);
                        let clean_headroom = if headroom.is_finite() {
                            headroom.clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let clean_pressure = if velocity_pressure.is_finite() {
                            velocity_pressure.clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        let underutilized =
                            clean_headroom * (1.0 - clean_pressure).clamp(0.0, 1.0);
                        let sub_value_mult = 1.0 + 0.12 * cost_weight * underutilized;
                        if is_browser {
                            if browser_bridge_live {
                                match workload_kind {
                                    WorkloadKind::DeepWorkcell => {
                                        (1.30 * sub_value_mult).min(1.456)
                                    }
                                    WorkloadKind::ResearchSynthesis => {
                                        (1.404 * sub_value_mult).min(1.58)
                                    }
                                    WorkloadKind::BrainTurn => 0.45,
                                }
                            } else {
                                0.45
                            }
                        } else {
                            (1.30 * sub_value_mult).min(1.456)
                        }
                    }
                }
            }
        }
    }
}

fn default_lane_for_slug(canon_slug: &str) -> SurfaceLaneKind {
    match parse_surface_kind(canon_slug) {
        Some(PoolSurfaceKind::GeminiWebTasks) => SurfaceLaneKind::WorkcellBrowser,
        Some(k) if k.constitutional_role() == ConstitutionalRole::DirectWire => {
            SurfaceLaneKind::BrainDirectWire
        }
        _ => SurfaceLaneKind::WorkcellAcp,
    }
}

/// Compute the earliest unix-ms timestamp at which all currently saturated
/// sliding-window velocity caps (`minute`, `hour`, `day`) will simultaneously have
/// an open slot, along with the bottleneck window name.
///
/// Expects `day_ts` to be sorted ascending (as returned by `query_launch_timestamps_since`).
fn compute_next_velocity_slot_ms(
    day_ts: &[u64],
    envelope: &SurfaceSafetyEnvelope,
    now_unix_ms: u64,
) -> Option<(u64, &'static str)> {
    let day_cutoff = now_unix_ms.saturating_sub(86_400_000);
    let hour_cutoff = now_unix_ms.saturating_sub(3_600_000);
    let min_cutoff = now_unix_ms.saturating_sub(60_000);

    let day_slice = &day_ts[day_ts.partition_point(|&t| t <= day_cutoff)..];
    let hour_slice = &day_slice[day_slice.partition_point(|&t| t <= hour_cutoff)..];
    let min_slice = &hour_slice[hour_slice.partition_point(|&t| t <= min_cutoff)..];

    let mut best: Option<(u64, &'static str)> = None;
    for (window, window_ms, cap, ts) in [
        ("day", 86_400_000u64, envelope.max_requests_per_day, day_slice),
        ("hour", 3_600_000u64, envelope.max_requests_per_hour, hour_slice),
        ("minute", 60_000u64, envelope.max_requests_per_minute, min_slice),
    ] {
        let Some(limit) = cap.filter(|&l| l > 0) else {
            continue;
        };
        if ts.len() as u32 >= limit {
            let idx = ts.len().saturating_sub(limit as usize);
            let expires_ms = ts[idx]
                .min(now_unix_ms)
                .saturating_add(window_ms)
                .max(now_unix_ms.saturating_add(1));
            match best {
                None => best = Some((expires_ms, window)),
                Some((best_ms, _)) if expires_ms > best_ms => best = Some((expires_ms, window)),
                _ => {}
            }
        }
    }
    best
}

/// Detect hard billing / credit-balance exhaustion (HTTP 402 or vendor billing phrases)
/// that requires topping up funds rather than waiting for a short rolling quota reset.
pub fn is_billing_exhaustion_error(
    http_status: Option<u16>,
    error_summary: Option<&str>,
) -> bool {
    if http_status == Some(402) {
        return true;
    }
    let Some(raw) = error_summary else {
        return false;
    };
    let header = strip_partial_reasoning_excerpt(raw);
    if header.is_empty() {
        return false;
    }
    let low = header.to_ascii_lowercase();
    low.contains("insufficient credits")
        || low.contains("requires more credits")
        || (low.contains("can only afford")
            && (low.contains("token") || low.contains("credit") || low.contains("max_tokens")))
        || low.contains("credit balance is too low")
        || low.contains("credit_balance_too_low")
        || low.contains("billing hard limit")
        || low.contains("billing_hard_limit_reached")
        || low.contains("billing_error")
        || low.contains("spending limit")
        || low.contains("payment required")
        || low.contains("http 402")
        || low.contains("status 402")
}

fn has_prefixed_http_status_code(low: &str, code: &str) -> bool {
    let bytes = low.as_bytes();
    let code_bytes = code.as_bytes();
    let prefixes = [
        "http ",
        "http:",
        "http/1.0 ",
        "http/1.1 ",
        "http/2 ",
        "http/2.0 ",
        "http/3 ",
        "status ",
        "status:",
        "status=",
        "status_code:",
        "status_code=",
        "status_code ",
        "statuscode:",
        "statuscode=",
        "http_status:",
        "http_status=",
        "http_status ",
        "httpstatus:",
        "httpstatus=",
        "\"status\":",
        "\"status_code\":",
        "\"http_status\":",
        "\"code\":",
    ];
    for prefix in prefixes {
        let starts_alpha = prefix.as_bytes().first().is_some_and(u8::is_ascii_alphabetic);
        let mut start = 0usize;
        while let Some(rel) = low[start..].find(prefix) {
            let prefix_pos = start + rel;
            let boundary_ok = !starts_alpha
                || prefix_pos == 0
                || (!bytes[prefix_pos - 1].is_ascii_alphanumeric() && bytes[prefix_pos - 1] != b'_');
            if boundary_ok {
                let mut idx = prefix_pos + prefix.len();
                while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                    idx += 1;
                }
                if bytes[idx..].starts_with(code_bytes) {
                    let after = idx + code_bytes.len();
                    let next_is_digit = bytes.get(after).is_some_and(u8::is_ascii_digit);
                    if !next_is_digit {
                        return true;
                    }
                }
            }
            start = prefix_pos + prefix.len();
        }
    }
    false
}

fn has_http_status_code(low: &str, code: &str) -> bool {
    if has_prefixed_http_status_code(low, code) {
        return true;
    }
    let suffix_phrases: &[&str] = match code {
        "401" => &[
            "401 unauthorized",
            "401 unauthenticated",
            "401 client error",
            "401 authentication",
        ],
        "403" => &[
            "403 forbidden",
            "403 client error",
            "403 permission",
            "403 access denied",
        ],
        "429" => &[
            "429 too many",
            "429 client error",
            "429 rate",
            "429 quota",
            "429 resource_exhausted",
        ],
        "529" => &["529 overloaded", "529 service", "529 server"],
        _ => &[],
    };
    let bytes = low.as_bytes();
    for phrase in suffix_phrases {
        let mut start = 0usize;
        while let Some(rel) = low[start..].find(phrase) {
            let pos = start + rel;
            let prev_is_digit = pos > 0 && bytes[pos - 1].is_ascii_digit();
            if !prev_is_digit {
                return true;
            }
            start = pos + phrase.len();
        }
    }
    false
}

fn is_exhaustion_error_text(low: &str, http_status: Option<u16>) -> bool {
    if is_billing_exhaustion_error(http_status, Some(low)) {
        return true;
    }
    let is_rl_ctx = http_status == Some(429)
        || has_http_status_code(low, "429")
        || low.contains("rate")
        || low.contains("quota")
        || low.contains("resource_exhausted");

    low.contains("usagelimitexceeded")
        || low.contains("usagelimitreached")
        || low.contains("usage_limit_exceeded")
        || low.contains("usage_limit_reached")
        || low.contains("usage limit")
        || low.contains("usage_limit")
        || low.contains("insufficient_quota")
        || low.contains("insufficientquota")
        || low.contains("exceeded your current quota")
        || low.contains("free-models-per-day")
        || low.contains("daily free limit")
        || low.contains("compute_units_exhausted")
        || low.contains("daily quota")
        || low.contains("exhausted your daily")
        || low.contains("daily limit")
        || low.contains("quota exhausted")
        || low.contains("quota_exhausted")
        || low.contains("quotaexhausted")
        || low.contains("monthly limit")
        || (is_rl_ctx && crate::provider::HttpErrorDiagnostic::has_zero_limit_phrase(low))
}

fn is_rate_limit_error_text(low: &str, http_status: Option<u16>) -> bool {
    http_status == Some(429)
        || http_status == Some(529)
        || has_http_status_code(low, "429")
        || has_http_status_code(low, "529")
        || low.contains("ratelimitexceeded")
        || low.contains("rate_limit_exceeded")
        || low.contains("rate_limit_error")
        || low.contains("rate limit")
        || low.contains("rate-limit")
        || low.contains("ratelimit")
        || low.contains("too many requests")
        || low.contains("toomanyrequests")
        || low.contains("resource_exhausted")
        || low.contains("resourceexhausted")
        || low.contains("provider.quota")
        || low.contains("provider.free-limit")
        || low.contains("quota exceeded")
        || low.contains("quotaexceeded")
        || low.contains("quota retry loop")
        || low.contains("overloaded")
        || low.contains("high demand")
}

fn is_auth_error_text(low: &str, http_status: Option<u16>) -> bool {
    matches!(http_status, Some(401 | 403))
        || has_http_status_code(low, "401")
        || has_http_status_code(low, "403")
        || low.contains("authentication required")
        || low.contains("provider authentication required")
        || low.contains("unauthenticated")
        || low.contains("unauthorized")
        || low.contains("invalid api key")
        || low.contains("api key not valid")
        || low.contains("login required")
        || low.contains("sign-in required")
        || low.contains("not logged in")
        || low.contains("token expired")
        || (low.contains("-32000") && (low.contains("auth") || low.contains("api key")))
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

    #[test]
    fn failover_broker_persists_quota_exhaustion_and_filters_confidential_pools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now_ts = 1_750_000_000u64;
        let reset_ts = now_ts + 7_200;

        let enroll = |surface: PoolSurfaceKind,
                      account: &str,
                      plan_slug: Option<&str>,
                      default_model: &str|
         -> EnrolledPool {
            let pool = EnrolledPool {
                pool_id: QuotaPoolId::new(surface.vendor_slug(), surface.surface_slug(), account),
                vendor: surface.vendor_slug().to_owned(),
                surface: surface.surface_slug().to_owned(),
                role: surface.constitutional_role(),
                label: format!("{:?} ({account})", surface),
                account_hint: account.to_owned(),
                endpoint: None,
                default_model: Some(default_model.to_owned()),
                plan_slug: plan_slug.map(str::to_owned),
                monthly_list_usd: None,
                included_units: None,
                enabled: true,
                updated_unix: now_ts,
            };
            registry.upsert_pool(&pool).expect("upsert_pool");
            pool
        };

        // Failed DirectWire pool (ConsumerPlan).
        let failed_codex = enroll(
            PoolSurfaceKind::ChatgptCodexResponses,
            "codex-primary",
            Some("consumer_plan"),
            "gpt-5.4",
        );
        // Second ConsumerPlan DirectWire attempting to spoof a higher plan_slug:
        // monotonic `effective_privacy_tier` must keep it at ConsumerPlan.
        let spoofed_consumer = enroll(
            PoolSurfaceKind::ChatgptCodexResponses,
            "codex-backup",
            Some("self_hosted_private"),
            "gpt-5.4",
        );
        // PaidApiZeroRetention pool explicitly downgraded via plan_slug to consumer_plan:
        // monotonic `effective_privacy_tier` must exclude it when confidential_workspace=true.
        let downgraded_platform = enroll(
            PoolSurfaceKind::PlatformApi,
            "platform-downgraded",
            Some("consumer_plan"),
            "gpt-5.4",
        );
        // Healthy confidential-safe PaidApiZeroRetention pool.
        let openrouter = enroll(
            PoolSurfaceKind::OpenRouterApi,
            "or-main",
            Some("paid_api_zero_retention"),
            "openai/gpt-5.4",
        );
        // Healthy confidential-safe SelfHostedPrivate pool.
        let local_llm = enroll(
            PoolSurfaceKind::LocalLlm,
            "local-gpu",
            Some("self_hosted_private"),
            "qwen3-32b",
        );
        // DelegatedWorkcell pool must NEVER be selected for DirectWire failover.
        let workcell = enroll(
            PoolSurfaceKind::Antigravity,
            "agy-local",
            Some("consumer_plan"),
            "gemini-4-neon-high",
        );

        let broker = FabricFailoverBroker::new(&registry);

        // 1. Confidential workspace: only SelfHostedPrivate and PaidApiZeroRetention DirectWire pools.
        let confidential_ranked = broker
            .record_quota_exhausted_and_select_next(
                Some(&failed_codex.pool_id),
                Some(PoolSurfaceKind::ChatgptCodexResponses),
                Some(reset_ts),
                true,
                now_ts,
            )
            .expect("broker confidential failover");
        let conf_ids: Vec<&QuotaPoolId> = confidential_ranked.iter().map(|p| &p.pool_id).collect();
        assert_eq!(conf_ids.len(), 2);
        assert_eq!(conf_ids[0], &local_llm.pool_id);
        assert_eq!(conf_ids[1], &openrouter.pool_id);
        assert!(!conf_ids.contains(&&failed_codex.pool_id));
        assert!(!conf_ids.contains(&&spoofed_consumer.pool_id));
        assert!(!conf_ids.contains(&&downgraded_platform.pool_id));
        assert!(!conf_ids.contains(&&workcell.pool_id));

        // Verify Exhausted { reset_at_unix } + headroom == 0.0 persisted in fabric.sqlite.
        let persisted_windows = registry.list_quota_windows().expect("list windows");
        let failed_win = persisted_windows
            .iter()
            .find(|w| w.pool_id == failed_codex.pool_id)
            .expect("failed codex window persisted");
        assert_eq!(
            failed_win.health,
            PoolHealthState::Exhausted {
                reset_at_unix: reset_ts
            }
        );
        assert_eq!(failed_win.reset_at_unix, Some(reset_ts));
        assert!((failed_win.headroom - 0.0).abs() < f64::EPSILON);

        // 2. Non-confidential workspace: failed_codex stays excluded until reset_ts,
        // workcell stays excluded, and remaining healthy DirectWire pools are returned.
        let open_ranked = broker
            .record_quota_exhausted_and_select_next(
                Some(&local_llm.pool_id),
                Some(PoolSurfaceKind::LocalLlm),
                None,
                false,
                now_ts + 10,
            )
            .expect("broker non-confidential failover");
        let open_ids: Vec<&QuotaPoolId> = open_ranked.iter().map(|p| &p.pool_id).collect();
        assert!(!open_ids.contains(&&failed_codex.pool_id));
        assert!(!open_ids.contains(&&local_llm.pool_id));
        assert!(!open_ids.contains(&&workcell.pool_id));
        assert!(open_ids.contains(&&openrouter.pool_id));
        assert!(open_ids.contains(&&spoofed_consumer.pool_id));
        assert!(open_ids.contains(&&downgraded_platform.pool_id));

        // Verify default cooldown when resets_at_unix is None.
        let local_win = registry
            .list_quota_windows()
            .expect("list windows after 2nd failover")
            .into_iter()
            .find(|w| w.pool_id == local_llm.pool_id)
            .expect("local window persisted");
        assert_eq!(
            local_win.health,
            PoolHealthState::Exhausted {
                reset_at_unix: (now_ts + 10) + DEFAULT_QUOTA_EXHAUSTION_COOLDOWN_SECS,
            }
        );
        assert!((local_win.headroom - 0.0).abs() < f64::EPSILON);

        // 3. Once reset_ts has passed, failed_codex can re-enter non-confidential ranking.
        let post_reset = broker
            .record_quota_exhausted_and_select_next(
                Some(&openrouter.pool_id),
                Some(PoolSurfaceKind::OpenRouterApi),
                Some(reset_ts + 3_600),
                false,
                reset_ts + 1,
            )
            .expect("broker post-reset failover");
        let post_ids: Vec<&QuotaPoolId> = post_reset.iter().map(|p| &p.pool_id).collect();
        assert!(
            post_ids.contains(&&failed_codex.pool_id),
            "expired exhausted pool should become eligible after reset_at_unix"
        );
    }

    #[test]
    fn select_best_acp_fallback_surface_honors_confidential_tier_health_and_priority() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now_ts = now_unix_secs();

        let make_pool = |kind: PoolSurfaceKind, acct: &str, model: &str, enabled: bool| {
            EnrolledPool {
                pool_id: QuotaPoolId::new(kind.vendor_slug(), kind.surface_slug(), acct),
                vendor: kind.vendor_slug().to_owned(),
                surface: kind.surface_slug().to_owned(),
                role: kind.constitutional_role(),
                label: kind.surface_slug().to_owned(),
                account_hint: acct.to_owned(),
                endpoint: None,
                default_model: Some(model.to_owned()),
                plan_slug: Some(kind.privacy_tier().as_str().to_owned()),
                monthly_list_usd: None,
                included_units: None,
                enabled,
                updated_unix: now_ts,
            }
        };

        let web_pool = make_pool(PoolSurfaceKind::GeminiWebTasks, "web", "gemini-3.1-pro", true);
        let local_pool = make_pool(PoolSurfaceKind::LocalLlm, "local", "qwen3-32b", true);
        let opencode_pool = make_pool(PoolSurfaceKind::OpenCode, "oc", "opencode-default", true);
        let agy_pool = make_pool(PoolSurfaceKind::Antigravity, "agy", "gemini-4-neon", true);
        let gemini_cli_pool = make_pool(PoolSurfaceKind::GeminiCli, "gcli", "gemini-2.5-pro", true);
        let disabled_codex = make_pool(PoolSurfaceKind::CodexAcp, "codex", "gpt-5.4", false);

        let all_pools = vec![
            web_pool.clone(),
            local_pool.clone(),
            gemini_cli_pool.clone(),
            agy_pool.clone(),
            opencode_pool.clone(),
            disabled_codex.clone(),
        ];

        // Confidential workspaces must NEVER select ConsumerPlan CLI ACP surfaces.
        assert_eq!(select_best_acp_fallback_surface(&all_pools, true), None);

        // Non-confidential selects OpenCode first among equally healthy enabled CLI ACP pools.
        assert_eq!(
            select_best_acp_fallback_surface(&all_pools, false),
            Some((PoolSurfaceKind::OpenCode, Some("opencode-default".to_owned())))
        );

        // Browser and DirectWire pools are never selected as CLI StdioAcp fallbacks.
        assert_eq!(
            select_best_acp_fallback_surface(&[web_pool, local_pool, disabled_codex], false),
            None
        );

        // Registry-backed selection respects quota window health and surface preferences.
        for p in [&opencode_pool, &agy_pool, &gemini_cli_pool] {
            registry.upsert_pool(p).expect("upsert_pool");
        }
        assert_eq!(registry.select_best_acp_fallback_surface(true), None);
        assert_eq!(
            registry.select_best_acp_fallback_surface(false),
            Some((PoolSurfaceKind::OpenCode, Some("opencode-default".to_owned())))
        );

        // Rate-limit OpenCode -> falls over to healthy Antigravity.
        registry
            .upsert_quota_window(&QuotaWindow {
                pool_id: opencode_pool.pool_id.clone(),
                window_name: "opencode".to_owned(),
                headroom: 0.0,
                remaining_units: Some(0.0),
                total_units: None,
                reset_at_unix: Some(now_ts + 600),
                server_clock_skew_secs: 0,
                health: PoolHealthState::RateLimited {
                    retry_after_unix: now_ts + 600,
                },
                queue_depth: 0,
                ewma_latency_ms: 1500.0,
                marginal_usd: 0.0,
                updated_unix: now_ts,
            })
            .expect("rate limit opencode");
        assert_eq!(
            registry.select_best_acp_fallback_surface(false),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );

        // Explicitly disable Antigravity -> falls over to GeminiCli with preferred model override.
        registry
            .set_surface_enabled("antigravity", false)
            .expect("disable antigravity");
        registry
            .set_surface_default_model("gemini_cli", Some("gemini-3.1-pro"))
            .expect("set preferred model");
        assert_eq!(
            registry.select_best_acp_fallback_surface(false),
            Some((PoolSurfaceKind::GeminiCli, Some("gemini-3.1-pro".to_owned())))
        );

        // StrictZeroRetention excludes ConsumerPlan CLI ACP surfaces even when confidential_workspace == false.
        registry
            .set_routing_strategy(RoutingStrategy::StrictZeroRetention)
            .expect("set strict zero retention");
        assert_eq!(registry.select_best_acp_fallback_surface(false), None);
        registry
            .clear_routing_strategy()
            .expect("clear routing strategy");
        assert_eq!(
            registry.select_best_acp_fallback_surface(false),
            Some((PoolSurfaceKind::GeminiCli, Some("gemini-3.1-pro".to_owned())))
        );
    }

    struct ScopedEnv {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl ScopedEnv {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }

        fn unset(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn make_test_pool(
        kind: PoolSurfaceKind,
        acct: &str,
        endpoint: Option<&str>,
        model: &str,
        plan_slug: Option<&str>,
        included_units: Option<f64>,
        now_ts: u64,
    ) -> EnrolledPool {
        EnrolledPool {
            pool_id: QuotaPoolId::new(kind.vendor_slug(), kind.surface_slug(), acct),
            vendor: kind.vendor_slug().to_owned(),
            surface: kind.surface_slug().to_owned(),
            role: kind.constitutional_role(),
            label: format!("{} ({acct})", kind.surface_slug()),
            account_hint: acct.to_owned(),
            endpoint: endpoint.map(str::to_owned),
            default_model: Some(model.to_owned()),
            plan_slug: plan_slug
                .map(str::to_owned)
                .or_else(|| Some(kind.privacy_tier().as_str().to_owned())),
            monthly_list_usd: None,
            included_units,
            enabled: true,
            updated_unix: now_ts,
        }
    }

    #[test]
    fn safety_envelope_enforces_tos_floors_and_parse_surface_kind_mappings() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c1 = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _c2 = ScopedEnv::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _c3 = ScopedEnv::unset("AI_PERSONAS_BROWSER_DAILY_CAP");
        let _c4 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_GEMINI_WEB_TASKS");
        let _c5 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY");

        let browser = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::GeminiWebTasks, Some(10.0));
        assert_eq!(browser.max_concurrent_inflight, 1);
        assert_eq!(browser.hard_max_concurrent_inflight, 1);
        assert_eq!(browser.min_launch_spacing_ms, 60_000);
        assert_eq!(browser.max_requests_per_minute, Some(1));
        assert_eq!(browser.max_requests_per_hour, Some(6));
        assert_eq!(browser.max_requests_per_day, Some(20));
        assert_eq!(browser.abuse_breaker_base_secs, 21_600);
        assert_eq!(browser.abuse_breaker_max_secs, 86_400);
        assert_eq!(browser.volume_tier, 0);

        // Even aggressive env overrides cannot weaken immutable GeminiWebTasks ToS bounds (45s / 15/h / 75/d / 1 conc / 1 RPM).
        {
            let _e1 = ScopedEnv::set("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_GEMINI_WEB_TASKS", "99");
            let _e2 = ScopedEnv::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "5");
            let _e3 = ScopedEnv::set("AI_PERSONAS_BROWSER_HOURLY_CAP", "99");
            let _e4 = ScopedEnv::set("AI_PERSONAS_BROWSER_DAILY_CAP", "500");
            let clamped = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::GeminiWebTasks, None);
            assert_eq!(clamped.max_concurrent_inflight, BROWSER_TOS_MAX_CONCURRENT);
            assert_eq!(clamped.hard_max_concurrent_inflight, BROWSER_TOS_MAX_CONCURRENT);
            assert_eq!(clamped.min_launch_spacing_ms, BROWSER_TOS_MIN_LAUNCH_SPACING_MS);
            assert_eq!(clamped.max_requests_per_minute, Some(BROWSER_TOS_MAX_PER_MINUTE));
            assert_eq!(clamped.max_requests_per_hour, Some(BROWSER_TOS_MAX_HOURLY_CAP));
            assert_eq!(clamped.max_requests_per_day, Some(BROWSER_TOS_MAX_DAILY_CAP));
            assert!(clamped.abuse_breaker_base_secs >= BROWSER_TOS_BREAKER_BASE_SECS);
            assert!(clamped.abuse_breaker_max_secs >= BROWSER_TOS_BREAKER_MAX_SECS);
        }

        // Test-only cooldown bypass works strictly when set to 0 under #[cfg(test)].
        {
            let _e0 = ScopedEnv::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");
            let test_zero = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::GeminiWebTasks, None);
            assert_eq!(test_zero.min_launch_spacing_ms, 0);
            assert_eq!(test_zero.max_concurrent_inflight, 1);
        }

        // Consumer CLI ACP defaults & env clamping.
        let agy = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::Antigravity, Some(50.0));
        assert_eq!(agy.max_concurrent_inflight, 2);
        assert_eq!(agy.min_launch_spacing_ms, 3_000);
        assert_eq!(agy.max_requests_per_minute, Some(6));
        assert_eq!(agy.max_requests_per_hour, Some(60));
        assert_eq!(agy.max_requests_per_day, Some(300));
        {
            let _e_hi = ScopedEnv::set("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY", "99");
            let hi = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::Antigravity, None);
            assert_eq!(hi.max_concurrent_inflight, hi.hard_max_concurrent_inflight);
        }
        {
            let _e_lo = ScopedEnv::set("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY", "0");
            let lo = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::Antigravity, None);
            assert_eq!(lo.max_concurrent_inflight, 1);
        }

        // ChatGPT OAuth, Paid APIs, and Self-Hosted hardware slots.
        let chatgpt = SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::ChatgptCodexResponses);
        assert_eq!(chatgpt.max_concurrent_inflight, 2);
        assert_eq!(chatgpt.min_launch_spacing_ms, 2_000);
        assert_eq!(chatgpt.max_requests_per_minute, Some(8));
        assert_eq!(chatgpt.max_requests_per_hour, Some(90));
        assert_eq!(chatgpt.max_requests_per_day, Some(450));

        let paid = SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::AnthropicApiKey);
        assert!((4..=6).contains(&paid.max_concurrent_inflight));
        assert_eq!(paid.volume_tier, 2);

        let local = SurfaceSafetyEnvelope::resolve(PoolSurfaceKind::LocalLlm, Some(12.0));
        assert_eq!(local.max_concurrent_inflight, 12);
        assert_eq!(local.volume_tier, 3);

        // Verify all required parse_surface_kind mappings.
        let cases = [
            ("opencode", PoolSurfaceKind::OpenCode),
            ("antigravity", PoolSurfaceKind::Antigravity),
            ("gemini_cli", PoolSurfaceKind::GeminiCli),
            ("claude", PoolSurfaceKind::ClaudeSubscription),
            ("claude_subscription", PoolSurfaceKind::ClaudeSubscription),
            ("codex", PoolSurfaceKind::CodexAcp),
            ("codex_acp", PoolSurfaceKind::CodexAcp),
            ("gemini_web_tasks", PoolSurfaceKind::GeminiWebTasks),
            ("gemini_web_chat", PoolSurfaceKind::GeminiWebTasks),
            ("gemini_web_notebook", PoolSurfaceKind::GeminiWebTasks),
            ("gemini_web_agent", PoolSurfaceKind::GeminiWebTasks),
            ("chatgpt_codex_responses", PoolSurfaceKind::ChatgptCodexResponses),
            ("colab_cu", PoolSurfaceKind::ColabCu),
            ("local", PoolSurfaceKind::LocalLlm),
            ("remote", PoolSurfaceKind::RemoteEndpoint),
            ("openrouter_api", PoolSurfaceKind::OpenRouterApi),
            ("platform_api", PoolSurfaceKind::PlatformApi),
            ("anthropic_api_key", PoolSurfaceKind::AnthropicApiKey),
            ("gemini_api_credits", PoolSurfaceKind::GeminiApiCredits),
        ];
        for (slug, expected) in cases {
            assert_eq!(parse_surface_kind(slug), Some(expected), "slug={slug}");
        }
    }

    #[test]
    fn persistent_rpm_rph_rpd_leases_and_browser_budget_survive_reopen() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _c_hr = ScopedEnv::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _c_day = ScopedEnv::unset("AI_PERSONAS_BROWSER_DAILY_CAP");
        let _c_preset = ScopedEnv::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");
        let _c2 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY");

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let t0_ms = 1_780_000_000_000u64;

        {
            let reg = FabricRegistry::open(&db_path).expect("open 1");
            // Acquire 1st Antigravity lease.
            let g1 = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::Antigravity,
                    SurfaceLaneKind::WorkcellAcp,
                    "job-1",
                    60,
                    t0_ms,
                )
                .expect("acquire 1");
            // Immediate 2nd launch hits 3s launch spacing.
            let spacing_err = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::Antigravity,
                    SurfaceLaneKind::WorkcellAcp,
                    "job-2",
                    60,
                    t0_ms + 500,
                )
                .expect_err("expected launch spacing denial");
            assert_eq!(
                spacing_err,
                SurfaceLeaseDenied::LaunchSpacingWait {
                    surface: PoolSurfaceKind::Antigravity,
                    wait_ms: 2_500,
                }
            );

            // At +3s, 2nd concurrent lease succeeds (max_conc = 2).
            let g2 = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::Antigravity,
                    SurfaceLaneKind::WorkcellAcp,
                    "job-2",
                    60,
                    t0_ms + 3_000,
                )
                .expect("acquire 2");

            // At +6s while both leases are held, 3rd fails with ConcurrencyFull(2/2).
            let full_err = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::Antigravity,
                    SurfaceLaneKind::WorkcellAcp,
                    "job-3",
                    60,
                    t0_ms + 6_000,
                )
                .expect_err("expected concurrency full");
            assert_eq!(
                full_err,
                SurfaceLeaseDenied::ConcurrencyFull {
                    surface: PoolSurfaceKind::Antigravity,
                    active: 2,
                    max: 2,
                }
            );

            g1.complete("ok", Some(200), Some("done-1"));
            drop(g2); // Drop releases lease best-effort.

            // Consume remaining 4 launches in the same minute (total 6/6 RPM).
            for i in 2..6u64 {
                let g = reg
                    .try_acquire_surface_lease_at(
                        PoolSurfaceKind::Antigravity,
                        SurfaceLaneKind::WorkcellAcp,
                        &format!("job-{}", i + 1),
                        60,
                        t0_ms + i * 3_500,
                    )
                    .expect("acquire rpm slot");
                g.complete("ok", Some(200), None);
            }
        }

        // Reopen fresh registry connection: RPM=6/6 must persist across process restarts!
        {
            let reg = FabricRegistry::open(&db_path).expect("open 2");
            let rpm_err = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::Antigravity,
                    SurfaceLaneKind::WorkcellAcp,
                    "job-7",
                    60,
                    t0_ms + 25_000,
                )
                .expect_err("expected minute velocity budget exhausted after reopen");
            match rpm_err {
                SurfaceLeaseDenied::VelocityBudgetExhausted {
                    surface,
                    window,
                    used,
                    limit,
                    retry_after_ms,
                } => {
                    assert_eq!(surface, PoolSurfaceKind::Antigravity);
                    assert_eq!(window, "minute");
                    assert_eq!(used, 6);
                    assert_eq!(limit, 6);
                    assert_eq!(retry_after_ms, 35_000);
                }
                other => panic!("unexpected denial: {other:?}"),
            }

            // Browser RPH (6/h), RPD (20/d), and pacing floor (60s) persist across reopen.
            let b0 = 1_780_100_000u64;
            for i in 0..6u64 {
                reg.record_browser_dispatch(&format!("task-h-{i}"), b0 + i * 120)
                    .expect("record browser dispatch");
            }
            let pacing_until = reg
                .record_browser_pacing(15, b0 + 700)
                .expect("record browser pacing");
            assert_eq!(pacing_until, b0 + 760, "60s ToS pacing floor enforced");
        }

        // Reopen again and inspect BrowserBudgetSnapshot & RPD enforcement.
        {
            let reg = FabricRegistry::open(&db_path).expect("open 3");
            let b0 = 1_780_100_000u64;
            let snap = reg
                .browser_budget_snapshot(b0 + 710)
                .expect("browser snapshot");
            assert_eq!(snap.hourly_used, 6);
            assert_eq!(snap.hourly_cap, 6);
            assert_eq!(snap.daily_used, 6);
            assert_eq!(snap.daily_cap, 20);
            assert_eq!(snap.next_budget_slot_unix, Some(b0 + 3_600));
            assert_eq!(snap.next_allowed_unix, Some(b0 + 3_600));

            // Add 14 more dispatches spread across later hours -> total 20/20 RPD!
            for i in 0..14u64 {
                let ts = b0 + 4_000 + (i / 5) * 4_000 + (i % 5) * 120;
                reg.record_browser_dispatch(&format!("task-d-{i}"), ts)
                    .expect("record daily dispatch");
            }
            let check_ts = b0 + 20_000;
            let snap_daily = reg
                .browser_budget_snapshot(check_ts)
                .expect("daily snapshot");
            assert_eq!(snap_daily.hourly_used, 0);
            assert_eq!(snap_daily.daily_used, 20);
            assert_eq!(snap_daily.daily_cap, 20);
            assert_eq!(snap_daily.next_budget_slot_unix, Some(b0 + 86_400));

            let day_err = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::GeminiWebTasks,
                    SurfaceLaneKind::WorkcellBrowser,
                    "task-21",
                    60,
                    check_ts * 1000,
                )
                .expect_err("expected day budget exhausted");
            assert!(matches!(
                day_err,
                SurfaceLeaseDenied::VelocityBudgetExhausted {
                    surface: PoolSurfaceKind::GeminiWebTasks,
                    window: "day",
                    used: 20,
                    limit: 20,
                    ..
                }
            ));
        }
    }

    #[test]
    fn abuse_breaker_escalates_6h_12h_24h_requires_manual_reset_and_clears_limits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let t0 = 1_780_000_000u64;

        // 1st trip: 6h (21_600s), requires_manual_reset = true.
        let cb1 = reg
            .record_surface_abuse_breaker_at(
                "gemini_web_chat",
                None,
                "Google /sorry unusual traffic detected",
                t0,
            )
            .expect("trip 1");
        assert_eq!(cb1.surface, "gemini_web_tasks");
        assert_eq!(cb1.trip_count, 1);
        assert_eq!(cb1.reset_at_unix, t0 + 21_600);
        assert!(cb1.requires_manual_reset);

        // Even well after 6h, manual-reset breaker remains active and blocks leases & routing.
        let still_active = reg
            .active_surface_circuit_breaker("gemini_web_tasks", t0 + 200_000)
            .expect("check active");
        assert!(still_active.is_some());

        let windows = reg.list_quota_windows().expect("list windows");
        let win = windows
            .iter()
            .find(|w| w.pool_id.surface() == "gemini_web_tasks")
            .expect("browser window");
        assert!(win.health.is_hard_breaker());
        assert!(!win.health.is_routable_at(t0 + 200_000));

        let lease_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "blocked-job",
                60,
                (t0 + 200_000) * 1000,
            )
            .expect_err("manual breaker must deny lease");
        assert!(matches!(
            lease_err,
            SurfaceLeaseDenied::CircuitOpen {
                surface: PoolSurfaceKind::GeminiWebTasks,
                requires_manual_reset: true,
                ..
            }
        ));

        // Explicit manual reset clears breaker AND records cleared_unix in browser snapshot.
        let cleared = reg
            .clear_surface_circuit_breaker("gemini_web_notebook")
            .expect("clear breaker");
        assert!(cleared);
        assert!(reg
            .active_surface_circuit_breaker("gemini_web_tasks", t0 + 200_000)
            .expect("after clear")
            .is_none());
        let bsnap = reg
            .browser_budget_snapshot(t0 + 200_000)
            .expect("browser snap after clear");
        assert_eq!(bsnap.breaker_until_unix, None);
        assert!(bsnap.breaker_cleared_at_unix.is_some());

        // 2nd trip within 7 days escalates to 12h (43_200s).
        let cb2 = reg
            .record_surface_abuse_breaker_at("gemini_web_tasks", None, "reCAPTCHA challenge", t0 + 86_400)
            .expect("trip 2");
        assert_eq!(cb2.trip_count, 2);
        assert_eq!(cb2.reset_at_unix, t0 + 86_400 + 43_200);

        // 3rd trip within 7 days escalates to 24h (86_400s).
        let cb3 = reg
            .record_surface_abuse_breaker_at(
                "gemini_web_tasks",
                None,
                "verify your identity",
                t0 + 2 * 86_400,
            )
            .expect("trip 3");
        assert_eq!(cb3.trip_count, 3);
        assert_eq!(cb3.reset_at_unix, t0 + 2 * 86_400 + 86_400);

        // 4th trip within 7 days caps at 24h.
        let cb4 = reg
            .record_surface_abuse_breaker_at(
                "gemini_web_tasks",
                None,
                "automated queries detected",
                t0 + 3 * 86_400,
            )
            .expect("trip 4");
        assert_eq!(cb4.trip_count, 4);
        assert_eq!(cb4.reset_at_unix, t0 + 3 * 86_400 + 86_400);

        // Clear also resets RateLimited/Cooldown/Exhausted windows on explicit user reset.
        reg.record_surface_rate_limit_at("antigravity", None, Some(600), "HTTP 429", t0)
            .expect("rate limit agy");
        assert!(reg
            .clear_surface_circuit_breaker("antigravity")
            .expect("clear rate limit"));
        let agy_win = reg
            .list_quota_windows()
            .expect("list windows")
            .into_iter()
            .find(|w| w.pool_id.surface() == "antigravity")
            .expect("agy window");
        assert_eq!(agy_win.health, PoolHealthState::Healthy);

        // Trip > 7 days later resets escalation back to 6h (trip_count = 1).
        let cb_reset = reg
            .record_surface_abuse_breaker_at(
                "gemini_web_tasks",
                None,
                "captcha again",
                t0 + 12 * 86_400,
            )
            .expect("trip after 7d");
        assert_eq!(cb_reset.trip_count, 1);
        assert_eq!(cb_reset.reset_at_unix, t0 + 12 * 86_400 + 21_600);
    }

    #[test]
    fn abuse_classifier_matches_signals_and_ignores_partial_reasoning_excerpt() {
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Google returned unusual traffic from your computer"),
            Some("unusual_traffic")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Please solve the reCAPTCHA to continue"),
            Some("recaptcha")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Redirected to https://www.google.com/sorry/index"),
            Some("google_sorry_challenge")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Please verify your identity before continuing"),
            Some("verify_identity")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Your account has been suspended"),
            Some("account_restricted")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Violation of Terms of Service"),
            Some("terms_of_service")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Automated queries blocked"),
            Some("automated_queries")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Bot detected by anti-bot firewall"),
            Some("bot_detected")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(None, "Policy violation detected"),
            Some("policy_violation")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(Some(403), "Forbidden: user banned"),
            Some("http_403_account_restriction")
        );
        assert_eq!(
            detect_abuse_or_tos_signal(Some(403), "Forbidden: invalid API key"),
            None
        );
        // Appended LLM reasoning excerpts must NEVER trigger abuse breakers.
        assert_eq!(
            detect_abuse_or_tos_signal(
                Some(500),
                "ACP transport timeout\n\nPartial reasoning excerpt:\nThe page mentions reCAPTCHA, /sorry, and unusual traffic."
            ),
            None
        );
    }

    #[test]
    fn discovery_preserves_active_breakers_and_limits_and_corrupt_health_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let t0 = 1_780_000_000u64;

        // Enroll ColabCu and trip CircuitOpen.
        let colab_id =
            sync_colab_cu_to_fabric_registry_in(&reg, "dev@example.com", 50.0, Some(2.0), true, t0)
                .expect("initial colab sync");
        reg.record_surface_abuse_breaker_at(
            "colab_cu",
            Some(&colab_id),
            "account suspended",
            t0 + 10,
        )
        .expect("trip colab breaker");

        // Passive Colab re-sync reporting healthy balance must NOT wipe CircuitOpen.
        sync_colab_cu_to_fabric_registry_in(
            &reg,
            "dev@example.com",
            99.0,
            Some(1.0),
            true,
            t0 + 100,
        )
        .expect("passive colab resync");
        let colab_win = reg
            .list_quota_windows()
            .expect("list windows")
            .into_iter()
            .find(|w| w.pool_id == colab_id)
            .expect("colab window");
        assert!(colab_win.health.is_hard_breaker());

        // Enroll Antigravity with active RateLimited and re-run enroll_discovered_pool with measured telemetry.
        let mut warnings = Vec::new();
        let agy_sub = enroll_discovered_pool(
            &reg,
            PoolSurfaceKind::Antigravity,
            "local_agy",
            "antigravity",
            "Antigravity".to_owned(),
            "acp:antigravity".to_owned(),
            None,
            Some("gemini-4-neon-high".to_owned()),
            vec!["gemini-4-neon-high".to_owned()],
            None,
            Some(0.8),
            None,
            false,
            PoolHealthState::Healthy,
            t0,
            &mut warnings,
        );
        let rl_until = reg
            .record_surface_rate_limit_at(
                "antigravity",
                Some(&agy_sub.pool_id),
                Some(600),
                "HTTP 429",
                t0 + 20,
            )
            .expect("rate limit agy");

        let agy_sub_after = enroll_discovered_pool(
            &reg,
            PoolSurfaceKind::Antigravity,
            "local_agy",
            "antigravity",
            "Antigravity".to_owned(),
            "acp:antigravity".to_owned(),
            None,
            Some("gemini-4-neon-high".to_owned()),
            vec!["gemini-4-neon-high".to_owned()],
            None,
            Some(0.75),
            None,
            false,
            PoolHealthState::Healthy,
            t0 + 50,
            &mut warnings,
        );
        assert_eq!(
            agy_sub_after.health,
            PoolHealthState::RateLimited {
                retry_after_unix: rl_until
            }
        );

        // Corrupt health_json must fail CLOSED to Disconnected (not Healthy).
        reg.db
            .execute(
                "UPDATE quota_windows SET health_json='<<<corrupt>>>' WHERE pool_id=?1",
                params![agy_sub.pool_id.as_str()],
            )
            .expect("corrupt health_json");
        let corrupt_win = reg
            .list_quota_windows()
            .expect("list corrupt windows")
            .into_iter()
            .find(|w| w.pool_id == agy_sub.pool_id)
            .expect("corrupt window");
        assert_eq!(
            corrupt_win.health,
            PoolHealthState::Disconnected {
                since_unix: 0,
                reason: "unparseable health_json".to_owned(),
            }
        );
        assert!(!corrupt_win.health.is_routable_at(t0 + 1000));
    }

    #[test]
    fn elastic_spread_router_prefers_self_hosted_and_paid_spreads_cli_acp_and_excludes_confidential()
    {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let _c1 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_OPENCODE");
        let _c2 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY");
        let _c3 = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_GEMINI_CLI");

        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let t0 = 1_780_000_000u64;
        let t0_ms = t0 * 1000;

        let local = make_test_pool(
            PoolSurfaceKind::LocalLlm,
            "local-gpu",
            Some("http://127.0.0.1:18080/v1"),
            "qwen3-32b",
            Some("self_hosted_private"),
            Some(4.0),
            t0,
        );
        let openrouter = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "or-main",
            Some("https://openrouter.ai/api/v1"),
            "anthropic/claude-sonnet-4-5",
            Some("paid_api_zero_retention"),
            None,
            t0,
        );
        let chatgpt = make_test_pool(
            PoolSurfaceKind::ChatgptCodexResponses,
            "codex-sub",
            None,
            "gpt-5.4",
            Some("consumer_plan"),
            None,
            t0,
        );
        // Paid API explicitly downgraded to consumer_plan via plan_slug must be excluded in confidential mode.
        let downgraded_platform = make_test_pool(
            PoolSurfaceKind::PlatformApi,
            "plat-down",
            None,
            "gpt-5.4",
            Some("consumer_plan"),
            None,
            t0,
        );
        let opencode = make_test_pool(
            PoolSurfaceKind::OpenCode,
            "oc-1",
            None,
            "opencode-default",
            Some("consumer_plan"),
            None,
            t0,
        );
        let agy = make_test_pool(
            PoolSurfaceKind::Antigravity,
            "agy-1",
            None,
            "gemini-4-neon-high",
            Some("consumer_plan"),
            None,
            t0,
        );
        let gcli = make_test_pool(
            PoolSurfaceKind::GeminiCli,
            "gcli-1",
            None,
            "gemini-3-flash-preview",
            Some("consumer_plan"),
            None,
            t0,
        );

        for p in [
            &local,
            &openrouter,
            &chatgpt,
            &downgraded_platform,
            &opencode,
            &agy,
            &gcli,
        ] {
            reg.upsert_pool(p).expect("upsert pool");
        }

        // 1. Bulk DirectWire prefers SelfHostedPrivate > PaidApiZeroRetention > ConsumerPlan.
        let bulk_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            bulk_concurrency: true,
            ..Default::default()
        };
        let ranked_bulk = reg
            .rank_safe_surfaces(&bulk_req, UtilityWeights::default(), t0_ms)
            .expect("rank bulk");
        assert_eq!(ranked_bulk[0].surface, PoolSurfaceKind::LocalLlm);
        assert_eq!(ranked_bulk[1].surface, PoolSurfaceKind::OpenRouterApi);

        // 2. Confidential workspace strictly excludes ALL ConsumerPlan surfaces & downgraded pools.
        let conf_dw_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            confidential_workspace: true,
            ..Default::default()
        };
        let ranked_conf = reg
            .rank_safe_surfaces(&conf_dw_req, UtilityWeights::default(), t0_ms)
            .expect("rank confidential dw");
        let conf_ids: Vec<&QuotaPoolId> = ranked_conf.iter().map(|s| &s.pool_id).collect();
        assert_eq!(conf_ids, vec![&local.pool_id, &openrouter.pool_id]);

        let conf_acp_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::WorkcellAcp,
            confidential_workspace: true,
            ..Default::default()
        };
        let ranked_conf_acp = reg
            .rank_safe_surfaces(&conf_acp_req, UtilityWeights::default(), t0_ms)
            .expect("rank confidential acp");
        assert!(ranked_conf_acp.is_empty());

        // 3. Consumer CLI ACP spreads 1-per-surface across OpenCode, Antigravity, GeminiCli!
        let acp_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::WorkcellAcp,
            allow_wait_ms: 0,
            ..Default::default()
        };
        let (s1, g1) = reg
            .select_and_acquire_next_safe_surface_at(&acp_req, "w-1", 120, t0_ms)
            .expect("sel 1")
            .expect("some 1");
        let (s2, g2) = reg
            .select_and_acquire_next_safe_surface_at(&acp_req, "w-2", 120, t0_ms)
            .expect("sel 2")
            .expect("some 2");
        let (s3, g3) = reg
            .select_and_acquire_next_safe_surface_at(&acp_req, "w-3", 120, t0_ms)
            .expect("sel 3")
            .expect("some 3");

        let spread_set: BTreeSet<PoolSurfaceKind> =
            [s1.surface, s2.surface, s3.surface].into_iter().collect();
        assert_eq!(
            spread_set.len(),
            3,
            "first 3 concurrent CLI ACP tasks must spread 1-per-surface across distinct harnesses"
        );

        // After 3s launch spacing, a 4th task can safely stack onto a 2nd slot (max_conc=2).
        let (s4, g4) = reg
            .select_and_acquire_next_safe_surface_at(&acp_req, "w-4", 120, t0_ms + 4_000)
            .expect("sel 4")
            .expect("some 4");
        assert!(spread_set.contains(&s4.surface));

        let safety_list = reg
            .list_surface_safety(t0_ms + 4_000)
            .expect("list_surface_safety");
        assert!(safety_list.len() >= 6);
        let stacked = safety_list
            .iter()
            .find(|s| s.surface == s4.surface)
            .expect("stacked snapshot");
        assert_eq!(stacked.active_inflight, 2);

        g1.complete("ok", None, None);
        g2.complete("ok", None, None);
        g3.complete("ok", None, None);
        g4.complete("ok", None, None);
    }

    #[test]
    fn epoch_ms_rfc3339_outcomes_and_live_quota_observation_work_accurately() {
        let now = 1_780_000_000u64;

        // Epoch-ms normalization & RFC 3339 parsing.
        assert_eq!(
            parse_duration_or_unix("1780003600000", now, 0),
            Some(1_780_003_600)
        );
        let rfc = parse_rfc3339_unix("2026-12-26T05:30:00.250Z").expect("rfc3339 z");
        assert_eq!(
            parse_rfc3339_unix("2026-12-26T07:30:00+02:00"),
            Some(rfc)
        );
        assert_eq!(
            parse_duration_or_unix("2026-12-26T05:30:00.250Z", now, 0),
            Some(rfc)
        );

        // Passive HTTP header + JSON body parsing (`retry-after-ms`, `retryAfterMs`, `resetsAt`, `resetAt`).
        let mut hdrs = BTreeMap::new();
        hdrs.insert("retry-after-ms".to_owned(), "45000".to_owned());
        let p_ms = parse_passive_quota_observation(429, &hdrs, None, now);
        assert_eq!(p_ms.reset_at_unix, Some(now + 45));

        let empty_hdrs = BTreeMap::new();
        let p_body_ms = parse_passive_quota_observation(
            429,
            &empty_hdrs,
            Some(r#"{"error":{"code":"rateLimitExceeded","retryAfterMs":90000}}"#),
            now,
        );
        assert_eq!(p_body_ms.reset_at_unix, Some(now + 90));

        let p_body_resets = parse_passive_quota_observation(
            429,
            &empty_hdrs,
            Some(r#"{"error":{"resetAt":1780007200000}}"#),
            now,
        );
        assert_eq!(p_body_resets.reset_at_unix, Some(1_780_007_200));

        let p_body_rfc = parse_passive_quota_observation(
            429,
            &empty_hdrs,
            Some(r#"{"error":{"resetsAt":"2026-12-26T05:30:00Z"}}"#),
            now,
        );
        assert_eq!(p_body_rfc.reset_at_unix, Some(rfc));

        // record_surface_outcome recognizes camelCase + resets_at=<unix> + retryAfterMs.
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");

        let ex_action = reg
            .record_surface_outcome_at(
                "chatgpt_codex_responses",
                None,
                SurfaceLaneKind::BrainDirectWire,
                Some("HTTP 429 usageLimitExceeded resets_at=1780007200"),
                None,
                Some(429),
                now,
            )
            .expect("record exhausted");
        assert_eq!(
            ex_action,
            SurfaceOutcomeAction::Exhausted {
                reset_at_unix: 1_780_007_200
            }
        );

        let rl_action = reg
            .record_surface_outcome_at(
                "antigravity",
                None,
                SurfaceLaneKind::WorkcellAcp,
                Some(r#"{"error":{"code":"rateLimitExceeded","retryAfterMs":240000}}"#),
                None,
                Some(429),
                now,
            )
            .expect("record rl");
        assert_eq!(
            rl_action,
            SurfaceOutcomeAction::RateLimited {
                reset_at_unix: now + 240
            }
        );

        // resolve_pool_id + apply_live_quota_observation.
        let or_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "team-alpha",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&or_pool).expect("upsert openrouter");
        let resolved = reg.resolve_pool_id(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1/"),
            Some("team-alpha"),
        );
        assert_eq!(resolved, Some(or_pool.pool_id.clone()));

        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("team-alpha"),
            &LiveQuotaObservation {
                http_status: Some(200),
                remaining_units: Some(40.0),
                total_units: Some(100.0),
                latency_ms: Some(500.0),
                ..Default::default()
            },
            now + 10,
        )
        .expect("apply live 200");
        let w200 = reg
            .list_quota_windows()
            .expect("list")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win");
        assert_eq!(w200.health, PoolHealthState::Healthy);
        assert!((w200.headroom - 0.40).abs() < 1e-6);
        assert!((w200.ewma_latency_ms - 1200.0).abs() < 1e-6);

        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("team-alpha"),
            &LiveQuotaObservation {
                http_status: Some(429),
                retry_after_secs: Some(90),
                ..Default::default()
            },
            now + 20,
        )
        .expect("apply live 429");
        let w429 = reg
            .list_quota_windows()
            .expect("list")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win 429");
        assert_eq!(
            w429.health,
            PoolHealthState::RateLimited {
                retry_after_unix: now + 110
            }
        );

        // Abuse signal via apply_live_quota_observation trips CircuitOpen, and subsequent 200 does not clear it.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("team-alpha"),
            &LiveQuotaObservation {
                http_status: Some(403),
                error_summary: Some("Account suspended due to policy violation".to_owned()),
                ..Default::default()
            },
            now + 30,
        )
        .expect("apply live abuse");
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("team-alpha"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(1.0),
                ..Default::default()
            },
            now + 40,
        )
        .expect("apply live 200 during breaker");
        let w_cb = reg
            .list_quota_windows()
            .expect("list")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win cb");
        assert!(w_cb.health.is_hard_breaker());
    }

    #[tokio::test]
    async fn acquire_surface_lease_or_wait_fails_fast_on_breaker_and_acquires_when_ready() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let reg = FabricRegistry::open(&db_path).expect("open");

        let guard = acquire_surface_lease_or_wait(
            db_path.clone(),
            PoolSurfaceKind::LocalLlm,
            SurfaceLaneKind::BrainDirectWire,
            "async-worker".to_owned(),
            30,
            250,
        )
        .await
        .expect("acquire local llm lease");
        assert_eq!(guard.surface(), PoolSurfaceKind::LocalLlm);
        guard.complete("ok", Some(200), None);

        reg.record_surface_abuse_breaker("antigravity", None, "bot detected")
            .expect("trip breaker");
        let err = acquire_surface_lease_or_wait(
            db_path,
            PoolSurfaceKind::Antigravity,
            SurfaceLaneKind::WorkcellAcp,
            "async-worker".to_owned(),
            30,
            5_000,
        )
        .await
        .expect_err("breaker must fail fast");
        assert!(matches!(
            err,
            SurfaceLeaseDenied::CircuitOpen {
                surface: PoolSurfaceKind::Antigravity,
                requires_manual_reset: true,
                ..
            }
        ));
    }

    #[test]
    fn routing_strategy_and_browser_budget_metadata_roundtrip_and_auto_plan_mapping() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let _c_preset = ScopedEnv::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");
        let _c_cool = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _c_hr = ScopedEnv::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _c_day = ScopedEnv::unset("AI_PERSONAS_BROWSER_DAILY_CAP");

        // Enum FromStr / Display / as_str / label roundtrips.
        for (raw, expected) in [
            ("max_subscription_value", RoutingStrategy::MaxSubscriptionValue),
            ("max_value", RoutingStrategy::MaxSubscriptionValue),
            ("subscription_first", RoutingStrategy::MaxSubscriptionValue),
            ("sub_first", RoutingStrategy::MaxSubscriptionValue),
            ("balanced_elastic", RoutingStrategy::BalancedElastic),
            ("balanced", RoutingStrategy::BalancedElastic),
            ("spread", RoutingStrategy::BalancedElastic),
            ("strict_zero_retention", RoutingStrategy::StrictZeroRetention),
            ("zero_retention", RoutingStrategy::StrictZeroRetention),
            ("strict", RoutingStrategy::StrictZeroRetention),
            ("confidential", RoutingStrategy::StrictZeroRetention),
        ] {
            let parsed = RoutingStrategy::from_str(raw).expect("parse strategy");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
            assert!(!parsed.label().is_empty());
        }
        assert!(RoutingStrategy::from_str("unknown_strategy").is_err());

        for (raw, expected) in [
            ("standard", BrowserPlanTier::Standard),
            ("free", BrowserPlanTier::Standard),
            ("basic", BrowserPlanTier::Standard),
            ("pro", BrowserPlanTier::Pro),
            ("advanced", BrowserPlanTier::Pro),
            ("ai_pro", BrowserPlanTier::Pro),
            ("google_ai_pro", BrowserPlanTier::Pro),
            ("gemini_advanced", BrowserPlanTier::Pro),
            ("gemini_pro", BrowserPlanTier::Pro),
            ("ultra", BrowserPlanTier::Ultra),
            ("ai_ultra", BrowserPlanTier::Ultra),
            ("ai_ultra_5x", BrowserPlanTier::Ultra),
            ("ai_ultra_20x", BrowserPlanTier::Ultra),
            ("google_ai_ultra", BrowserPlanTier::Ultra),
            ("gemini_ultra", BrowserPlanTier::Ultra),
            ("google_one_ai_ultra", BrowserPlanTier::Ultra),
        ] {
            let parsed = BrowserPlanTier::from_str(raw).expect("parse browser plan");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
            assert!(!parsed.label().is_empty());
        }
        assert!(BrowserPlanTier::from_str("enterprise_unknown").is_err());

        for (raw, expected) in [
            ("conservative", BrowserBudgetPreset::Conservative),
            ("safe", BrowserBudgetPreset::Conservative),
            ("balanced_pro", BrowserBudgetPreset::BalancedPro),
            ("pro", BrowserBudgetPreset::BalancedPro),
            ("balanced", BrowserBudgetPreset::BalancedPro),
            ("power_ultra", BrowserBudgetPreset::PowerUltra),
            ("ultra", BrowserBudgetPreset::PowerUltra),
            ("power", BrowserBudgetPreset::PowerUltra),
            ("auto", BrowserBudgetPreset::Auto),
            ("auto_plan", BrowserBudgetPreset::Auto),
        ] {
            let parsed = BrowserBudgetPreset::from_str(raw).expect("parse browser preset");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
            assert!(!parsed.label().is_empty());
        }
        assert!(BrowserBudgetPreset::from_str("hyper_unsafe").is_err());

        for (raw, expected) in [
            ("brain_turn", WorkloadKind::BrainTurn),
            ("deep_workcell", WorkloadKind::DeepWorkcell),
            ("research_synthesis", WorkloadKind::ResearchSynthesis),
        ] {
            let parsed = WorkloadKind::from_str(raw).expect("parse workload kind");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
            assert!(!parsed.label().is_empty());
        }
        assert!(WorkloadKind::from_str("bogus").is_err());

        // Auto mapping: Standard -> 6/20/60s, Pro -> 10/40/45s, Ultra -> 12/60/45s.
        assert_eq!(
            BrowserBudgetPreset::Auto.limits(None),
            (6, 20, 60_000)
        );
        assert_eq!(
            BrowserBudgetPreset::Auto.limits(Some(BrowserPlanTier::Standard)),
            (6, 20, 60_000)
        );
        assert_eq!(
            BrowserBudgetPreset::Auto.limits(Some(BrowserPlanTier::Pro)),
            (10, 40, 45_000)
        );
        assert_eq!(
            BrowserBudgetPreset::Auto.limits(Some(BrowserPlanTier::Ultra)),
            (12, 60, 45_000)
        );
        assert_eq!(
            BrowserPlanTier::Standard.recommended_preset(),
            BrowserBudgetPreset::Conservative
        );
        assert_eq!(
            BrowserPlanTier::Pro.recommended_preset(),
            BrowserBudgetPreset::BalancedPro
        );
        assert_eq!(
            BrowserPlanTier::Ultra.recommended_preset(),
            BrowserBudgetPreset::PowerUltra
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let reg = FabricRegistry::open(&db_path).expect("open");
        let t0 = 1_780_000_000u64;

        // Default provenance is "default".
        assert_eq!(
            reg.get_routing_strategy_with_source().expect("default strat"),
            (RoutingStrategy::MaxSubscriptionValue, "default")
        );
        assert_eq!(
            reg.get_browser_budget_preset_with_source()
                .expect("default preset"),
            (BrowserBudgetPreset::Auto, "default")
        );

        // Metadata roundtrip & env precedence.
        reg.set_routing_strategy(RoutingStrategy::BalancedElastic)
            .expect("set strat");
        assert_eq!(
            reg.get_routing_strategy_with_source().expect("meta strat"),
            (RoutingStrategy::BalancedElastic, "fabric_metadata")
        );
        {
            let _e = ScopedEnv::set("AI_PERSONAS_ROUTING_STRATEGY", "strict_zero_retention");
            assert_eq!(
                reg.get_routing_strategy_with_source().expect("env strat"),
                (RoutingStrategy::StrictZeroRetention, "env")
            );
        }
        reg.clear_routing_strategy().expect("clear strat");
        assert_eq!(
            reg.get_routing_strategy_with_source().expect("cleared strat"),
            (RoutingStrategy::MaxSubscriptionValue, "default")
        );

        reg.set_browser_budget_preset(BrowserBudgetPreset::PowerUltra)
            .expect("set preset");
        assert_eq!(
            reg.get_browser_budget_preset_with_source()
                .expect("meta preset"),
            (BrowserBudgetPreset::PowerUltra, "fabric_metadata")
        );
        {
            let _e = ScopedEnv::set("AI_PERSONAS_BROWSER_BUDGET_PRESET", "balanced_pro");
            assert_eq!(
                reg.get_browser_budget_preset_with_source()
                    .expect("env preset"),
                (BrowserBudgetPreset::BalancedPro, "env")
            );
        }
        reg.clear_browser_budget_preset().expect("clear preset");
        assert_eq!(
            reg.get_browser_budget_preset_with_source()
                .expect("cleared preset"),
            (BrowserBudgetPreset::Auto, "default")
        );

        // get_detected_browser_plan NEVER infers from default_model: "gemini-ultra-pro".
        let web_pool = make_test_pool(
            PoolSurfaceKind::GeminiWebTasks,
            "browser-main",
            None,
            "gemini-ultra-pro",
            Some("consumer_plan"),
            None,
            t0,
        );
        reg.upsert_pool(&web_pool).expect("upsert web pool");
        assert_eq!(
            reg.get_detected_browser_plan().expect("no inferred plan"),
            None
        );
        assert_eq!(
            reg.effective_browser_budget_preset()
                .expect("effective defaults conservative"),
            BrowserBudgetPreset::Conservative
        );

        // Trip an abuse breaker before recording detected plan -> must NOT touch quota_windows or circuit breakers!
        let cb_before = reg
            .record_surface_abuse_breaker_at(
                "gemini_web_tasks",
                Some(&web_pool.pool_id),
                "reCAPTCHA challenge",
                t0,
            )
            .expect("trip breaker");
        let windows_before = reg.list_quota_windows().expect("windows before");

        reg.record_detected_browser_plan(BrowserPlanTier::Pro)
            .expect("record pro");
        assert_eq!(
            reg.get_detected_browser_plan().expect("read pro"),
            Some(BrowserPlanTier::Pro)
        );
        assert_eq!(
            reg.effective_browser_budget_preset().expect("auto -> pro"),
            BrowserBudgetPreset::BalancedPro
        );
        let env_pro = reg.resolve_surface_safety_envelope(PoolSurfaceKind::GeminiWebTasks, None);
        assert_eq!(env_pro.max_requests_per_hour, Some(10));
        assert_eq!(env_pro.max_requests_per_day, Some(40));
        assert_eq!(env_pro.min_launch_spacing_ms, 45_000);

        // Verify circuit breaker & quota windows untouched + timestamp metadata stored.
        let cb_after = reg
            .active_surface_circuit_breaker("gemini_web_tasks", t0 + 10)
            .expect("read cb")
            .expect("breaker still active");
        assert_eq!(cb_after, cb_before);
        let windows_after = reg.list_quota_windows().expect("windows after");
        assert_eq!(windows_after.len(), windows_before.len());
        assert_eq!(windows_after[0].health, windows_before[0].health);
        let detected_unix = reg
            .get_metadata(META_KEY_DETECTED_BROWSER_PLAN_UNIX)
            .expect("read unix")
            .expect("unix stored");
        assert!(detected_unix.parse::<u64>().unwrap_or(0) > 0);

        // Record Ultra -> Auto maps to PowerUltra (12/60/45s).
        reg.record_detected_browser_plan(BrowserPlanTier::Ultra)
            .expect("record ultra");
        assert_eq!(
            reg.effective_browser_budget_preset().expect("auto -> ultra"),
            BrowserBudgetPreset::PowerUltra
        );
        let env_ultra = reg.resolve_surface_safety_envelope(PoolSurfaceKind::GeminiWebTasks, None);
        assert_eq!(env_ultra.max_requests_per_hour, Some(12));
        assert_eq!(env_ultra.max_requests_per_day, Some(60));
        assert_eq!(env_ultra.min_launch_spacing_ms, 45_000);
        assert_eq!(env_ultra.max_concurrent_inflight, BROWSER_TOS_MAX_CONCURRENT);
        assert_eq!(
            env_ultra.max_requests_per_minute,
            Some(BROWSER_TOS_MAX_PER_MINUTE)
        );
    }

    #[test]
    fn browser_budget_snapshot_and_leases_honor_power_ultra_and_hard_locked_tos_bounds() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_preset = ScopedEnv::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");
        let _c_cool = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _c_hr = ScopedEnv::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _c_day = ScopedEnv::unset("AI_PERSONAS_BROWSER_DAILY_CAP");

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let reg = FabricRegistry::open(&db_path).expect("open");
        let t0 = 1_780_200_000u64;

        reg.record_detected_browser_plan(BrowserPlanTier::Ultra)
            .expect("record ultra");
        reg.set_browser_budget_preset(BrowserBudgetPreset::PowerUltra)
            .expect("set power ultra");

        let snap = reg.browser_budget_snapshot(t0).expect("snapshot");
        assert_eq!(snap.hourly_cap, 12);
        assert_eq!(snap.daily_cap, 60);
        assert_eq!(snap.min_spacing_secs, 45);
        assert_eq!(snap.plan_tier, "ultra");
        assert_eq!(snap.preset, "power_ultra");
        assert_eq!(snap.effective_preset, "power_ultra");

        // Pacing respects 45s floor under PowerUltra.
        let pacing_until = reg
            .record_browser_pacing(10, t0)
            .expect("record browser pacing");
        assert_eq!(pacing_until, t0 + 45);

        // Lease engine honors PowerUltra 12/h cap and 45s launch spacing while keeping 1 conc & 1 RPM.
        let start_ms = (t0 + 100) * 1000;
        let g1 = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "ultra-1",
                60,
                start_ms,
            )
            .expect("acquire 1");

        // Concurrent 2nd lease denied immediately (max_concurrent_inflight = 1).
        let conc_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "ultra-2",
                60,
                start_ms + 50_000,
            )
            .expect_err("must deny 2nd concurrent browser lease");
        assert_eq!(
            conc_err,
            SurfaceLeaseDenied::ConcurrencyFull {
                surface: PoolSurfaceKind::GeminiWebTasks,
                active: 1,
                max: 1,
            }
        );
        g1.complete("ok", Some(200), None);

        // At +30s, 45s launch spacing denies with 15s remaining.
        let spacing_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "ultra-2",
                60,
                start_ms + 30_000,
            )
            .expect_err("must enforce 45s launch spacing");
        assert_eq!(
            spacing_err,
            SurfaceLeaseDenied::LaunchSpacingWait {
                surface: PoolSurfaceKind::GeminiWebTasks,
                wait_ms: 15_000,
            }
        );

        // At +45s, spacing passes, but 1 RPM hard lock still denies with 15s remaining.
        let rpm_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "ultra-2",
                60,
                start_ms + 45_000,
            )
            .expect_err("must enforce 1 RPM hard lock");
        assert!(matches!(
            rpm_err,
            SurfaceLeaseDenied::VelocityBudgetExhausted {
                surface: PoolSurfaceKind::GeminiWebTasks,
                window: "minute",
                used: 1,
                limit: 1,
                ..
            }
        ));

        // Complete 11 more launches spaced 65s apart -> total 12/12 hourly cap.
        for i in 1..12u64 {
            let g = reg
                .try_acquire_surface_lease_at(
                    PoolSurfaceKind::GeminiWebTasks,
                    SurfaceLaneKind::WorkcellBrowser,
                    &format!("ultra-{}", i + 1),
                    60,
                    start_ms + i * 65_000,
                )
                .expect("acquire within power ultra 12/h cap");
            g.complete("ok", Some(200), None);
        }

        // 13th launch in same hour hits VelocityBudgetExhausted(12/12).
        let hr_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::GeminiWebTasks,
                SurfaceLaneKind::WorkcellBrowser,
                "ultra-13",
                60,
                start_ms + 12 * 65_000,
            )
            .expect_err("13th hourly launch must be denied");
        assert!(matches!(
            hr_err,
            SurfaceLeaseDenied::VelocityBudgetExhausted {
                surface: PoolSurfaceKind::GeminiWebTasks,
                window: "hour",
                used: 12,
                limit: 12,
                ..
            }
        ));

        let snap_full = reg
            .browser_budget_snapshot((start_ms + 12 * 65_000) / 1000)
            .expect("full snapshot");
        assert_eq!(snap_full.hourly_used, 12);
        assert_eq!(snap_full.hourly_cap, 12);
        assert_eq!(snap_full.daily_used, 12);
        assert_eq!(snap_full.daily_cap, 60);
    }

    #[test]
    fn workcell_portfolio_planner_optimizes_strategies_distinct_vendor_spread_and_browser_gating() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let _c_preset = ScopedEnv::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");
        let _c_cool = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");

        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let t0 = 1_780_300_000u64;
        let t0_ms = t0 * 1000;

        let local = make_test_pool(
            PoolSurfaceKind::LocalLlm,
            "local-gpu",
            Some("http://127.0.0.1:18080/v1"),
            "qwen3-32b",
            Some("self_hosted_private"),
            Some(4.0),
            t0,
        );
        let openrouter = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "or-main",
            Some("https://openrouter.ai/api/v1"),
            "anthropic/claude-sonnet-4-5",
            Some("paid_api_zero_retention"),
            None,
            t0,
        );
        let agy = make_test_pool(
            PoolSurfaceKind::Antigravity,
            "google-main",
            None,
            "gemini-4-neon-high",
            Some("consumer_plan"),
            None,
            t0,
        );
        let gcli = make_test_pool(
            PoolSurfaceKind::GeminiCli,
            "google-main",
            None,
            "gemini-3-pro",
            Some("consumer_plan"),
            None,
            t0,
        );
        let web_1 = make_test_pool(
            PoolSurfaceKind::GeminiWebTasks,
            "google-web-1",
            None,
            "gemini-3.1-pro",
            Some("consumer_plan"),
            None,
            t0,
        );
        let web_2 = make_test_pool(
            PoolSurfaceKind::GeminiWebTasks,
            "google-web-2",
            None,
            "gemini-3.1-pro",
            Some("consumer_plan"),
            None,
            t0,
        );
        let mut claude = make_test_pool(
            PoolSurfaceKind::ClaudeSubscription,
            "anthropic-max",
            None,
            "claude-opus-4-6",
            Some("consumer_plan"),
            None,
            t0,
        );
        claude.monthly_list_usd = Some(200.0);
        let mut codex = make_test_pool(
            PoolSurfaceKind::CodexAcp,
            "openai-plus",
            None,
            "gpt-5.4",
            Some("consumer_plan"),
            None,
            t0,
        );
        codex.monthly_list_usd = Some(20.0);
        let chatgpt = make_test_pool(
            PoolSurfaceKind::ChatgptCodexResponses,
            "openai-direct",
            None,
            "gpt-5.4",
            Some("consumer_plan"),
            None,
            t0,
        );

        for p in [
            &local,
            &openrouter,
            &agy,
            &gcli,
            &web_1,
            &web_2,
            &claude,
            &codex,
            &chatgpt,
        ] {
            reg.upsert_pool(p).expect("upsert pool");
        }

        // 1. MaxSubscriptionValue (DeepWorkcell, browser offline):
        //    SelfHosted > Paid Subscriptions (Claude $200 > Codex $20) > Paid API; GeminiWebTasks excluded.
        let offline_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::DeepWorkcell,
            browser_bridge_live: false,
            ..Default::default()
        };
        let offline_plan = reg
            .plan_workcell_portfolio_at(&offline_req, UtilityWeights::default(), t0_ms)
            .expect("offline plan");
        assert_eq!(offline_plan[0].surface, PoolSurfaceKind::LocalLlm);
        assert!(offline_plan
            .iter()
            .all(|c| c.surface != PoolSurfaceKind::GeminiWebTasks));
        let claude_pos = offline_plan
            .iter()
            .position(|c| c.surface == PoolSurfaceKind::ClaudeSubscription)
            .expect("claude present");
        let codex_pos = offline_plan
            .iter()
            .position(|c| c.surface == PoolSurfaceKind::CodexAcp)
            .expect("codex present");
        let openrouter_pos = offline_plan
            .iter()
            .position(|c| c.surface == PoolSurfaceKind::OpenRouterApi)
            .expect("openrouter present");
        assert!(
            claude_pos < codex_pos,
            "underutilized $200/mo subscription should rank ahead of $20/mo subscription"
        );
        assert!(
            codex_pos < openrouter_pos,
            "MaxSubscriptionValue must prefer paid subscriptions over metered Paid API"
        );

        // 2. MaxSubscriptionValue (DeepWorkcell, browser live):
        //    GeminiWebTasks emitted AT MOST ONCE even with two enrolled browser pools,
        //    and distinct vendors spread before stacking a 2nd surface from the same vendor.
        let live_req = WorkcellPortfolioRequest {
            include_direct_wire: false,
            ..WorkcellPortfolioRequest::for_workload(WorkloadKind::DeepWorkcell, false, true)
        };
        let live_plan = reg
            .plan_workcell_portfolio_at(&live_req, UtilityWeights::default(), t0_ms)
            .expect("live plan");
        let web_count = live_plan
            .iter()
            .filter(|c| c.surface == PoolSurfaceKind::GeminiWebTasks)
            .count();
        assert_eq!(
            web_count, 1,
            "GeminiWebTasks must be emitted at most once per concurrent plan"
        );
        let first_three_vendors: BTreeSet<&str> =
            live_plan.iter().take(3).map(|c| c.vendor.as_str()).collect();
        assert_eq!(
            first_three_vendors.len(),
            3,
            "top 3 workcell picks must spread across 3 distinct vendors (anthropic, openai, google)"
        );
        assert!(live_plan.iter().take(3).all(|c| c.vendor_slot_rank == 0));
        let second_google = live_plan
            .iter()
            .find(|c| c.vendor == "google" && c.vendor_slot_rank == 1)
            .expect("2nd google surface");
        assert!(
            (second_google.spread_adjusted_score - (second_google.effective_score / 1.25)).abs()
                < 1e-9
        );

        // 3. ResearchSynthesis (browser live) elevates GeminiWebTasks to 1.404 (above plain 1.30 subscriptions).
        let research_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::ResearchSynthesis,
            browser_bridge_live: true,
            include_direct_wire: false,
            excluded_surfaces: vec![PoolSurfaceKind::ClaudeSubscription],
            ..Default::default()
        };
        let research_plan = reg
            .plan_workcell_portfolio_at(&research_req, UtilityWeights::default(), t0_ms)
            .expect("research plan");
        assert_eq!(
            research_plan[0].surface,
            PoolSurfaceKind::GeminiWebTasks,
            "ResearchSynthesis with live bridge should elevate GeminiWebTasks"
        );
        assert_eq!(research_plan[0].lane_kind, SurfaceLaneKind::WorkcellBrowser);

        // 4. BrainTurn excludes GeminiWebTasks even when browser_bridge_live = true.
        let brain_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::BrainTurn,
            browser_bridge_live: true,
            ..Default::default()
        };
        let brain_plan = reg
            .plan_workcell_portfolio_at(&brain_req, UtilityWeights::default(), t0_ms)
            .expect("brain plan");
        assert!(brain_plan
            .iter()
            .all(|c| c.surface != PoolSurfaceKind::GeminiWebTasks));

        // 5. Cross-surface vendor load damping: active lease on google:antigravity damps idle google:gemini_cli.
        let gcli_idle_score = live_plan
            .iter()
            .find(|c| c.surface == PoolSurfaceKind::GeminiCli)
            .expect("gcli idle candidate")
            .effective_score;
        let agy_lease = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::Antigravity,
                SurfaceLaneKind::WorkcellAcp,
                "active-google-job",
                120,
                t0_ms,
            )
            .expect("acquire agy lease");
        let damped_plan = reg
            .plan_workcell_portfolio_at(&live_req, UtilityWeights::default(), t0_ms + 5_000)
            .expect("damped plan");
        let gcli_cand = damped_plan
            .iter()
            .find(|c| c.surface == PoolSurfaceKind::GeminiCli)
            .expect("gcli candidate");
        let codex_cand = damped_plan
            .iter()
            .find(|c| c.surface == PoolSurfaceKind::CodexAcp)
            .expect("codex candidate");
        assert!(
            gcli_cand.effective_score < gcli_idle_score * 0.85,
            "cross-surface vendor load on google:antigravity must damp idle google:gemini_cli"
        );
        assert!(
            codex_cand.effective_score > gcli_cand.effective_score,
            "idle openai:codex_acp should rank ahead of vendor-damped google:gemini_cli"
        );
        agy_lease.complete("ok", Some(200), None);

        // 6. BalancedElastic: SelfHosted > PaidApi > ConsumerPlan.
        let balanced_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::DeepWorkcell,
            routing_strategy: Some(RoutingStrategy::BalancedElastic),
            browser_bridge_live: true,
            ..Default::default()
        };
        let balanced_plan = reg
            .plan_workcell_portfolio_at(&balanced_req, UtilityWeights::default(), t0_ms + 10_000)
            .expect("balanced plan");
        assert_eq!(balanced_plan[0].surface, PoolSurfaceKind::LocalLlm);
        assert_eq!(balanced_plan[1].surface, PoolSurfaceKind::OpenRouterApi);

        // 7. StrictZeroRetention: excludes ALL ConsumerPlan; SelfHosted > PaidApi.
        let strict_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::DeepWorkcell,
            routing_strategy: Some(RoutingStrategy::StrictZeroRetention),
            browser_bridge_live: true,
            ..Default::default()
        };
        let strict_plan = reg
            .plan_workcell_portfolio_at(&strict_req, UtilityWeights::default(), t0_ms + 10_000)
            .expect("strict plan");
        let strict_surfaces: Vec<PoolSurfaceKind> =
            strict_plan.iter().map(|c| c.surface).collect();
        assert_eq!(
            strict_surfaces,
            vec![PoolSurfaceKind::LocalLlm, PoolSurfaceKind::OpenRouterApi]
        );

        // 8. Confidential workspace under MaxSubscriptionValue also excludes ALL ConsumerPlan.
        let conf_req = WorkcellPortfolioRequest {
            workload_kind: WorkloadKind::DeepWorkcell,
            routing_strategy: Some(RoutingStrategy::MaxSubscriptionValue),
            confidential_workspace: true,
            browser_bridge_live: true,
            ..Default::default()
        };
        let conf_plan = reg
            .plan_workcell_portfolio_at(&conf_req, UtilityWeights::default(), t0_ms + 10_000)
            .expect("conf plan");
        let conf_surfaces: Vec<PoolSurfaceKind> = conf_plan.iter().map(|c| c.surface).collect();
        assert_eq!(
            conf_surfaces,
            vec![PoolSurfaceKind::LocalLlm, PoolSurfaceKind::OpenRouterApi]
        );

        // 9. rank_safe_surfaces honors MaxSubscriptionValue (non-bulk DirectWire: Local > ChatGPT > OpenRouter)
        //    and StrictZeroRetention (excludes ConsumerPlan).
        let dw_sub_first = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            workload_kind: WorkloadKind::BrainTurn,
            routing_strategy: Some(RoutingStrategy::MaxSubscriptionValue),
            ..Default::default()
        };
        let dw_ranked = reg
            .rank_safe_surfaces(&dw_sub_first, UtilityWeights::default(), t0_ms + 10_000)
            .expect("rank dw sub first");
        assert_eq!(dw_ranked[0].surface, PoolSurfaceKind::LocalLlm);
        assert_eq!(dw_ranked[1].surface, PoolSurfaceKind::ChatgptCodexResponses);
        assert_eq!(dw_ranked[2].surface, PoolSurfaceKind::OpenRouterApi);

        let dw_strict = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            routing_strategy: Some(RoutingStrategy::StrictZeroRetention),
            ..Default::default()
        };
        let dw_strict_ranked = reg
            .rank_safe_surfaces(&dw_strict, UtilityWeights::default(), t0_ms + 10_000)
            .expect("rank dw strict");
        assert_eq!(
            dw_strict_ranked
                .iter()
                .map(|s| s.surface)
                .collect::<Vec<_>>(),
            vec![PoolSurfaceKind::LocalLlm, PoolSurfaceKind::OpenRouterApi]
        );
    }

    #[test]
    fn select_best_acp_fallback_surface_for_installed_handles_busy_unenrolled_limits_and_privacy() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let _c_conc = ScopedEnv::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_ANTIGRAVITY");

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now_ms = now_unix_ms();
        let now_ts = now_ms / 1000;

        let agy_pool = make_test_pool(
            PoolSurfaceKind::Antigravity,
            "agy-main",
            None,
            "gemini-4-neon",
            Some("consumer_plan"),
            None,
            now_ts,
        );
        let opencode_pool = make_test_pool(
            PoolSurfaceKind::OpenCode,
            "oc-main",
            None,
            "opencode-default",
            Some("consumer_plan"),
            None,
            now_ts,
        );
        registry.upsert_pool(&agy_pool).expect("upsert agy");
        registry.upsert_pool(&opencode_pool).expect("upsert opencode");

        // 1. Busy (`active_inflight == max_concurrent_inflight` + `spacing_wait_ms > 0`) healthy
        //    ACP surface MUST still be selected as a valid failover target instead of returning None.
        let lease_1 = registry
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::Antigravity,
                SurfaceLaneKind::BrainAcp,
                "busy-1",
                120,
                now_ms.saturating_sub(4_000),
            )
            .expect("acquire agy lease 1");
        let lease_2 = registry
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::Antigravity,
                SurfaceLaneKind::BrainAcp,
                "busy-2",
                120,
                now_ms,
            )
            .expect("acquire agy lease 2");
        let busy_snap = registry
            .surface_safety_snapshot(PoolSurfaceKind::Antigravity, None, now_ms)
            .expect("busy snap");
        assert_eq!(
            busy_snap.active_inflight,
            busy_snap.envelope.max_concurrent_inflight
        );
        assert!(busy_snap.spacing_wait_ms > 0);
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(&["agy"], false),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );
        drop(lease_1);
        drop(lease_2);

        // 2. Equally healthy enrolled surfaces follow MaxSubscriptionValue order
        //    (`antigravity`, `gemini_cli`, `claude`, `codex`, `opencode`), while higher headroom wins.
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["opencode", "antigravity"],
                false,
            ),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );
        registry
            .upsert_quota_window(&QuotaWindow {
                pool_id: agy_pool.pool_id.clone(),
                window_name: "antigravity".to_owned(),
                headroom: 0.25,
                remaining_units: Some(25.0),
                total_units: Some(100.0),
                reset_at_unix: Some(now_ts + 3_600),
                server_clock_skew_secs: 0,
                health: PoolHealthState::Healthy,
                queue_depth: 0,
                ewma_latency_ms: 1500.0,
                marginal_usd: 0.0,
                updated_unix: now_ts,
            })
            .expect("lower agy headroom");
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["opencode", "antigravity"],
                false,
            ),
            Some((PoolSurfaceKind::OpenCode, Some("opencode-default".to_owned())))
        );

        // 3. Confidentiality and StrictZeroRetention exclude all ConsumerPlan ACP surfaces.
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["antigravity", "gemini", "opencode"],
                true,
            ),
            None
        );
        registry
            .set_routing_strategy(RoutingStrategy::StrictZeroRetention)
            .expect("set strict");
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["antigravity", "gemini", "opencode"],
                false,
            ),
            None
        );
        registry
            .set_routing_strategy(RoutingStrategy::MaxSubscriptionValue)
            .expect("restore max sub");

        // 4. When enrolled pools are exhausted, an unenrolled installed ACP slug is selected
        //    with `model: None`.
        registry
            .upsert_quota_window(&QuotaWindow {
                pool_id: agy_pool.pool_id.clone(),
                window_name: "antigravity".to_owned(),
                headroom: 0.0,
                remaining_units: Some(0.0),
                total_units: Some(100.0),
                reset_at_unix: Some(now_ts + 1_800),
                server_clock_skew_secs: 0,
                health: PoolHealthState::Exhausted {
                    reset_at_unix: now_ts + 1_800,
                },
                queue_depth: 0,
                ewma_latency_ms: 1500.0,
                marginal_usd: 0.0,
                updated_unix: now_ts,
            })
            .expect("exhaust agy");
        registry
            .upsert_quota_window(&QuotaWindow {
                pool_id: opencode_pool.pool_id.clone(),
                window_name: "opencode".to_owned(),
                headroom: 0.0,
                remaining_units: Some(0.0),
                total_units: Some(100.0),
                reset_at_unix: Some(now_ts + 1_800),
                server_clock_skew_secs: 0,
                health: PoolHealthState::Exhausted {
                    reset_at_unix: now_ts + 1_800,
                },
                queue_depth: 0,
                ewma_latency_ms: 1500.0,
                marginal_usd: 0.0,
                updated_unix: now_ts,
            })
            .expect("exhaust opencode");
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["antigravity", "opencode", "gemini", "claude_code"],
                false,
            ),
            Some((PoolSurfaceKind::GeminiCli, None))
        );

        // 5. Explicitly disabled, circuit-open, and hard hourly-capped surfaces are excluded.
        registry
            .set_surface_enabled("gemini_cli", false)
            .expect("disable gemini_cli");
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["antigravity", "opencode", "gemini", "claude_code"],
                false,
            ),
            Some((PoolSurfaceKind::ClaudeSubscription, None))
        );

        registry
            .record_surface_abuse_breaker(
                "claude_subscription",
                None,
                "Account suspended due to policy violation",
            )
            .expect("trip claude breaker");
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(
                &["antigravity", "opencode", "gemini", "claude_code"],
                false,
            ),
            None
        );

        // Codex is healthy and unenrolled until its hard hourly velocity cap (60/hr) is hit.
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(&["codex"], false),
            Some((PoolSurfaceKind::CodexAcp, None))
        );
        let hourly_cap = SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::CodexAcp)
            .max_requests_per_hour
            .expect("codex hourly cap");
        for i in 0..u64::from(hourly_cap) {
            registry
                .db
                .execute(
                    "INSERT INTO surface_usage_events(
                        surface, pool_id, lane_kind, outcome, launched_unix_ms, completed_unix_ms
                     ) VALUES('codex_acp', NULL, 'brain_acp', 'ok', ?1, ?1)",
                    params![u64_to_sql_i64(now_ms.saturating_sub(1_000 + i * 1_000))],
                )
                .expect("insert codex usage event");
        }
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(&["codex"], false),
            None
        );
        assert_eq!(
            registry.select_best_acp_fallback_surface_for_installed(&[], false),
            None
        );
    }

    #[test]
    fn apply_live_quota_observation_preserves_active_exhaustion_against_passive_200_probes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_785_000_000u64;

        let or_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "free-key",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&or_pool).expect("upsert openrouter");

        // Live HTTP 402 marks the window Exhausted with future reset_at_unix.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("free-key"),
            &LiveQuotaObservation {
                http_status: Some(402),
                is_hard_quota: true,
                error_summary: Some("Insufficient credits".to_owned()),
                ..Default::default()
            },
            now,
        )
        .expect("apply 402 exhaustion");

        let exhausted_win = reg
            .list_quota_windows()
            .expect("list after 402")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win");
        let reset_at = match exhausted_win.health {
            PoolHealthState::Exhausted { reset_at_unix } => reset_at_unix,
            other => panic!("expected Exhausted, got {other:?}"),
        };
        assert!(reset_at > now);

        // Passive HTTP 200 probe (no inference latency_ms) MUST NOT erase active Exhausted window.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("free-key"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(1.0),
                remaining_units: Some(50.0),
                total_units: Some(50.0),
                ..Default::default()
            },
            now + 30,
        )
        .expect("apply passive 200 probe");

        let after_passive = reg
            .list_quota_windows()
            .expect("list after passive 200")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win after passive");
        assert_eq!(
            after_passive.health,
            PoolHealthState::Exhausted {
                reset_at_unix: reset_at,
            }
        );
        assert!((after_passive.headroom - 0.0).abs() < f64::EPSILON);
        assert_eq!(after_passive.remaining_units, Some(0.0));

        // A genuine live HTTP 200 inference turn (with positive latency_ms) DOES recover Exhausted -> Healthy.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("free-key"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(0.85),
                remaining_units: Some(85.0),
                total_units: Some(100.0),
                latency_ms: Some(420.0),
                ..Default::default()
            },
            now + 60,
        )
        .expect("apply live 200 recovery");

        let after_live = reg
            .list_quota_windows()
            .expect("list after live 200")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("or win after live");
        assert_eq!(after_live.health, PoolHealthState::Healthy);
        assert!((after_live.headroom - 0.85).abs() < 1e-6);

        // Re-exhaust and verify passive 200 probe AFTER reset_at_unix cleanly recovers to Healthy.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("free-key"),
            &LiveQuotaObservation {
                http_status: Some(402),
                is_hard_quota: true,
                ..Default::default()
            },
            now + 100,
        )
        .expect("re-exhaust");
        let re_reset = match reg
            .list_quota_windows()
            .expect("list re-exhausted")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("win")
            .health
        {
            PoolHealthState::Exhausted { reset_at_unix } => reset_at_unix,
            other => panic!("expected Exhausted, got {other:?}"),
        };
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("free-key"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(1.0),
                remaining_units: Some(50.0),
                total_units: Some(50.0),
                ..Default::default()
            },
            re_reset + 1,
        )
        .expect("apply passive 200 after expiry");
        let after_expiry = reg
            .list_quota_windows()
            .expect("list after expiry")
            .into_iter()
            .find(|w| w.pool_id == or_pool.pool_id)
            .expect("win after expiry");
        assert_eq!(after_expiry.health, PoolHealthState::Healthy);
        assert!((after_expiry.headroom - 1.0).abs() < 1e-6);
    }

    #[test]
    fn surface_safety_snapshot_computes_exact_sliding_window_velocity_expiry() {
        let now_ms: u64 = 1_785_000_000_000;
        let insert_event = |reg: &FabricRegistry, surface: &str, outcome: &str, ts_ms: u64| {
            reg.db
                .execute(
                    "INSERT INTO surface_usage_events(
                        surface, pool_id, lane_kind, outcome, launched_unix_ms, completed_unix_ms
                     ) VALUES(?1, NULL, 'workcell_acp', ?2, ?3, ?3)",
                    params![surface, outcome, u64_to_sql_i64(ts_ms)],
                )
                .expect("insert surface_usage_events row");
        };

        // 1. 59 real events + telemetry rows excluded -> below hourly cap (60), no expiry.
        //    Adding 60th real event hits hourly cap with exact sub-second oldest ms preserved.
        let dir1 = tempfile::tempdir().expect("tempdir 1");
        let reg1 = FabricRegistry::open(&dir1.path().join("fabric.sqlite")).expect("open 1");
        let oldest_ms = now_ms - 3_500_000 + 345;
        for i in 0..59u64 {
            insert_event(&reg1, "codex_acp", "ok", oldest_ms + i * 55_000);
        }
        insert_event(&reg1, "codex_acp", "telemetry_healthy", now_ms - 10_000);
        insert_event(&reg1, "codex_acp", "telemetry_rate_limited", now_ms - 5_000);

        let snap_59 = reg1
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap 59");
        assert_eq!(snap_59.used_last_hour, 59);
        assert_eq!(snap_59.used_last_minute, 0);
        assert_eq!(snap_59.next_velocity_slot_unix_ms, None);
        assert_eq!(snap_59.velocity_capped_window, None);

        insert_event(&reg1, "codex_acp", "ok", now_ms - 120_000);
        let snap_60 = reg1
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap 60");
        assert_eq!(snap_60.used_last_hour, 60);
        assert_eq!(snap_60.used_last_minute, 0);
        assert_eq!(
            snap_60.next_velocity_slot_unix_ms,
            Some(oldest_ms + 3_600_000)
        );
        assert_eq!(snap_60.velocity_capped_window.as_deref(), Some("hour"));

        // 2a. Simultaneous minute (6/min) + hour (60/hr) caps: hour expires later -> picks hour.
        let dir2 = tempfile::tempdir().expect("tempdir 2");
        let reg2 = FabricRegistry::open(&dir2.path().join("fabric.sqlite")).expect("open 2");
        let hour_oldest_late = now_ms - 3_500_000 + 345;
        for i in 0..54u64 {
            insert_event(&reg2, "codex_acp", "ok", hour_oldest_late + i * 50_000);
        }
        for j in 0..6u64 {
            insert_event(&reg2, "codex_acp", "ok", now_ms - 10_000 + j * 1_000);
        }
        let snap_hour_wins = reg2
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap hour wins");
        assert_eq!(snap_hour_wins.used_last_hour, 60);
        assert_eq!(snap_hour_wins.used_last_minute, 6);
        assert_eq!(
            snap_hour_wins.next_velocity_slot_unix_ms,
            Some(hour_oldest_late + 3_600_000)
        );
        assert_eq!(
            snap_hour_wins.velocity_capped_window.as_deref(),
            Some("hour")
        );

        // 2b. Simultaneous minute (6/min) + hour (60/hr) caps: minute expires later -> picks minute.
        let dir3 = tempfile::tempdir().expect("tempdir 3");
        let reg3 = FabricRegistry::open(&dir3.path().join("fabric.sqlite")).expect("open 3");
        let hour_oldest_soon = now_ms - 3_590_000 + 250;
        for i in 0..54u64 {
            insert_event(&reg3, "codex_acp", "ok", hour_oldest_soon + i * 50_000);
        }
        let min_oldest = now_ms - 10_000 + 125;
        for j in 0..6u64 {
            insert_event(&reg3, "codex_acp", "ok", min_oldest + j * 1_000);
        }
        let snap_min_wins = reg3
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap min wins");
        assert_eq!(snap_min_wins.used_last_hour, 60);
        assert_eq!(snap_min_wins.used_last_minute, 6);
        assert_eq!(
            snap_min_wins.next_velocity_slot_unix_ms,
            Some(min_oldest + 60_000)
        );
        assert_eq!(
            snap_min_wins.velocity_capped_window.as_deref(),
            Some("minute")
        );

        // 3. Over-cap (62/60 in hour) -> expires at events[2] + 3_600_000.
        let dir4 = tempfile::tempdir().expect("tempdir 4");
        let reg4 = FabricRegistry::open(&dir4.path().join("fabric.sqlite")).expect("open 4");
        let overcap_events: Vec<u64> = (0..62u64)
            .map(|i| now_ms - 3_500_000 + 123 + i * 50_000)
            .collect();
        for &ts in &overcap_events {
            insert_event(&reg4, "codex_acp", "ok", ts);
        }
        let snap_overcap = reg4
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap overcap");
        assert_eq!(snap_overcap.used_last_hour, 62);
        assert_eq!(snap_overcap.used_last_minute, 0);
        assert_eq!(
            snap_overcap.next_velocity_slot_unix_ms,
            Some(overcap_events[2] + 3_600_000)
        );
        assert_eq!(snap_overcap.velocity_capped_window.as_deref(), Some("hour"));

        // 4. Day cap (300/day with 0 in last hour) -> expires at day_oldest + 86_400_000.
        let dir5 = tempfile::tempdir().expect("tempdir 5");
        let reg5 = FabricRegistry::open(&dir5.path().join("fabric.sqlite")).expect("open 5");
        let day_oldest = now_ms - 80_000_000 + 789;
        for i in 0..300u64 {
            insert_event(&reg5, "codex_acp", "ok", day_oldest + i * 250_000);
        }
        let snap_day = reg5
            .surface_safety_snapshot(PoolSurfaceKind::CodexAcp, None, now_ms)
            .expect("snap day");
        assert_eq!(snap_day.used_last_day, 300);
        assert_eq!(snap_day.used_last_hour, 0);
        assert_eq!(snap_day.used_last_minute, 0);
        assert_eq!(
            snap_day.next_velocity_slot_unix_ms,
            Some(day_oldest + 86_400_000)
        );
        assert_eq!(snap_day.velocity_capped_window.as_deref(), Some("day"));
    }

    #[test]
    fn openrouter_http_402_billing_exhaustion_uses_24h_cooldown_and_survives_broker_and_passive_200() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_785_000_000u64;

        let or_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "or-billing",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let fallback_pool = make_test_pool(
            PoolSurfaceKind::PlatformApi,
            "fallback",
            Some("https://api.openai.com/v1"),
            "gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&or_pool).expect("upsert openrouter");
        reg.upsert_pool(&fallback_pool).expect("upsert fallback");

        // Passive HTTP 402 parser also defaults to 24h billing cooldown.
        let passive_402 = parse_passive_quota_observation(402, &BTreeMap::new(), None, now);
        assert_eq!(
            passive_402.health,
            Some(PoolHealthState::Exhausted {
                reset_at_unix: now + BILLING_EXHAUSTION_COOLDOWN_SECS,
            })
        );

        // 1. Live HTTP 402 sets 24h billing exhaustion cooldown (now + 86_400).
        let openrouter_402_msg = "This request requires more credits, or fewer max_tokens. You requested up to 16384 tokens, but can only afford 2666.";
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-billing"),
            &LiveQuotaObservation {
                http_status: Some(402),
                is_hard_quota: true,
                error_summary: Some(openrouter_402_msg.to_owned()),
                ..Default::default()
            },
            now,
        )
        .expect("apply 402");

        let expected_24h = now + BILLING_EXHAUSTION_COOLDOWN_SECS;
        let find_or_win = || {
            reg.list_quota_windows()
                .expect("list quota windows")
                .into_iter()
                .find(|w| w.pool_id == or_pool.pool_id)
                .expect("openrouter quota window")
        };

        let after_402 = find_or_win();
        assert_eq!(
            after_402.health,
            PoolHealthState::Exhausted {
                reset_at_unix: expected_24h,
            }
        );
        assert_eq!(after_402.reset_at_unix, Some(expected_24h));
        assert!((after_402.headroom - 0.0).abs() < f64::EPSILON);

        // 2. Failover broker with resets_at_unix=None MUST NOT clobber 24h down to 3600s.
        let broker = FabricFailoverBroker::new(&reg);
        let next_pools = broker
            .record_quota_exhausted_and_select_next(
                Some(&or_pool.pool_id),
                Some(PoolSurfaceKind::OpenRouterApi),
                None,
                false,
                now + 5,
            )
            .expect("broker failover");
        assert!(next_pools.iter().any(|p| p.pool_id == fallback_pool.pool_id));
        assert!(!next_pools.iter().any(|p| p.pool_id == or_pool.pool_id));

        let after_broker = find_or_win();
        assert_eq!(
            after_broker.health,
            PoolHealthState::Exhausted {
                reset_at_unix: expected_24h,
            }
        );
        assert_eq!(after_broker.reset_at_unix, Some(expected_24h));

        // 3. Passive HTTP 200 /api/v1/key probe at now + 3_601 (past 1h) MUST NOT clear 24h billing exhaustion.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-billing"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(0.95),
                remaining_units: Some(0.25),
                total_units: Some(5.0),
                latency_ms: None,
                ..Default::default()
            },
            now + 3_601,
        )
        .expect("apply passive 200 probe");

        let after_passive = find_or_win();
        assert_eq!(
            after_passive.health,
            PoolHealthState::Exhausted {
                reset_at_unix: expected_24h,
            }
        );
        assert!((after_passive.headroom - 0.0).abs() < f64::EPSILON);

        // 4. clear_surface_circuit_breaker recovers immediately.
        assert!(reg
            .clear_surface_circuit_breaker("openrouter_api")
            .expect("clear breaker"));
        let after_clear = find_or_win();
        assert_eq!(after_clear.health, PoolHealthState::Healthy);
        assert_eq!(after_clear.reset_at_unix, None);

        // 5. record_surface_outcome_at with OpenRouter "can only afford 2666" text and NO http_status sets now + 86_400.
        assert!(is_billing_exhaustion_error(
            None,
            Some("You requested up to 16384 tokens, but can only afford 2666.")
        ));
        assert!(!is_billing_exhaustion_error(
            None,
            Some("We can only afford one attempt")
        ));
        assert!(!is_billing_exhaustion_error(
            None,
            Some("stream error\n\nPartial reasoning excerpt: insufficient credits")
        ));

        let t2 = now + 4_000;
        let outcome = reg
            .record_surface_outcome_at(
                "openrouter_api",
                Some(&or_pool.pool_id),
                SurfaceLaneKind::BrainDirectWire,
                Some(openrouter_402_msg),
                None,
                None,
                t2,
            )
            .expect("record outcome");
        assert_eq!(
            outcome,
            SurfaceOutcomeAction::Exhausted {
                reset_at_unix: t2 + BILLING_EXHAUSTION_COOLDOWN_SECS,
            }
        );
        let after_outcome = find_or_win();
        assert_eq!(
            after_outcome.health,
            PoolHealthState::Exhausted {
                reset_at_unix: t2 + BILLING_EXHAUSTION_COOLDOWN_SECS,
            }
        );

        // 6. Genuine live HTTP 200 turn (latency_ms: Some(350.0)) recovers immediately.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-billing"),
            &LiveQuotaObservation {
                http_status: Some(200),
                headroom: Some(0.9),
                remaining_units: Some(90.0),
                total_units: Some(100.0),
                latency_ms: Some(350.0),
                ..Default::default()
            },
            t2 + 30,
        )
        .expect("apply live 200 recovery");
        let after_live_200 = find_or_win();
        assert_eq!(after_live_200.health, PoolHealthState::Healthy);
        assert!((after_live_200.headroom - 0.9).abs() < 1e-6);

        // 7. Failover broker MUST NOT overwrite an open CircuitOpen abuse breaker either.
        let t3 = t2 + 100;
        let cb = reg
            .record_surface_abuse_breaker_at(
                "openrouter_api",
                Some(&or_pool.pool_id),
                "Account suspended due to policy violation",
                t3,
            )
            .expect("trip circuit breaker");
        let _ = broker
            .record_quota_exhausted_and_select_next(
                Some(&or_pool.pool_id),
                Some(PoolSurfaceKind::OpenRouterApi),
                None,
                false,
                t3 + 5,
            )
            .expect("broker during circuit open");
        let after_broker_cb = find_or_win();
        assert!(
            matches!(
                after_broker_cb.health,
                PoolHealthState::CircuitOpen {
                    reset_at_unix,
                    requires_manual_reset: true,
                    ..
                } if reset_at_unix == cb.reset_at_unix
            ),
            "broker must preserve CircuitOpen breaker, got {:?}",
            after_broker_cb.health
        );
    }

    #[test]
    fn effective_headroom_at_lifts_expired_windows_and_preserves_active_and_unbounded_zero() {
        let now = 1_785_000_000u64;
        let pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "acct-hr",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let mk_win = |name: &str, headroom: f64, reset_at_unix: Option<u64>, health: PoolHealthState| {
            QuotaWindow {
                pool_id: pool.pool_id.clone(),
                window_name: name.to_owned(),
                headroom,
                remaining_units: Some(0.0),
                total_units: Some(100.0),
                reset_at_unix,
                server_clock_skew_secs: 0,
                health,
                queue_depth: 0,
                ewma_latency_ms: default_ewma_ms(),
                marginal_usd: 0.0,
                updated_unix: now,
            }
        };

        let expired_exhausted = mk_win(
            "expired_ex",
            0.0,
            Some(now - 10),
            PoolHealthState::Exhausted {
                reset_at_unix: now - 10,
            },
        );
        assert!((expired_exhausted.effective_headroom_at(now) - 0.25).abs() < 1e-9);

        let healthy_past_reset =
            mk_win("past_reset", 0.0, Some(now - 5), PoolHealthState::Healthy);
        assert!((healthy_past_reset.effective_headroom_at(now) - 0.25).abs() < 1e-9);

        let active_exhausted = mk_win(
            "active_ex",
            0.0,
            Some(now + 600),
            PoolHealthState::Exhausted {
                reset_at_unix: now + 600,
            },
        );
        assert!((active_exhausted.effective_headroom_at(now) - 0.0).abs() < 1e-9);

        let healthy_no_reset = mk_win("no_reset", 0.0, None, PoolHealthState::Healthy);
        assert!((healthy_no_reset.effective_headroom_at(now) - 0.0).abs() < 1e-9);

        let nan_win = mk_win("nan", f64::NAN, None, PoolHealthState::Healthy);
        assert!((nan_win.effective_headroom_at(now) - 0.0).abs() < 1e-9);

        let mk_snap = |headroom: Option<f64>, reset_at_unix: Option<u64>, health: PoolHealthState| {
            SurfaceSafetySnapshot {
                surface: PoolSurfaceKind::OpenRouterApi,
                surface_slug: "openrouter_api".to_owned(),
                envelope: SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::OpenRouterApi),
                active_inflight: 0,
                used_last_minute: 0,
                used_last_hour: 0,
                used_last_day: 0,
                last_launch_unix_ms: None,
                spacing_wait_ms: 0,
                health,
                headroom,
                remaining_units: None,
                total_units: None,
                reset_at_unix,
                circuit_breaker: None,
                explicitly_disabled: false,
                next_velocity_slot_unix_ms: None,
                velocity_capped_window: None,
            }
        };
        assert_eq!(
            mk_snap(
                Some(0.0),
                Some(now - 10),
                PoolHealthState::Exhausted {
                    reset_at_unix: now - 10
                }
            )
            .effective_headroom_at(now),
            Some(0.25)
        );
        assert_eq!(
            mk_snap(Some(0.0), Some(now - 1), PoolHealthState::Healthy).effective_headroom_at(now),
            Some(0.25)
        );
        assert_eq!(
            mk_snap(
                Some(0.0),
                Some(now + 600),
                PoolHealthState::Exhausted {
                    reset_at_unix: now + 600
                }
            )
            .effective_headroom_at(now),
            Some(0.0)
        );
        assert_eq!(
            mk_snap(Some(0.0), None, PoolHealthState::Healthy).effective_headroom_at(now),
            Some(0.0)
        );
        assert_eq!(
            mk_snap(None, Some(now - 1), PoolHealthState::Healthy).effective_headroom_at(now),
            None
        );
        assert_eq!(
            mk_snap(Some(f64::NAN), Some(now - 1), PoolHealthState::Healthy)
                .effective_headroom_at(now),
            None
        );

        // `rank_pools_for_needs` routes an expired zero-headroom window via `effective_headroom_at`.
        let req = OrganRoutingRequest {
            needs: vec![ModalityAndToolNeed::FastPersonaAppraisal],
            confidential_workspace: false,
            require_direct_wire: true,
            require_structured_schema: false,
            min_context_tokens: 0,
            min_headroom: 0.05,
            max_queue_depth: None,
            allow_expired_cooldown: true,
        };
        let ranked = rank_pools_for_needs(
            &[PoolCandidate {
                pool: pool.clone(),
                window: healthy_past_reset,
                capability: None,
                is_confidential_safe: true,
            }],
            &req,
            UtilityWeights::default(),
            now,
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].pool_id, pool.pool_id);

        // Multi-window `min_by` in `rank_safe_surfaces`: expired 0.0 (effective 0.25) must NOT beat live 0.10.
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        reg.upsert_pool(&pool).expect("upsert pool");
        reg.upsert_quota_window(&expired_exhausted)
            .expect("upsert expired window");
        reg.upsert_quota_window(&mk_win(
            "live_tight",
            0.10,
            Some(now + 600),
            PoolHealthState::Healthy,
        ))
        .expect("upsert live tight window");
        let safe_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            min_headroom: 0.15,
            ..Default::default()
        };
        let ranked_safe = reg
            .rank_safe_surfaces(&safe_req, UtilityWeights::default(), now * 1000)
            .expect("rank safe");
        assert!(
            ranked_safe.is_empty(),
            "live 0.10 window must remain worst window (< 0.15) rather than being masked by lifted expired 0.0 window"
        );
    }

    #[test]
    fn live_http_503_sets_bounded_cooldown_and_preserves_active_24h_billing_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_785_100_000u64;

        let or_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "acct-503",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let alt_pool = make_test_pool(
            PoolSurfaceKind::PlatformApi,
            "acct-alt",
            Some("https://api.openai.com/v1"),
            "gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&or_pool).expect("upsert or");
        reg.upsert_pool(&alt_pool).expect("upsert alt");

        // 1. Live HTTP 503 maps to bounded Cooldown (10..=30s), NOT permanent Disconnected.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(503),
                error_summary: Some("Service temporarily unavailable".to_owned()),
                ..Default::default()
            },
            now,
        )
        .expect("apply 503");

        let find_win = |pid: &QuotaPoolId| {
            reg.list_quota_windows()
                .expect("list windows")
                .into_iter()
                .find(|w| &w.pool_id == pid)
                .expect("window")
        };

        let after_503 = find_win(&or_pool.pool_id);
        match &after_503.health {
            PoolHealthState::Cooldown { reset_at_unix, .. } => {
                let dur = reset_at_unix.saturating_sub(now);
                assert!(
                    (10..=30).contains(&dur),
                    "expected bounded 10..=30s cooldown, got {dur}s"
                );
                assert!(!after_503.health.is_routable_at(now + 5));
                assert!(after_503.health.is_routable_at(*reset_at_unix));
            }
            other => panic!("expected bounded Cooldown on live HTTP 503, got {other:?}"),
        }

        // 2. Establish 24h billing Exhausted lock, then verify concurrent 503 and 429 do NOT downgrade it.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(402),
                is_hard_quota: true,
                error_summary: Some("Insufficient credits".to_owned()),
                ..Default::default()
            },
            now + 5,
        )
        .expect("apply 402 billing lock");
        let billing_until = now + 5 + BILLING_EXHAUSTION_COOLDOWN_SECS;

        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(503),
                error_summary: Some("HTTP 503 gateway busy".to_owned()),
                ..Default::default()
            },
            now + 10,
        )
        .expect("apply concurrent 503");
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(429),
                retry_after_secs: Some(30),
                ..Default::default()
            },
            now + 12,
        )
        .expect("apply concurrent 429");

        let preserved = find_win(&or_pool.pool_id);
        assert_eq!(
            preserved.health,
            PoolHealthState::Exhausted {
                reset_at_unix: billing_until,
            }
        );
        assert_eq!(preserved.remaining_units, Some(0.0));

        // 3. Genuine live 200 turn without remaining_units clears stale remaining_units=Some(0.0).
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(200),
                latency_ms: Some(300.0),
                ..Default::default()
            },
            now + 20,
        )
        .expect("live 200 recovery");
        let recovered = find_win(&or_pool.pool_id);
        assert_eq!(recovered.health, PoolHealthState::Healthy);
        assert_eq!(recovered.remaining_units, None);
        assert!((recovered.headroom - 1.0).abs() < 1e-6);

        // 4. Broker preserves Unauthenticated on failed pool & skips disabled/circuit-open targets.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("acct-503"),
            &LiveQuotaObservation {
                http_status: Some(401),
                error_summary: Some("Invalid API key".to_owned()),
                ..Default::default()
            },
            now + 30,
        )
        .expect("mark unauthenticated");
        reg.set_surface_enabled("platform_api", false)
            .expect("disable platform_api");

        let broker = FabricFailoverBroker::new(&reg);
        let next = broker
            .record_quota_exhausted_and_select_next(
                Some(&or_pool.pool_id),
                Some(PoolSurfaceKind::OpenRouterApi),
                None,
                false,
                now + 35,
            )
            .expect("broker call");
        assert!(
            next.is_empty(),
            "explicitly disabled surface must be excluded from failover targets"
        );
        assert_eq!(
            find_win(&or_pool.pool_id).health,
            PoolHealthState::Unauthenticated
        );

        // 5. clear_surface_circuit_breaker clears Unauthenticated/Disconnected and stale remaining_units.
        assert!(reg
            .clear_surface_circuit_breaker("openrouter_api")
            .expect("clear unauth"));
        let cleared = find_win(&or_pool.pool_id);
        assert_eq!(cleared.health, PoolHealthState::Healthy);
        assert_eq!(cleared.remaining_units, None);
    }

    #[test]
    fn multi_window_lease_ignores_expired_window_takes_pool_max_and_renew_handle_works() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let reg = FabricRegistry::open(&db_path).expect("open");
        let now = 1_785_200_000u64;
        let now_ms = now * 1000;

        let p1 = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "acct-1",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let p2 = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "acct-2",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let mut disabled_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "acct-disabled",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        disabled_pool.enabled = false;
        reg.upsert_pool(&p1).expect("upsert p1");
        reg.upsert_pool(&p2).expect("upsert p2");
        reg.upsert_pool(&disabled_pool).expect("upsert disabled");

        // Disabled pool has Healthy(1.0) window; enabled pools are blocked.
        reg.upsert_quota_window(&QuotaWindow {
            pool_id: disabled_pool.pool_id.clone(),
            window_name: "primary".to_owned(),
            headroom: 1.0,
            remaining_units: Some(100.0),
            total_units: Some(100.0),
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: now,
        })
        .expect("upsert disabled win");

        // Pool 1 has: expired RateLimited(now - 100), active RateLimited(now + 60), active Exhausted(now + 3600).
        // Effective pool 1 cooldown must skip expired window and take max = now + 3600.
        for (name, health, reset) in [
            (
                "expired_rl",
                PoolHealthState::RateLimited {
                    retry_after_unix: now - 100,
                },
                now - 100,
            ),
            (
                "short_rl",
                PoolHealthState::RateLimited {
                    retry_after_unix: now + 60,
                },
                now + 60,
            ),
            (
                "long_ex",
                PoolHealthState::Exhausted {
                    reset_at_unix: now + 3600,
                },
                now + 3600,
            ),
        ] {
            reg.upsert_quota_window(&QuotaWindow {
                pool_id: p1.pool_id.clone(),
                window_name: name.to_owned(),
                headroom: 0.0,
                remaining_units: Some(0.0),
                total_units: Some(100.0),
                reset_at_unix: Some(reset),
                server_clock_skew_secs: 0,
                health,
                queue_depth: 0,
                ewma_latency_ms: default_ewma_ms(),
                marginal_usd: 0.0,
                updated_unix: now,
            })
            .expect("upsert p1 win");
        }

        // Pool 2 has active RateLimited(now + 120) and Healthy(1.0) on another window.
        // Effective pool 2 cooldown = now + 120, so surface min across pools = now + 120!
        reg.upsert_quota_window(&QuotaWindow {
            pool_id: p2.pool_id.clone(),
            window_name: "rpm".to_owned(),
            headroom: 0.0,
            remaining_units: Some(0.0),
            total_units: Some(100.0),
            reset_at_unix: Some(now + 120),
            server_clock_skew_secs: 0,
            health: PoolHealthState::RateLimited {
                retry_after_unix: now + 120,
            },
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: now,
        })
        .expect("upsert p2 rl");
        reg.upsert_quota_window(&QuotaWindow {
            pool_id: p2.pool_id.clone(),
            window_name: "daily".to_owned(),
            headroom: 1.0,
            remaining_units: Some(100.0),
            total_units: Some(100.0),
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: now,
        })
        .expect("upsert p2 healthy");

        let denied = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::OpenRouterApi,
                SurfaceLaneKind::BrainDirectWire,
                "multi-win",
                60,
                now_ms,
            )
            .expect_err("must deny while both enabled pools have unroutable windows");
        assert!(
            matches!(
                denied,
                SurfaceLeaseDenied::Cooldown {
                    surface: PoolSurfaceKind::OpenRouterApi,
                    reset_at_unix,
                    ..
                } if reset_at_unix == now + 120
            ),
            "expected min(max(p1)=now+3600, max(p2)=now+120) == now+120, got {denied:?}"
        );

        // surface_safety_snapshot must ignore disabled Healthy pool AND reduce p2 to its worst window (RateLimited).
        let snap = reg
            .surface_safety_snapshot(PoolSurfaceKind::OpenRouterApi, None, now_ms)
            .expect("snapshot");
        assert!(!snap.health.is_routable_at(now));

        // SurfaceLeaseRenewHandle extends active lease and returns false once completed.
        let lease = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::LocalLlm,
                SurfaceLaneKind::BrainDirectWire,
                "renew-test",
                30,
                now_ms,
            )
            .expect("acquire local lease");
        let handle = lease.renew_handle();
        assert_eq!(handle.lease_id(), lease.lease_id());
        assert!(handle.heartbeat(120).expect("heartbeat active"));
        lease.complete("ok", Some(200), None);
        assert!(!handle.heartbeat(120).expect("heartbeat completed"));
    }

    #[test]
    fn compact_duration_fractional_days_and_framed_http_status_error_text() {
        assert_eq!(parse_compact_duration_secs("1m2.5s"), Some(63));
        assert_eq!(parse_compact_duration_secs("0.5s"), Some(1));
        assert_eq!(parse_compact_duration_secs("1d"), Some(86_400));
        assert_eq!(parse_compact_duration_secs("1d2h3m4.1s"), Some(93_785));
        assert_eq!(parse_compact_duration_secs("7000ms"), Some(7));
        assert_eq!(parse_compact_duration_secs("1m2"), None);

        // Bare status numbers in unrelated metadata must NOT classify as auth/rate-limit errors.
        assert!(!is_auth_error_text("prompt_bytes=401", None));
        assert!(!is_auth_error_text("exit_status=401", None));
        assert!(!is_auth_error_text("line 403 failed", None));
        assert!(!is_rate_limit_error_text("timeout 429 ms", None));
        assert!(!is_rate_limit_error_text("latency 529 ms", None));

        // Framed HTTP/status tokens MUST match.
        assert!(is_auth_error_text("http 401", None));
        assert!(is_auth_error_text("http/1.1 401 unauthorized", None));
        assert!(is_auth_error_text("status: 403", None));
        assert!(is_auth_error_text("{\"status\":403}", None));
        assert!(is_auth_error_text("403 forbidden", None));
        assert!(is_rate_limit_error_text("http 429", None));
        assert!(is_rate_limit_error_text("{\"status\":429}", None));
        assert!(is_rate_limit_error_text("429 too many requests", None));
        assert!(is_rate_limit_error_text("529 overloaded", None));

        // Zero-limit phrase rejects decimals/multi-digit and matches limit:0 / limit: 0.
        assert!(!is_exhaustion_error_text(
            "rate limit reached, limit: 0.5 req/s",
            Some(429)
        ));
        assert!(is_exhaustion_error_text(
            "quota exceeded, limit:0",
            Some(429)
        ));
        assert!(is_exhaustion_error_text(
            "you exceeded your current quota",
            None
        ));
        assert!(is_exhaustion_error_text(
            "rate limit exceeded: free-models-per-day",
            None
        ));
        assert!(is_exhaustion_error_text("daily free limit reached", None));
        assert!(is_exhaustion_error_text("compute_units_exhausted", None));
    }

    #[test]
    fn apply_live_quota_observation_handles_429_hard_quota_529_zero_remaining_and_invalid_latency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_790_000_000u64;

        let or_pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "or-edge",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&or_pool).expect("upsert openrouter");

        let find_win = || {
            reg.list_quota_windows()
                .expect("list windows")
                .into_iter()
                .find(|w| w.pool_id == or_pool.pool_id)
                .expect("openrouter window")
        };

        // 1. HTTP 429 with exhaustion text (is_hard_quota=false, remaining_units=None) MUST classify
        //    as Exhausted (min_exhaustion_cooldown_secs), NOT short RateLimited!
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-edge"),
            &LiveQuotaObservation {
                http_status: Some(429),
                is_hard_quota: false,
                remaining_units: None,
                error_summary: Some("HTTP 429 insufficient_quota: You exceeded your current quota".to_owned()),
                ..Default::default()
            },
            now,
        )
        .expect("apply 429 hard quota");

        let env = SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::OpenRouterApi);
        let after_429 = find_win();
        let ex_reset = match after_429.health {
            PoolHealthState::Exhausted { reset_at_unix } => reset_at_unix,
            other => panic!("expected Exhausted on 429 insufficient_quota, got {other:?}"),
        };
        assert!(ex_reset >= now + env.min_exhaustion_cooldown_secs);
        assert!((after_429.headroom - 0.0).abs() < f64::EPSILON);
        assert_eq!(after_429.remaining_units, Some(0.0));

        // 2. Non-positive or non-finite latency_ms on HTTP 200 MUST NOT wipe active Exhausted lock.
        for bad_lat in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            reg.apply_live_quota_observation(
                PoolSurfaceKind::OpenRouterApi,
                Some("https://openrouter.ai/api/v1"),
                Some("or-edge"),
                &LiveQuotaObservation {
                    http_status: Some(200),
                    headroom: Some(1.0),
                    remaining_units: Some(100.0),
                    total_units: Some(100.0),
                    latency_ms: Some(bad_lat),
                    ..Default::default()
                },
                now + 20,
            )
            .expect("apply 200 bad latency");
            let w = find_win();
            assert_eq!(
                w.health,
                PoolHealthState::Exhausted {
                    reset_at_unix: ex_reset
                },
                "latency_ms={bad_lat:?} must not clear active exhaustion"
            );
        }

        // 3. Genuine live HTTP 200 (finite positive latency_ms) recovers Exhausted -> Healthy.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-edge"),
            &LiveQuotaObservation {
                http_status: Some(200),
                latency_ms: Some(250.0),
                ..Default::default()
            },
            now + 40,
        )
        .expect("apply live 200 recovery");
        let recovered = find_win();
        assert_eq!(recovered.health, PoolHealthState::Healthy);
        assert!((recovered.headroom - 1.0).abs() < 1e-6);

        // 4. remaining_units == Some(0.0) without total_units or headroom MUST clamp headroom to 0.0.
        reg.apply_live_quota_observation(
            PoolSurfaceKind::OpenRouterApi,
            Some("https://openrouter.ai/api/v1"),
            Some("or-edge"),
            &LiveQuotaObservation {
                http_status: Some(200),
                remaining_units: Some(0.0),
                total_units: None,
                headroom: None,
                ..Default::default()
            },
            now + 50,
        )
        .expect("apply remaining_units=0");
        let zero_rem = find_win();
        assert_eq!(zero_rem.remaining_units, Some(0.0));
        assert!(
            (zero_rem.headroom - 0.0).abs() < f64::EPSILON,
            "remaining_units=0 must clamp headroom to 0.0, got {}",
            zero_rem.headroom
        );

        // 5. HTTP 529 overloaded MUST set RateLimited even when error_summary is None or empty.
        for err_opt in [None, Some(String::new())] {
            reg.clear_surface_circuit_breaker("openrouter_api")
                .expect("reset before 529");
            reg.apply_live_quota_observation(
                PoolSurfaceKind::OpenRouterApi,
                Some("https://openrouter.ai/api/v1"),
                Some("or-edge"),
                &LiveQuotaObservation {
                    http_status: Some(529),
                    error_summary: err_opt,
                    ..Default::default()
                },
                now + 60,
            )
            .expect("apply 529");
            let w529 = find_win();
            match w529.health {
                PoolHealthState::RateLimited { retry_after_unix } => {
                    assert!(retry_after_unix >= now + 60 + env.min_rate_limit_cooldown_secs);
                }
                other => panic!("expected RateLimited on HTTP 529, got {other:?}"),
            }
            assert!((w529.headroom - 0.0).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn select_best_acp_fallback_surface_with_windows_requires_all_windows_routable_and_uses_min_headroom() {
        let now = 1_790_100_000u64;
        let opencode = make_test_pool(
            PoolSurfaceKind::OpenCode,
            "oc-multi",
            None,
            "opencode-default",
            Some("consumer_plan"),
            None,
            now,
        );
        let agy = make_test_pool(
            PoolSurfaceKind::Antigravity,
            "agy-multi",
            None,
            "gemini-4-neon",
            Some("consumer_plan"),
            None,
            now,
        );
        let pools = vec![opencode.clone(), agy.clone()];

        let mk_win = |pool_id: &QuotaPoolId,
                      name: &str,
                      headroom: f64,
                      remaining: Option<f64>,
                      reset: Option<u64>,
                      health: PoolHealthState| {
            QuotaWindow {
                pool_id: pool_id.clone(),
                window_name: name.to_owned(),
                headroom,
                remaining_units: remaining,
                total_units: Some(100.0),
                reset_at_unix: reset,
                server_clock_skew_secs: 0,
                health,
                queue_depth: 0,
                ewma_latency_ms: default_ewma_ms(),
                marginal_usd: 0.0,
                updated_unix: now,
            }
        };

        // 1. OpenCode has rpm=Healthy(1.0) + daily=Exhausted(0.0) -> MUST NOT beat healthy Antigravity!
        let windows_exhausted = vec![
            mk_win(&opencode.pool_id, "rpm", 1.0, Some(100.0), None, PoolHealthState::Healthy),
            mk_win(
                &opencode.pool_id,
                "daily",
                0.0,
                Some(0.0),
                Some(now + 3600),
                PoolHealthState::Exhausted {
                    reset_at_unix: now + 3600,
                },
            ),
            mk_win(&agy.pool_id, "primary", 0.7, Some(70.0), None, PoolHealthState::Healthy),
        ];
        assert_eq!(
            select_best_acp_fallback_surface_with_windows(&pools, &windows_exhausted, false, now),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );

        // 2. OpenCode has rpm=Healthy(1.0) + daily=CircuitOpen -> MUST NOT be selected!
        let windows_breaker = vec![
            mk_win(&opencode.pool_id, "rpm", 1.0, Some(100.0), None, PoolHealthState::Healthy),
            mk_win(
                &opencode.pool_id,
                "daily",
                0.0,
                Some(0.0),
                Some(now + 21_600),
                PoolHealthState::CircuitOpen {
                    tripped_unix: now,
                    reset_at_unix: now + 21_600,
                    trip_count: 1,
                    requires_manual_reset: true,
                    reason: "abuse".to_owned(),
                },
            ),
            mk_win(&agy.pool_id, "primary", 0.5, Some(50.0), None, PoolHealthState::Healthy),
        ];
        assert_eq!(
            select_best_acp_fallback_surface_with_windows(&pools, &windows_breaker, false, now),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );

        // 3. OpenCode has rpm=Healthy(0.95) + daily=Healthy(0.15) -> binding min headroom is 0.15 < agy 0.60!
        let windows_min_hr = vec![
            mk_win(&opencode.pool_id, "rpm", 0.95, Some(95.0), None, PoolHealthState::Healthy),
            mk_win(&opencode.pool_id, "daily", 0.15, Some(15.0), None, PoolHealthState::Healthy),
            mk_win(&agy.pool_id, "primary", 0.60, Some(60.0), None, PoolHealthState::Healthy),
        ];
        assert_eq!(
            select_best_acp_fallback_surface_with_windows(&pools, &windows_min_hr, false, now),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );

        // 4. OpenCode has Healthy window with 0 remaining until future reset -> excluded!
        let windows_future_zero = vec![
            mk_win(&opencode.pool_id, "rpm", 1.0, Some(100.0), None, PoolHealthState::Healthy),
            mk_win(
                &opencode.pool_id,
                "daily",
                0.0,
                Some(0.0),
                Some(now + 600),
                PoolHealthState::Healthy,
            ),
            mk_win(&agy.pool_id, "primary", 0.40, Some(40.0), None, PoolHealthState::Healthy),
        ];
        assert_eq!(
            select_best_acp_fallback_surface_with_windows(&pools, &windows_future_zero, false, now),
            Some((PoolSurfaceKind::Antigravity, Some("gemini-4-neon".to_owned())))
        );
    }

    #[test]
    fn parse_passive_quota_observation_rejects_non_finite_and_isolates_request_vs_token_buckets() {
        let now = 1_790_200_000u64;

        // 1. NaN / Inf / negative header values are rejected cleanly.
        let mut bad_hdrs = BTreeMap::new();
        bad_hdrs.insert("x-ratelimit-remaining-requests".to_owned(), "NaN".to_owned());
        bad_hdrs.insert("x-ratelimit-limit-requests".to_owned(), "inf".to_owned());
        bad_hdrs.insert("x-ratelimit-remaining-tokens".to_owned(), "-5".to_owned());
        bad_hdrs.insert("x-ratelimit-limit-tokens".to_owned(), "-inf".to_owned());
        let obs_bad = parse_passive_quota_observation(200, &bad_hdrs, None, now);
        assert_eq!(obs_bad.remaining_units, None);
        assert_eq!(obs_bad.total_units, None);
        assert_eq!(obs_bad.headroom, None);

        // 2. Mismatched remaining-requests + limit-tokens MUST NOT cross-contaminate headroom.
        let mut mismatch_hdrs = BTreeMap::new();
        mismatch_hdrs.insert("x-ratelimit-remaining-requests".to_owned(), "10".to_owned());
        mismatch_hdrs.insert("x-ratelimit-limit-tokens".to_owned(), "40000".to_owned());
        let obs_mismatch = parse_passive_quota_observation(200, &mismatch_hdrs, None, now);
        assert_eq!(obs_mismatch.headroom, None);
        assert_eq!(obs_mismatch.remaining_units, Some(10.0));
        assert_eq!(obs_mismatch.total_units, None);

        // 3. Dual-bucket 429 (requests=99/100, tokens=0/40000): picks binding exhausted token bucket!
        let mut dual_hdrs = BTreeMap::new();
        dual_hdrs.insert("x-ratelimit-remaining-requests".to_owned(), "99".to_owned());
        dual_hdrs.insert("x-ratelimit-limit-requests".to_owned(), "100".to_owned());
        dual_hdrs.insert("x-ratelimit-reset-requests".to_owned(), "2s".to_owned());
        dual_hdrs.insert("x-ratelimit-remaining-tokens".to_owned(), "0".to_owned());
        dual_hdrs.insert("x-ratelimit-limit-tokens".to_owned(), "40000".to_owned());
        dual_hdrs.insert("x-ratelimit-reset-tokens".to_owned(), "60s".to_owned());
        let obs_dual = parse_passive_quota_observation(429, &dual_hdrs, None, now);
        assert_eq!(obs_dual.headroom, Some(0.0));
        assert_eq!(obs_dual.remaining_units, Some(0.0));
        assert_eq!(obs_dual.total_units, Some(40_000.0));
        assert_eq!(obs_dual.reset_at_unix, Some(now + 60));
        assert_eq!(
            obs_dual.health,
            Some(PoolHealthState::Exhausted {
                reset_at_unix: now + 60
            })
        );

        // 4. HTTP 529 overloaded without body maps to RateLimited.
        let obs_529 = parse_passive_quota_observation(529, &BTreeMap::new(), None, now);
        assert_eq!(
            obs_529.health,
            Some(PoolHealthState::RateLimited {
                retry_after_unix: now + 60
            })
        );
    }

    #[test]
    fn days_from_civil_date_parsers_and_sql_u64_bindings_guard_overflow_and_invalid_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert!(days_from_civil(2024, 2, 29).is_some());
        assert!(days_from_civil(2000, 2, 29).is_some());
        assert_eq!(days_from_civil(2026, 2, 29), None);
        assert_eq!(days_from_civil(1900, 2, 29), None);
        assert_eq!(days_from_civil(2026, 2, 31), None);
        assert_eq!(days_from_civil(2026, 4, 31), None);
        assert_eq!(days_from_civil(0, 1, 1), None);
        assert_eq!(days_from_civil(10_000, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);

        assert_eq!(parse_rfc3339_unix("9999999999999999-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix("-9223372036854775808-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix("2026-02-31T00:00:00Z"), None);
        assert_eq!(
            parse_imf_fixdate_unix("Sun, 01 Jan 9999999999999999 00:00:00 GMT"),
            None
        );
        assert_eq!(
            parse_imf_fixdate_unix("Sun, 01 Jan -9223372036854775808 00:00:00 GMT"),
            None
        );
        assert_eq!(
            parse_imf_fixdate_unix("Mon, 31 Feb 2026 12:00:00 GMT"),
            None
        );

        // Extreme clock skew subtraction must not overflow.
        let mut date_hdrs = BTreeMap::new();
        date_hdrs.insert(
            "Date".to_owned(),
            "Mon, 21 Dec 2026 19:37:47 GMT".to_owned(),
        );
        let skew_obs = parse_passive_quota_observation(200, &date_hdrs, None, u64::MAX);
        assert_eq!(skew_obs.server_clock_skew_secs, i64::MAX);

        // Saturated u64::MAX reset_at_unix must clamp to i64::MAX in SQLite (NEVER wrap to -1 / 0!).
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let pool = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "overflow-check",
            None,
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            1_790_000_000,
        );
        reg.upsert_pool(&pool).expect("upsert pool");
        reg.upsert_quota_window(&QuotaWindow {
            pool_id: pool.pool_id.clone(),
            window_name: "openrouter_api".to_owned(),
            headroom: 0.0,
            remaining_units: Some(0.0),
            total_units: None,
            reset_at_unix: Some(u64::MAX),
            server_clock_skew_secs: 0,
            health: PoolHealthState::Exhausted {
                reset_at_unix: u64::MAX,
            },
            queue_depth: 0,
            ewma_latency_ms: default_ewma_ms(),
            marginal_usd: 0.0,
            updated_unix: u64::MAX,
        })
        .expect("upsert extreme window");

        let persisted = reg
            .list_quota_windows()
            .expect("list windows")
            .into_iter()
            .find(|w| w.pool_id == pool.pool_id)
            .expect("window");
        assert_eq!(persisted.reset_at_unix, Some(i64::MAX as u64));
        assert_eq!(persisted.updated_unix, i64::MAX as u64);
    }

    #[test]
    fn disabled_pool_surface_denies_leases_and_failover_broker_enforces_strict_zero_retention_and_preserves_locks() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_strat = ScopedEnv::unset("AI_PERSONAS_ROUTING_STRATEGY");

        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_790_300_000u64;
        let now_ms = now * 1000;

        // 1. surface_preferences.enabled = 1 + all enrolled pools enabled = 0 -> MUST deny lease!
        reg.set_surface_enabled("openrouter_api", true)
            .expect("enable preference");
        let mut disabled_or = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "or-disabled",
            Some("https://openrouter.ai/api/v1"),
            "openai/gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        disabled_or.enabled = false;
        reg.upsert_pool(&disabled_or).expect("upsert disabled pool");

        let lease_err = reg
            .try_acquire_surface_lease_at(
                PoolSurfaceKind::OpenRouterApi,
                SurfaceLaneKind::BrainDirectWire,
                "must-deny",
                60,
                now_ms,
            )
            .expect_err("disabled-pool surface must deny lease");
        assert_eq!(
            lease_err,
            SurfaceLeaseDenied::Disabled {
                surface: PoolSurfaceKind::OpenRouterApi
            }
        );
        let snap = reg
            .surface_safety_snapshot(PoolSurfaceKind::OpenRouterApi, None, now_ms)
            .expect("snapshot");
        assert!(snap.explicitly_disabled);

        // 2. FabricFailoverBroker enforces StrictZeroRetention, min cooldowns, and preserves active locks.
        let codex = make_test_pool(
            PoolSurfaceKind::ChatgptCodexResponses,
            "codex-1",
            None,
            "gpt-5.4",
            Some("consumer_plan"),
            None,
            now,
        );
        let platform = make_test_pool(
            PoolSurfaceKind::PlatformApi,
            "plat-1",
            None,
            "gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        let local = make_test_pool(
            PoolSurfaceKind::LocalLlm,
            "local-1",
            None,
            "qwen3-32b",
            Some("self_hosted_private"),
            None,
            now,
        );
        for p in [&codex, &platform, &local] {
            reg.upsert_pool(p).expect("upsert pool");
        }

        reg.set_routing_strategy(RoutingStrategy::StrictZeroRetention)
            .expect("set strict zero retention");

        let broker = FabricFailoverBroker::new(&reg);
        // Even with confidential_workspace == false, StrictZeroRetention MUST exclude ConsumerPlan (codex).
        // Also tiny resets_at_unix (now + 5) MUST clamp to PlatformApi's min_exhaustion_cooldown_secs (1800s).
        let next = broker
            .record_quota_exhausted_and_select_next(
                Some(&platform.pool_id),
                Some(PoolSurfaceKind::PlatformApi),
                Some(now + 5),
                false,
                now,
            )
            .expect("broker exhausted under strict");
        let next_ids: Vec<&QuotaPoolId> = next.iter().map(|p| &p.pool_id).collect();
        assert_eq!(next_ids, vec![&local.pool_id]);
        assert!(!next_ids.contains(&&codex.pool_id));

        let plat_win = reg
            .list_quota_windows()
            .expect("list")
            .into_iter()
            .find(|w| w.pool_id == platform.pool_id)
            .expect("platform win");
        let plat_min_ex =
            SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::PlatformApi)
                .min_exhaustion_cooldown_secs;
        assert_eq!(
            plat_win.health,
            PoolHealthState::Exhausted {
                reset_at_unix: now + plat_min_ex
            }
        );

        // record_429_and_select_next MUST preserve existing Exhausted (1800s) instead of downgrading to 30s,
        // AND honor StrictZeroRetention (excluding codex)!
        let candidates: Vec<PoolCandidate> = [&platform, &codex, &local]
            .into_iter()
            .map(|p| PoolCandidate {
                pool: p.clone(),
                window: QuotaWindow {
                    pool_id: p.pool_id.clone(),
                    window_name: p.surface.clone(),
                    headroom: 1.0,
                    remaining_units: None,
                    total_units: None,
                    reset_at_unix: None,
                    server_clock_skew_secs: 0,
                    health: PoolHealthState::Healthy,
                    queue_depth: 0,
                    ewma_latency_ms: default_ewma_ms(),
                    marginal_usd: 0.0,
                    updated_unix: now,
                },
                capability: None,
                is_confidential_safe: effective_privacy_tier(p)
                    .is_some_and(PrivacyTier::is_confidential_safe),
            })
            .collect();
        let chosen = broker
            .record_429_and_select_next(
                &platform.pool_id,
                5,
                &candidates,
                &OrganRoutingRequest::default(),
                now + 10,
            )
            .expect("record 429")
            .expect("should pick local");
        assert_eq!(chosen.pool_id, local.pool_id);

        let plat_after_429 = reg
            .list_quota_windows()
            .expect("list after 429")
            .into_iter()
            .find(|w| w.pool_id == platform.pool_id)
            .expect("platform win after 429");
        assert_eq!(
            plat_after_429.health,
            PoolHealthState::Exhausted {
                reset_at_unix: now + plat_min_ex
            },
            "record_429_and_select_next must not downgrade active Exhausted lock"
        );

        // Fresh 429 on local MUST zero headroom and enforce min_rate_limit_cooldown_secs.
        let _ = broker
            .record_429_and_select_next(
                &local.pool_id,
                1,
                &candidates,
                &OrganRoutingRequest::default(),
                now + 15,
            )
            .expect("record 429 local");
        let local_win = reg
            .list_quota_windows()
            .expect("list local")
            .into_iter()
            .find(|w| w.pool_id == local.pool_id)
            .expect("local win");
        let local_min_rl =
            SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::LocalLlm)
                .min_rate_limit_cooldown_secs;
        assert_eq!(
            local_win.health,
            PoolHealthState::RateLimited {
                retry_after_unix: now + 15 + local_min_rl
            }
        );
        assert!((local_win.headroom - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn fabric_registry_open_user_version_fast_path_indices_and_pure_read_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let now = 1_790_400_000u64;

        {
            let reg = FabricRegistry::open(&db_path).expect("open 1");
            let user_version: i32 = reg
                .db
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("read user_version");
            assert_eq!(user_version, FABRIC_SCHEMA_USER_VERSION);

            let has_non_telemetry_idx: i64 = reg
                .db
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type='index' AND name='idx_surface_usage_events_non_telemetry'",
                    [],
                    |r| r.get(0),
                )
                .expect("check non_telemetry index");
            assert_eq!(has_non_telemetry_idx, 1);

            let has_probed_idx: i64 = reg
                .db
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type='index' AND name='idx_probed_capabilities_model_probed'",
                    [],
                    |r| r.get(0),
                )
                .expect("check probed_capabilities index");
            assert_eq!(has_probed_idx, 1);

            let pool = make_test_pool(
                PoolSurfaceKind::OpenRouterApi,
                "ro-check",
                Some("https://openrouter.ai/api/v1"),
                "shared-model",
                Some("paid_api_zero_retention"),
                None,
                now,
            );
            reg.upsert_pool(&pool).expect("upsert pool");

            // Insert a small-context capability for a DIFFERENT local endpoint serving "shared-model":
            // must NOT pollute the OpenRouter cloud endpoint!
            let mut hasher = Sha256::new();
            hasher.update(b"http://127.0.0.1:18080/v1");
            let local_ep_hash = hex::encode(hasher.finalize());
            reg.upsert_probed_capability(&ProbedCapability {
                wire_profile_id: "local".to_owned(),
                endpoint_sha256: local_ep_hash,
                model_id: "shared-model".to_owned(),
                structured_output_mode: StructuredOutputMode::JsonObjectOnly,
                context_window: Some(4096),
                max_output_tokens: Some(1024),
                supports_thinking: false,
                supports_vision: false,
                is_llama_cpp: true,
                probed_unix: now,
            })
            .expect("upsert local cap");
        }

        // Reopen (hits PRAGMA user_version fast-path) and enforce PRAGMA query_only = ON
        // to prove surface_safety_snapshot and list_surface_safety execute ZERO writes!
        let ro_reg = FabricRegistry::open(&db_path).expect("reopen");
        let uv2: i32 = ro_reg
            .db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("read uv2");
        assert_eq!(uv2, FABRIC_SCHEMA_USER_VERSION);

        ro_reg
            .db
            .execute_batch("PRAGMA query_only = ON;")
            .expect("enable query_only");

        let snap = ro_reg
            .surface_safety_snapshot(PoolSurfaceKind::OpenRouterApi, None, now * 1000)
            .expect("pure-read surface_safety_snapshot must succeed under query_only");
        assert_eq!(snap.surface, PoolSurfaceKind::OpenRouterApi);

        let all = ro_reg
            .list_surface_safety(now * 1000)
            .expect("pure-read list_surface_safety must succeed under query_only");
        assert!(!all.is_empty());

        // Endpoint-scoped capability lookup prevents local 4k context from excluding cloud pool.
        let req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            min_context_tokens: 128_000,
            ..Default::default()
        };
        let ranked = ro_reg
            .rank_safe_surfaces(&req, UtilityWeights::default(), now * 1000)
            .expect("rank safe under query_only");
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].surface, PoolSurfaceKind::OpenRouterApi);
    }

    #[test]
    fn nan_min_headroom_and_weights_never_panic_or_corrupt_routing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_790_500_000u64;

        let p1 = make_test_pool(
            PoolSurfaceKind::LocalLlm,
            "nan-1",
            None,
            "qwen3",
            Some("self_hosted_private"),
            None,
            now,
        );
        let p2 = make_test_pool(
            PoolSurfaceKind::OpenRouterApi,
            "nan-2",
            None,
            "gpt-5.4",
            Some("paid_api_zero_retention"),
            None,
            now,
        );
        reg.upsert_pool(&p1).expect("upsert p1");
        reg.upsert_pool(&p2).expect("upsert p2");

        let nan_weights = UtilityWeights {
            w_cost: f64::NAN,
            w_head: f64::INFINITY,
            w_queue: f64::NEG_INFINITY,
            w_lat: f64::NAN,
            l_ref_ms: f64::NAN,
        };
        let candidates: Vec<PoolCandidate> = [&p1, &p2]
            .into_iter()
            .map(|p| PoolCandidate {
                pool: p.clone(),
                window: QuotaWindow {
                    pool_id: p.pool_id.clone(),
                    window_name: p.surface.clone(),
                    headroom: f64::NAN,
                    remaining_units: None,
                    total_units: None,
                    reset_at_unix: None,
                    server_clock_skew_secs: 0,
                    health: PoolHealthState::Healthy,
                    queue_depth: 0,
                    ewma_latency_ms: f64::NAN,
                    marginal_usd: f64::NAN,
                    updated_unix: now,
                },
                capability: None,
                is_confidential_safe: true,
            })
            .collect();

        let ranked_basic = rank_pools(&candidates, &RoutingRequirements::default(), nan_weights, now);
        assert_eq!(ranked_basic.len(), 2);
        assert!(ranked_basic.iter().all(|s| s.utility.is_finite()));

        let organ_req = OrganRoutingRequest {
            min_headroom: f64::NAN,
            ..Default::default()
        };
        let ranked_organs = rank_pools_for_needs(&candidates, &organ_req, nan_weights, now);
        assert_eq!(ranked_organs.len(), 2);
        assert!(ranked_organs.iter().all(|s| s.utility.is_finite()));

        let safe_req = SafeSurfaceRequest {
            lane_kind: SurfaceLaneKind::BrainDirectWire,
            min_headroom: f64::NAN,
            ..Default::default()
        };
        let ranked_safe = reg
            .rank_safe_surfaces(&safe_req, nan_weights, now * 1000)
            .expect("rank safe with NaN");
        assert_eq!(ranked_safe.len(), 2);
        assert!(ranked_safe.iter().all(|s| s.effective_score.is_finite()));

        let port_req = WorkcellPortfolioRequest {
            min_headroom: f64::NAN,
            ..Default::default()
        };
        let planned = reg
            .plan_workcell_portfolio_at(&port_req, nan_weights, now * 1000)
            .expect("plan portfolio with NaN");
        assert_eq!(planned.len(), 2);
        assert!(planned.iter().all(|c| c.spread_adjusted_score.is_finite()));
    }

    #[test]
    fn http_403_abuse_tightening_and_secret_redaction_in_persisted_fabric_details() {
        // Ordinary API 403 configuration/permission errors must NOT trip 6h manual abuse breaker.
        for ordinary in [
            "Generative Language API has not been used in project 123 or it is disabled.",
            "API key has IP restrictions",
            "Billing is disabled for this project",
            "Signature verification failed",
            "Model access restricted for this tier",
        ] {
            assert_eq!(
                detect_abuse_or_tos_signal(Some(403), ordinary),
                None,
                "ordinary 403 must not trip abuse breaker: {ordinary}"
            );
        }

        // Genuine account/user/org restriction 403s still trip the breaker.
        for abuse in [
            "Forbidden: user banned",
            "Forbidden: organization restricted from access",
            "Forbidden: phone verification required",
            "Forbidden: user account locked",
        ] {
            assert!(
                detect_abuse_or_tos_signal(Some(403), abuse).is_some(),
                "real account restriction 403 must trip breaker: {abuse}"
            );
        }

        // Persisted error details in fabric.sqlite MUST redact echoed secrets.
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = FabricRegistry::open(&dir.path().join("fabric.sqlite")).expect("open");
        let now = 1_790_600_000u64;
        let fake_secret = "sk-proj-abc1234567890defghijklmnopqrstuvwxyz9999";

        let action = reg
            .record_surface_outcome_at(
                "gemini_api_credits",
                None,
                SurfaceLaneKind::BrainDirectWire,
                Some("Generative Language API is disabled"),
                None,
                Some(403),
                now,
            )
            .expect("record ordinary 403");
        assert_eq!(action, SurfaceOutcomeAction::Unauthenticated);

        let cb = reg
            .record_surface_abuse_breaker_at(
                "openrouter_api",
                None,
                &format!("Account suspended while sending Authorization: Bearer {fake_secret}"),
                now,
            )
            .expect("trip breaker with secret in text");
        assert!(!cb.reason.contains(fake_secret));

        let persisted_detail: String = reg
            .db
            .query_row(
                "SELECT COALESCE(detail, '') FROM surface_usage_events
                 WHERE surface='openrouter_api' ORDER BY event_id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("read persisted detail");
        assert!(!persisted_detail.contains(fake_secret));
    }

    #[test]
    fn toml_manifest_parser_edge_cases_and_concurrent_sqlite_atomicity() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _c_cool = ScopedEnv::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _c_hr = ScopedEnv::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _c_day = ScopedEnv::unset("AI_PERSONAS_BROWSER_DAILY_CAP");
        let _c_preset = ScopedEnv::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");

        // 1. Escaped backslashes, commas in model array, and unknown [section] isolation.
        let valid_toml = r#"
manifest_id = "edge-cluster"
vendor = "compute"
surface = "remote"
label = "Cluster \\ \"Quoted\" \nLine2"
endpoint = "https://edge.example.com/v1"
models = ["qwen3,fp8", "deepseek-r1"]
privacy_tier = "self_hosted_private"
enabled = true

[headers]
X-Mode = "fast"

[extra_metadata]
endpoint = "https://evil.example.com/v1"
privacy_tier = "consumer_plan"
enabled = false
"#;
        let parsed = parse_manifest_toml(valid_toml, "edge.toml").expect("parse valid edge toml");
        assert_eq!(parsed.label, "Cluster \\ \"Quoted\" \nLine2");
        assert_eq!(parsed.models, vec!["qwen3,fp8", "deepseek-r1"]);
        assert_eq!(parsed.endpoint, "https://edge.example.com/v1");
        assert_eq!(parsed.privacy_tier, PrivacyTier::SelfHostedPrivate);
        assert!(parsed.enabled);
        assert_eq!(
            parsed.headers.get("X-Mode").map(String::as_str),
            Some("fast")
        );
        parsed.validate().expect("validate edge manifest");

        // 2. Invalid boolean and invalid endpoint scheme rejected cleanly.
        let bad_bool = valid_toml.replace("enabled = true", "enabled = FALSE");
        assert!(parse_manifest_toml(&bad_bool, "bad_bool.toml").is_err());

        let mut bad_ep = parsed.clone();
        bad_ep.endpoint = "file:///etc/passwd".to_owned();
        assert!(bad_ep.validate().is_err());

        let mut ws_ep = parsed;
        ws_ep.endpoint = "https://edge.example.com/v1\nX-Inject: 1".to_owned();
        assert!(ws_ep.validate().is_err());

        // 3. Concurrent abuse breaker trips across connections preserve atomic escalation (trip_count == 2).
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("fabric.sqlite");
        let _init = FabricRegistry::open(&db_path).expect("init db");
        let now = 1_790_700_000u64;

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for idx in 0..2u64 {
            let p = db_path.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let reg = FabricRegistry::open(&p).expect("open thread reg");
                b.wait();
                reg.record_surface_abuse_breaker_at(
                    "gemini_web_tasks",
                    None,
                    &format!("reCAPTCHA challenge #{idx}"),
                    now + idx,
                )
                .expect("trip breaker")
            }));
        }
        for h in handles {
            let _ = h.join().expect("join breaker thread");
        }
        let check_reg = FabricRegistry::open(&db_path).expect("reopen check");
        let cb = check_reg
            .active_surface_circuit_breaker("gemini_web_tasks", now + 10)
            .expect("read cb")
            .expect("active cb");
        assert_eq!(
            cb.trip_count, 2,
            "concurrent abuse trips must atomically escalate to trip_count=2 (12h)"
        );

        // 4. Concurrent browser lease race enforces immutable max_concurrent = 1.
        check_reg
            .clear_surface_circuit_breaker("gemini_web_tasks")
            .expect("clear breaker");
        let lease_barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let mut lease_handles = Vec::new();
        let launch_ms = (now + 100) * 1000;
        for idx in 0..4usize {
            let p = db_path.clone();
            let b = lease_barrier.clone();
            lease_handles.push(std::thread::spawn(move || {
                let reg = FabricRegistry::open(&p).expect("open lease thread");
                b.wait();
                let res = reg.try_acquire_surface_lease_at(
                    PoolSurfaceKind::GeminiWebTasks,
                    SurfaceLaneKind::WorkcellBrowser,
                    &format!("race-{idx}"),
                    60,
                    launch_ms,
                );
                let ok = res.is_ok();
                // Keep any acquired guard alive briefly across the race, then drop.
                std::thread::sleep(std::time::Duration::from_millis(25));
                drop(res);
                ok
            }));
        }
        let wins: usize = lease_handles
            .into_iter()
            .filter_map(|h| h.join().expect("join lease thread").then_some(()))
            .count();
        assert_eq!(
            wins, 1,
            "immutable Browser ACP max_concurrent=1 must admit strictly 1 concurrent winner"
        );
    }
}
