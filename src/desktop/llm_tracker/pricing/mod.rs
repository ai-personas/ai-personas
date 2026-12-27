//! Market pricing resolution, billing-mode classification, and self-hosted /
//! subscription / free-tier hypothetical economics calculations.
//!
//! Every computed dollar figure carries an explicit provenance (`RateSource`) so
//! measured billed charges, live catalogue rates, inferred market equivalents,
//! and user-configured compute/credit settings are never conflated.
mod catalog;

use crate::desktop::providers::CatalogModelPrice;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    PayPerToken,
    FreeApi,
    SubscriptionOAuth,
    LocalSelfHosted,
    CloudSelfHosted,
    #[serde(rename = "colab_compute")]
    ColabCompute,
}

impl BillingMode {
    pub const ALL: [Self; 6] = [
        Self::PayPerToken,
        Self::FreeApi,
        Self::SubscriptionOAuth,
        Self::LocalSelfHosted,
        Self::CloudSelfHosted,
        Self::ColabCompute,
    ];

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::PayPerToken => "PAID API",
            Self::FreeApi => "FREE API",
            Self::SubscriptionOAuth => "OAUTH SUB",
            Self::LocalSelfHosted => "LOCAL",
            Self::CloudSelfHosted => "CLOUD GPU",
            Self::ColabCompute => "COLAB CU",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PayPerToken => "Pay-per-token API",
            Self::FreeApi => "Free API tier",
            Self::SubscriptionOAuth => "Subscription / OAuth",
            Self::LocalSelfHosted => "Local self-hosted LLM",
            Self::CloudSelfHosted => "Cloud GPU self-hosted",
            Self::ColabCompute => "Colab Compute Units",
        }
    }
}

/// USD per 1,000,000 tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateCard {
    pub input_per_m: f64,
    pub cached_read_per_m: f64,
    #[serde(default)]
    pub cache_write_per_m: f64,
    /// Optional extended 1-hour prompt-cache write rate (e.g. Anthropic 2× input).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_per_m: Option<f64>,
    pub output_per_m: f64,
    #[serde(default)]
    pub label: String,
}

impl Default for RateCard {
    fn default() -> Self {
        Self {
            input_per_m: 0.50,
            cached_read_per_m: 0.125,
            cache_write_per_m: 0.625,
            cache_write_1h_per_m: None,
            output_per_m: 2.00,
            label: "Mid-tier API benchmark".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateSource {
    UserCustom,
    LiveCatalog,
    LiveCatalogPaidCounterpart,
    BuiltinFamily,
    DefaultBenchmark,
}

impl RateSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::UserCustom => "Custom rate",
            Self::LiveCatalog => "Live catalog",
            Self::LiveCatalogPaidCounterpart => "Paid tier catalog",
            Self::BuiltinFamily => "Market family est.",
            Self::DefaultBenchmark => "Fallback benchmark",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedRate {
    pub rate: RateCard,
    pub source: RateSource,
    pub matched_id: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TokenCostBreakdown {
    pub market_equiv_usd: f64,
    pub uncached_equiv_usd: f64,
    /// Exact signed net cache savings: always equals `uncached_equiv_usd - market_equiv_usd`.
    /// May be negative on cold cache-write turns where the write surcharge exceeds read discounts.
    pub net_cache_savings_usd: f64,
    /// Gross savings from cached prompt reads (`cached * (input_rate - cached_read_rate)`).
    pub gross_cache_read_savings_usd: f64,
    /// Surcharge from cache writes above base input rate (`writes * (write_rate - input_rate)`).
    pub cache_write_surcharge_usd: f64,
}

/// Compute market-equivalent token cost supporting both standard (5m) and extended (1h) cache writes.
pub fn compute_token_cost_tiered(
    input_tokens: u64,
    cached_read_tokens: u64,
    cache_write_5m_tokens: u64,
    cache_write_1h_tokens: u64,
    output_tokens: u64,
    rate: &RateCard,
) -> TokenCostBreakdown {
    let cached = cached_read_tokens.min(input_tokens);
    let rem_after_cached = input_tokens.saturating_sub(cached);
    let writes_1h = cache_write_1h_tokens.min(rem_after_cached);
    let writes_5m = cache_write_5m_tokens.min(rem_after_cached.saturating_sub(writes_1h));
    let fresh_input = rem_after_cached
        .saturating_sub(writes_1h)
        .saturating_sub(writes_5m);
    let write_5m_rate = if rate.cache_write_per_m > 0.0 {
        rate.cache_write_per_m
    } else {
        rate.input_per_m
    };
    let write_1h_rate = rate
        .cache_write_1h_per_m
        .filter(|&r| r > 0.0)
        .unwrap_or(write_5m_rate);

    let uncached_equiv_usd = ((input_tokens as f64) * rate.input_per_m
        + (output_tokens as f64) * rate.output_per_m)
        / 1_000_000.0;
    let market_equiv_usd = ((fresh_input as f64) * rate.input_per_m
        + (cached as f64) * rate.cached_read_per_m
        + (writes_5m as f64) * write_5m_rate
        + (writes_1h as f64) * write_1h_rate
        + (output_tokens as f64) * rate.output_per_m)
        / 1_000_000.0;
    let gross_cache_read_savings_usd =
        ((cached as f64) * (rate.input_per_m - rate.cached_read_per_m)) / 1_000_000.0;
    let cache_write_surcharge_usd = ((writes_5m as f64) * (write_5m_rate - rate.input_per_m)
        + (writes_1h as f64) * (write_1h_rate - rate.input_per_m))
        / 1_000_000.0;
    let net_cache_savings_usd = uncached_equiv_usd - market_equiv_usd;

    TokenCostBreakdown {
        market_equiv_usd,
        uncached_equiv_usd,
        net_cache_savings_usd,
        gross_cache_read_savings_usd,
        cache_write_surcharge_usd,
    }
}

/// Persisted live-retrieved plan & funding snapshot for an account in a specific billing month (`YYYY-MM`).
/// Never guessed or fabricated — only recorded when actually retrieved from the provider API / Codex CLI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountPlanSnapshot {
    /// Canonical provider family key (e.g. "chatgpt_oauth", "openrouter").
    pub provider_kind: String,
    /// One-way SHA-256 credential fingerprint(s) matching telemetry `account_sha256` (zero secrets).
    /// Ensures multi-account users on the same provider never mix plans across distinct accounts.
    #[serde(default)]
    pub account_hashes: Vec<String>,
    /// Non-secret account identity retrieved live (e.g. email or safe masked key label `"sk-or-v1-abc...xyz"`).
    #[serde(default)]
    pub account_identity: Option<String>,
    /// Raw live plan identifier returned by the provider (e.g. "free", "plus", "pro", "team", "openrouter_free", "openrouter_paid").
    pub plan_slug: String,
    /// Human-readable plan label (e.g. "ChatGPT Free", "ChatGPT Pro", "OpenRouter Free Tier").
    pub plan_label: String,
    /// Published monthly list price if applicable to this retrieved plan (`Some(0.0)` for Free, `Some(20.0)` for Plus, `Some(200.0)` for Pro, `None` for pay-per-token / enterprise / unknown).
    #[serde(default)]
    pub list_monthly_usd: Option<f64>,
    /// Optional monthly Compute Units included in this plan (e.g. Google Colab Pro / Pro+ / AI Pro / AI Ultra).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_monthly_cu: Option<f64>,
    /// Optional live remaining Compute Units reported by the provider (e.g. `colab usage`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_cu: Option<f64>,
    /// Optional remaining Pay-As-You-Go Compute Units balance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payg_remaining_cu: Option<f64>,
    /// Billing month (`YYYY-MM` UTC) when this plan was observed so plan changes never overwrite past months.
    pub billing_month: String,
    /// UTC unix timestamp when this snapshot was retrieved live from the provider.
    pub retrieved_unix: u64,
    /// Retrieval provenance (e.g. "Codex account/read", "OpenRouter /api/v1/key").
    pub source: String,
}

/// Live metadata returned by `ai_personas::auth::codex_account_snapshot` (zero secrets).
#[derive(Clone, Debug)]
pub struct CodexAccountInfo {
    pub connected: bool,
    pub account_sha256: Option<String>,
    pub email: Option<String>,
    pub plan_slug: Option<String>,
    pub retrieved_unix: u64,
}

/// Live metadata returned by `google-colab-cli` (`colab whoami` + `colab usage`, zero secrets).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ColabLiveSnapshot {
    pub connected: bool,
    pub cli_available: bool,
    pub auth_mode: String,
    pub cli_version: Option<String>,
    pub email: Option<String>,
    pub status_summary: String,
    pub balance_compute_units: Option<f64>,
    pub consumption_rate_hourly: Option<f64>,
    pub active_assignments: Option<u32>,
    pub account_hashes: Vec<String>,
    pub retrieved_unix: u64,
}

/// Official published plan label & monthly list price for a retrieved ChatGPT/Codex `planType`.
/// Returns `None` for monthly price whenever the plan is custom/enterprise/unknown (never guesses!).
pub fn chatgpt_plan_details(plan_slug: &str) -> (String, Option<f64>) {
    match plan_slug.trim().to_ascii_lowercase().as_str() {
        "free" => ("ChatGPT Free".to_owned(), Some(0.0)),
        "go" => ("ChatGPT Go".to_owned(), Some(8.0)),
        "plus" => ("ChatGPT Plus".to_owned(), Some(20.0)),
        "pro" => ("ChatGPT Pro".to_owned(), Some(200.0)),
        "team" => ("ChatGPT Team".to_owned(), Some(25.0)),
        "business" => ("ChatGPT Business".to_owned(), Some(25.0)),
        "edu" => ("ChatGPT Edu".to_owned(), None),
        "enterprise" => ("ChatGPT Enterprise".to_owned(), None),
        "" => ("ChatGPT OAuth (plan unknown)".to_owned(), None),
        other => (format!("ChatGPT ({other})"), None),
    }
}

/// Official published Google Colab / Google AI subscriber plan label, monthly list price (USD),
/// and monthly included Compute Units (`(label, monthly_usd, included_cu)`).
/// Returns `None` for monthly price and included CU whenever the plan is custom, PAYG, or live-probed without a declared tier.
pub fn google_colab_plan_details(plan_slug: &str) -> (String, Option<f64>, Option<f64>) {
    match plan_slug.trim().to_ascii_lowercase().as_str() {
        "free" | "colab_free" => ("Google Colab Free".to_owned(), Some(0.0), Some(0.0)),
        "payg" | "pay_as_you_go" | "colab_payg" => {
            ("Colab Pay As You Go".to_owned(), None, None)
        }
        "pro" | "colab_pro" => ("Colab Pro".to_owned(), Some(9.99), Some(100.0)),
        "pro_plus" | "pro+" | "colab_pro_plus" => {
            ("Colab Pro+".to_owned(), Some(49.99), Some(500.0))
        }
        "ai_pro" | "google_ai_pro" | "gemini_pro" | "google_one_ai_pro" => (
            "Google AI Pro (Colab Pro · 200 CCU)".to_owned(),
            Some(19.99),
            Some(200.0),
        ),
        "ai_ultra_5x" | "google_ai_ultra_5x" => (
            "Google AI Ultra 5x (1,000 CCU)".to_owned(),
            Some(124.99),
            Some(1000.0),
        ),
        "ai_ultra" | "ai_ultra_20x" | "google_ai_ultra" | "gemini_ultra" | "google_one_ai_ultra" => (
            "Google AI Ultra 20x (2,000 CCU)".to_owned(),
            Some(199.99),
            Some(2000.0),
        ),
        "enterprise" | "colab_enterprise" => ("Colab Enterprise".to_owned(), None, None),
        "" | "colab_cli" | "live" | "auto" => ("Google Colab CLI".to_owned(), None, None),
        other => (format!("Google Colab ({other})"), None, None),
    }
}


/// Published monthly Google Developer Program / AI Studio API credits (USD) by Google AI tier (Dec 2026).
#[allow(dead_code)]
pub fn google_ai_gdp_monthly_credits_usd(plan_slug: &str) -> Option<f64> {
    match plan_slug.trim().to_ascii_lowercase().as_str() {
        "ai_pro" | "google_ai_pro" | "gemini_pro" | "google_one_ai_pro" => Some(10.0),
        "ai_ultra_5x" | "google_ai_ultra_5x" => Some(40.0),
        "ai_ultra" | "ai_ultra_20x" | "google_ai_ultra" | "gemini_ultra" | "google_one_ai_ultra" => {
            Some(100.0)
        }
        _ => None,
    }
}

/// Persisted store of live-retrieved account plan snapshots across billing months (zero secrets).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AccountPlanStore {
    /// Keyed by `"<provider_kind>::<billing_month>"` (e.g. `"chatgpt_oauth::2026-12"`).
    #[serde(default)]
    pub monthly: BTreeMap<String, AccountPlanSnapshot>,
    /// Most recent live snapshot per `provider_kind` (e.g. `"chatgpt_oauth"`, `"openrouter"`).
    #[serde(default)]
    pub latest: BTreeMap<String, AccountPlanSnapshot>,
}

impl AccountPlanStore {
    pub fn store_path() -> Option<PathBuf> {
        state_base().map(|b| b.join("ai-personas/llm-account-plans.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::store_path() else {
            return Self::default();
        };
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::store_path() else {
            return;
        };
        if let Ok(data) = serde_json::to_vec_pretty(self) {
            let _ = write_atomic_json(&path, &data);
        }
    }

    /// Update in-memory plan store without blocking on disk I/O (caller persists off-thread).
    pub fn record_in_memory(&mut self, snap: AccountPlanSnapshot) {
        if snap.account_hashes.is_empty() {
            let mkey = format!("{}::{}", snap.provider_kind, snap.billing_month);
            self.monthly.insert(mkey, snap.clone());
            self.latest.insert(snap.provider_kind.clone(), snap);
        } else {
            for h in &snap.account_hashes {
                let mkey = format!("acct:{h}::{}", snap.billing_month);
                self.monthly.insert(mkey, snap.clone());
                self.latest.insert(format!("acct:{h}"), snap.clone());
            }
        }
    }

    pub fn has_any_for_provider(&self, provider_kind: &str) -> bool {
        self.latest
            .values()
            .any(|s| s.provider_kind == provider_kind)
    }

    /// Strict per-account cryptographic lookup for a specific billing month (`YYYY-MM`).
    /// Never mixes Account B's live plan onto Account A's telemetry!
    pub fn for_account_month(
        &self,
        account_sha256: &str,
        provider_kind: &str,
        billing_month: &str,
    ) -> Option<&AccountPlanSnapshot> {
        if !account_sha256.is_empty() {
            let mkey = format!("acct:{account_sha256}::{billing_month}");
            if let Some(s) = self.monthly.get(&mkey) {
                return Some(s);
            }
            if let Some(s) = self.latest.get(&format!("acct:{account_sha256}")) {
                if s.billing_month == billing_month {
                    return Some(s);
                }
            }
            // If we have hash-bound snapshots for this provider, never bleed another account's plan onto a different hash.
            return None;
        }
        let mkey = format!("{provider_kind}::{billing_month}");
        self.monthly.get(&mkey).or_else(|| {
            self.latest
                .get(provider_kind)
                .filter(|s| s.account_hashes.is_empty() && s.billing_month == billing_month)
        })
    }

    pub fn latest_for_account(
        &self,
        account_sha256: &str,
        provider_kind: &str,
    ) -> Option<&AccountPlanSnapshot> {
        if !account_sha256.is_empty() {
            return self.latest.get(&format!("acct:{account_sha256}"));
        }
        self.latest
            .get(provider_kind)
            .filter(|s| s.account_hashes.is_empty())
    }

    /// All recorded monthly snapshots for this exact account in chronological order.
    pub fn history_for_account(
        &self,
        account_sha256: &str,
        provider_kind: &str,
    ) -> Vec<&AccountPlanSnapshot> {
        let prefix = if !account_sha256.is_empty() {
            format!("acct:{account_sha256}::")
        } else {
            format!("{provider_kind}::")
        };
        self.monthly
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, v)| v)
            .collect()
    }
}

pub fn utc_billing_month(unix_secs: u64) -> String {
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}")
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalHostingConfig {
    /// Set true once the user explicitly edits local hardware settings; otherwise auto-populated from detected local specs.
    #[serde(default)]
    pub user_customized: bool,
    pub hardware_label: String,
    /// Estimated total machine power draw under LLM inference (Watts), auto-detected from GPU+CPU.
    #[serde(default = "default_load_watts")]
    pub load_watts: f64,
    /// Local utility electricity price (USD per kWh).
    #[serde(default = "default_kwh_rate")]
    pub electricity_usd_per_kwh: f64,
    /// If true, use manual_hours for actual local electricity calculation; if false, use observed active hours of local LLM calls.
    #[serde(default)]
    pub use_manual_hours: bool,
    #[serde(default)]
    pub manual_hours: f64,
}

fn default_load_watts() -> f64 {
    450.0
}

fn default_kwh_rate() -> f64 {
    0.18
}

impl LocalHostingConfig {
    pub fn hourly_power_usd(&self) -> f64 {
        ((self.load_watts.max(0.0) / 1000.0) * self.electricity_usd_per_kwh.max(0.0)).max(0.0)
    }
}

impl Default for LocalHostingConfig {
    fn default() -> Self {
        Self {
            user_customized: false,
            hardware_label: "Local Machine".to_owned(),
            load_watts: default_load_watts(),
            electricity_usd_per_kwh: default_kwh_rate(),
            use_manual_hours: false,
            manual_hours: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditKind {
    /// Free / promotional / startup / trial grant — burned FIRST before purchased credits on the same account.
    ClaimedFree,
    /// Prepaid / bought balance — burned SECOND before net out-of-pocket cash on the same account.
    PurchasedPrepaid,
}

impl CreditKind {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::ClaimedFree => "CLAIMED GRANT",
            Self::PurchasedPrepaid => "PURCHASED",
        }
    }

    pub fn burn_order_label(self) -> &'static str {
        match self {
            Self::ClaimedFree => "1st · Claimed Free Grant",
            Self::PurchasedPrepaid => "2nd · Purchased Prepaid",
        }
    }
}

/// An explicit cloud credit pool naming the exact cloud provider/account and grant origin.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudCreditSource {
    pub id: String,
    /// Cloud provider & account identifier (e.g. "Google Cloud · personal", "RunPod · main").
    pub account_name: String,
    /// Grant/balance label (e.g. "GCP Free Trial Credit", "RunPod Prepaid Balance").
    pub label: String,
    pub kind: CreditKind,
    pub amount_usd: f64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// An actual LLM API instance deployed on one of the user's cloud accounts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudDeployedInstance {
    pub id: String,
    /// Friendly deployed API name (e.g. "vllm-qwen3-32b", "deepseek-r1-runpod").
    pub name: String,
    /// GPU / instance type (e.g. "1× H100 80GB SXM", "1× A100 80GB").
    pub gpu_label: String,
    /// Cloud account name this instance bills against (matches `CloudCreditSource::account_name`).
    pub cloud_account: String,
    /// Hourly instance rate in USD/hr.
    pub hourly_usd: f64,
    /// If true, use `manual_uptime_hours` (actual rented VM hours); if false, derive from active hours of matched calls.
    #[serde(default)]
    pub use_manual_hours: bool,
    #[serde(default)]
    pub manual_uptime_hours: f64,
    /// Optional substring matching telemetry `model`, `account_key`, or `provider_label` to bind actual calls to this instance.
    /// When empty, binds calls whose billing mode is `BillingMode::CloudSelfHosted`.
    #[serde(default)]
    pub match_model_or_account: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub const CLOUD_CREDIT_TEMPLATES: &[(&str, &str, CreditKind, f64)] = &[
    (
        "Google Cloud · personal",
        "GCP Free Trial Credit",
        CreditKind::ClaimedFree,
        300.0,
    ),
    (
        "AWS · startup-acct",
        "AWS Activate Credit",
        CreditKind::ClaimedFree,
        100.0,
    ),
    (
        "RunPod · main-acct",
        "RunPod Prepaid Balance",
        CreditKind::PurchasedPrepaid,
        50.0,
    ),
    (
        "Lambda Labs · team",
        "Lambda Prepaid Credit",
        CreditKind::PurchasedPrepaid,
        100.0,
    ),
];

pub const CLOUD_GPU_PRESETS: &[(&str, f64)] = &[
    ("1× L40S 48GB", 0.89),
    ("1× A100 80GB", 1.69),
    ("1× H100 80GB SXM", 2.49),
    ("2× H100 80GB", 4.98),
    ("4× H100 80GB", 9.96),
    ("8× H100 Node", 19.92),
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CloudHostingConfig {
    /// Explicit per-account cloud credit sources (Claimed Free Grants & Purchased Balances).
    #[serde(default)]
    pub credit_sources: Vec<CloudCreditSource>,
    /// Actual deployed LLM API instances running on your cloud accounts.
    #[serde(default)]
    pub deployed_instances: Vec<CloudDeployedInstance>,
}

pub const BENCHMARK_RATE_PRESETS: &[(&str, f64, f64, f64)] = &[
    ("Flash / Lightweight", 0.25, 0.06, 1.00),
    ("Mid-Tier General", 0.50, 0.125, 2.00),
    ("Frontier Standard (GPT-5.4 / Sonnet)", 2.50, 0.25, 15.00),
    ("Frontier Flagship (Opus / Pro)", 5.00, 0.50, 25.00),
];

#[derive(Clone, Debug)]
pub struct CreditBurnAllocation {
    pub source_id: String,
    pub original_usd: f64,
    pub used_usd: f64,
    pub remaining_usd: f64,
}

#[derive(Clone, Debug)]
pub struct DeployedInstanceUsage {
    pub instance_id: String,
    pub hourly_usd: f64,
    pub active_call_hours: f64,
    pub billed_hours: f64,
    pub instance_cost_usd: f64,
    pub covered_by_credits_usd: f64,
    pub net_cash_usd: f64,
    pub calls: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub hypothetical_api_usd: f64,
    pub effective_usd_per_m_tokens: Option<f64>,
    pub savings_vs_api_usd: f64,
    pub models_observed: Vec<String>,
}

impl DeployedInstanceUsage {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_tokens as f64 / self.cache_reported_input_tokens as f64).clamp(0.0, 1.0),
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct CloudUsageSummary {
    pub total_credit_pool_usd: f64,
    pub total_credits_used_usd: f64,
    pub total_credits_remaining_usd: f64,
    pub claimed_used_usd: f64,
    pub claimed_remaining_usd: f64,
    pub purchased_used_usd: f64,
    pub purchased_remaining_usd: f64,
    pub total_instance_cost_usd: f64,
    pub total_net_cash_usd: f64,
    pub total_deployed_calls: u64,
    pub total_deployed_tokens: u64,
    pub total_deployed_api_equiv_usd: f64,
    pub allocations: Vec<CreditBurnAllocation>,
    pub instances: Vec<DeployedInstanceUsage>,
}

/// Reference hardware specification & Compute Unit burn-rate preset for Google Colab GPUs, TPUs, and CPUs.
#[derive(Clone, Copy, Debug)]
pub struct ColabAcceleratorPreset {
    pub code: &'static str,
    pub label: &'static str,
    pub variant: &'static str,
    pub high_mem: bool,
    pub memory_gb: f64,
    pub system_ram_gb: f64,
    pub ref_cu_per_hour: f64,
}

/// Reference Colab accelerator catalog covering T4, L4, G4, A100 40GB/80GB, H100, TPU v5e-1, TPU v6e-1, and CPU.
pub const COLAB_ACCELERATOR_PRESETS: &[ColabAcceleratorPreset] = &[
    ColabAcceleratorPreset {
        code: "T4",
        label: "NVIDIA T4 16GB",
        variant: "GPU",
        high_mem: false,
        memory_gb: 16.0,
        system_ram_gb: 12.7,
        ref_cu_per_hour: 1.96,
    },
    ColabAcceleratorPreset {
        code: "T4",
        label: "NVIDIA T4 16GB (High-RAM)",
        variant: "GPU",
        high_mem: true,
        memory_gb: 16.0,
        system_ram_gb: 51.0,
        ref_cu_per_hour: 2.51,
    },
    ColabAcceleratorPreset {
        code: "L4",
        label: "NVIDIA L4 24GB",
        variant: "GPU",
        high_mem: false,
        memory_gb: 24.0,
        system_ram_gb: 53.0,
        ref_cu_per_hour: 4.82,
    },
    ColabAcceleratorPreset {
        code: "G4",
        label: "NVIDIA G4 96GB",
        variant: "GPU",
        high_mem: false,
        memory_gb: 96.0,
        system_ram_gb: 96.0,
        ref_cu_per_hour: 7.00,
    },
    ColabAcceleratorPreset {
        code: "A100",
        label: "NVIDIA A100 40GB",
        variant: "GPU",
        high_mem: false,
        memory_gb: 40.0,
        system_ram_gb: 83.5,
        ref_cu_per_hour: 11.77,
    },
    ColabAcceleratorPreset {
        code: "A100",
        label: "NVIDIA A100 80GB (High-RAM)",
        variant: "GPU",
        high_mem: true,
        memory_gb: 80.0,
        system_ram_gb: 167.0,
        ref_cu_per_hour: 13.08,
    },
    ColabAcceleratorPreset {
        code: "H100",
        label: "NVIDIA H100 80GB",
        variant: "GPU",
        high_mem: false,
        memory_gb: 80.0,
        system_ram_gb: 167.0,
        ref_cu_per_hour: 15.50,
    },
    ColabAcceleratorPreset {
        code: "V5E1",
        label: "Google TPU v5e-1 (16GB HBM)",
        variant: "TPU",
        high_mem: false,
        memory_gb: 16.0,
        system_ram_gb: 48.0,
        ref_cu_per_hour: 2.15,
    },
    ColabAcceleratorPreset {
        code: "V6E1",
        label: "Google TPU v6e-1 (31.25GB HBM)",
        variant: "TPU",
        high_mem: false,
        memory_gb: 31.25,
        system_ram_gb: 172.0,
        ref_cu_per_hour: 4.50,
    },
    ColabAcceleratorPreset {
        code: "CPU",
        label: "Colab Cloud CPU",
        variant: "CPU",
        high_mem: false,
        memory_gb: 0.0,
        system_ram_gb: 12.7,
        ref_cu_per_hour: 0.07,
    },
    ColabAcceleratorPreset {
        code: "CPU",
        label: "Colab Cloud CPU (High-RAM)",
        variant: "CPU",
        high_mem: true,
        memory_gb: 0.0,
        system_ram_gb: 51.0,
        ref_cu_per_hour: 0.11,
    },
];

/// Look up a reference Google Colab accelerator preset by code/name and `high_mem` flag.
pub fn colab_preset_for(
    accelerator: &str,
    high_mem: bool,
) -> Option<&'static ColabAcceleratorPreset> {
    let norm = accelerator
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_");
    let canonical = if norm.contains("h100") {
        "H100"
    } else if norm.contains("a100") {
        "A100"
    } else if norm.contains("g4")
        || norm.contains("rtx_pro_6000")
        || norm.contains("rtx_6000_pro")
    {
        "G4"
    } else if !norm.contains("l40") && norm.contains("l4") {
        "L4"
    } else if norm.contains("t4") {
        "T4"
    } else if norm.contains("v6e") {
        "V6E1"
    } else if norm.contains("v5e") {
        "V5E1"
    } else if norm == "cpu" || norm == "default" || norm == "none" {
        "CPU"
    } else {
        return None;
    };
    COLAB_ACCELERATOR_PRESETS
        .iter()
        .find(|p| p.code == canonical && p.high_mem == high_mem)
        .or_else(|| COLAB_ACCELERATOR_PRESETS.iter().find(|p| p.code == canonical))
}

fn default_colab_usd_per_cu() -> f64 {
    0.10
}

/// User-configured Google Colab Compute Units economics preferences (persisted in `EconomicsConfig`, zero secrets).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabHostingConfig {
    /// Selected plan slug (`""` / `"colab_cli"` = auto/live, `"free"`, `"payg"`, `"pro"`, `"pro_plus"`, `"ai_pro"`, `"ai_ultra"`, `"enterprise"`).
    #[serde(default)]
    pub plan_slug: String,
    /// USD valuation per Compute Unit (default `$0.10/CU`, matching published 100 CU / $9.99 PAYG rate).
    #[serde(default = "default_colab_usd_per_cu")]
    pub usd_per_cu: f64,
    /// Optional user override for monthly included Compute Units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_monthly_cu_override: Option<f64>,
    /// Optional user override for monthly subscription cost in USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_plan_usd_override: Option<f64>,
    /// If true, use `manual_runtime_hours` for Colab CU burn calculation; if false, use active hours from Colab calls.
    #[serde(default)]
    pub use_manual_hours: bool,
    #[serde(default)]
    pub manual_runtime_hours: f64,
}

impl Default for ColabHostingConfig {
    fn default() -> Self {
        Self {
            plan_slug: String::new(),
            usd_per_cu: default_colab_usd_per_cu(),
            included_monthly_cu_override: None,
            monthly_plan_usd_override: None,
            use_manual_hours: false,
            manual_runtime_hours: 0.0,
        }
    }
}

impl ColabHostingConfig {
    pub fn effective_usd_per_cu(&self) -> f64 {
        if self.usd_per_cu.is_finite() {
            self.usd_per_cu.max(0.0)
        } else {
            default_colab_usd_per_cu()
        }
    }

    pub fn has_explicit_plan(&self) -> bool {
        let slug = self.plan_slug.trim().to_ascii_lowercase();
        !matches!(slug.as_str(), "" | "colab_cli" | "live" | "auto")
            || self
                .monthly_plan_usd_override
                .is_some_and(|v| v.is_finite() && v >= 0.0)
            || self
                .included_monthly_cu_override
                .is_some_and(|v| v.is_finite() && v >= 0.0)
    }

    pub fn effective_plan_details(&self) -> (String, Option<f64>, Option<f64>) {
        let (label, monthly_usd, included_cu) = google_colab_plan_details(&self.plan_slug);
        (
            label,
            self.monthly_plan_usd_override
                .filter(|v| v.is_finite() && *v >= 0.0)
                .or(monthly_usd),
            self.included_monthly_cu_override
                .filter(|v| v.is_finite() && *v >= 0.0)
                .or(included_cu),
        )
    }
}

/// Per-accelerator / per-engine Google Colab runtime usage rollup.
#[derive(Clone, Debug, Default)]
pub struct ColabRuntimeUsage {
    pub accelerator: String,
    pub variant: String,
    pub high_mem: bool,
    pub memory_gb: Option<f64>,
    pub system_ram_gb: Option<f64>,
    pub gpu_name: Option<String>,
    pub engine: String,
    pub bridge_kind: Option<String>,
    pub session_names: Vec<String>,
    pub calls: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub elapsed_ms_total: u64,
    pub active_hours: f64,
    pub cu_rate_per_hour: f64,
    pub cu_rate_is_live: bool,
    pub estimated_cu_burned: f64,
    pub estimated_cu_cost_usd: f64,
    pub hypothetical_api_usd: f64,
    pub avg_measured_decode_tok_s: Option<f64>,
    pub effective_output_tok_s: Option<f64>,
    pub models_observed: Vec<String>,
}

impl ColabRuntimeUsage {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_tokens as f64 / self.cache_reported_input_tokens as f64).clamp(0.0, 1.0),
        )
    }
}

/// Strictly actual Google Colab CLI compute, token, and live CU quota rollup.
#[derive(Clone, Debug, Default)]
pub struct ColabUsageSummary {
    pub calls: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub elapsed_ms_total: u64,
    pub active_hours: f64,
    pub billed_hours: f64,
    pub estimated_cu_burned: f64,
    pub estimated_cu_cost_usd: f64,
    pub hypothetical_api_usd: f64,
    pub net_cache_savings_usd: f64,
    pub savings_vs_api_usd: f64,
    pub effective_usd_per_m_tokens: Option<f64>,
    pub avg_measured_decode_tok_s: Option<f64>,
    pub effective_output_tok_s: Option<f64>,
    pub live_account_email: Option<String>,
    pub live_balance_cu: Option<f64>,
    pub live_consumption_rate_hourly: Option<f64>,
    pub live_active_assignments: Option<u32>,
    pub live_probed_unix: Option<u64>,
    /// Earliest observed Google Colab account CU balance snapshot across receipts in scope.
    pub cu_balance_first: Option<f64>,
    /// Latest observed Google Colab account CU balance snapshot across receipts in scope.
    pub cu_balance_last: Option<f64>,
    /// Observed Google Colab account CU balance drop across receipts (`cu_balance_first - cu_balance_last`)
    /// when >= 2 receipt snapshots exist and balance did not increase via top-up.
    /// Complements `estimated_cu_burned` (active inference) so callers can separate active inference CU from idle VM burn.
    pub observed_cu_delta: Option<f64>,
    pub included_monthly_cu: Option<f64>,
    pub plan_label: Option<String>,
    pub plan_monthly_usd: Option<f64>,
    pub runtimes: Vec<ColabRuntimeUsage>,
}

impl ColabUsageSummary {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_tokens as f64 / self.cache_reported_input_tokens as f64).clamp(0.0, 1.0),
        )
    }
}

/// Persisted user economics & hosting preferences (no secrets).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EconomicsConfig {
    #[serde(default)]
    pub default_fallback_rate: RateCard,
    #[serde(default)]
    pub custom_model_rates: BTreeMap<String, RateCard>,
    #[serde(default)]
    pub billing_overrides: BTreeMap<String, BillingMode>,
    /// Friendly user-assigned nicknames keyed by canonical account_key (e.g., "open_router_api_key:a9c58675").
    #[serde(default)]
    pub account_nicknames: BTreeMap<String, String>,
    #[serde(default)]
    pub local_hosting: LocalHostingConfig,
    #[serde(default)]
    pub cloud_hosting: CloudHostingConfig,
    #[serde(default)]
    pub colab_hosting: ColabHostingConfig,
}

pub fn billing_override_key(provider_label: &str, model: &str) -> String {
    format!("{provider_label}::{model}")
}

impl EconomicsConfig {
    pub fn config_path() -> Option<PathBuf> {
        state_base().map(|b| b.join("ai-personas/llm-economics.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path().ok_or("Could not resolve state directory.")?;
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("Failed encoding economics config: {e}"))?;
        write_atomic_json(&path, &data)
    }

    /// Look up user billing override keyed by `(provider_label, model)` first,
    /// falling back to provider-wide `provider_label`.
    pub fn billing_override(&self, provider_label: &str, model: &str) -> Option<BillingMode> {
        let scoped = billing_override_key(provider_label, model);
        self.billing_overrides
            .get(&scoped)
            .or_else(|| self.billing_overrides.get(provider_label))
            .copied()
    }

    pub fn set_billing_override(&mut self, provider_label: &str, model: &str, mode: BillingMode) {
        let scoped = billing_override_key(provider_label, model);
        self.billing_overrides.insert(scoped, mode);
    }

    pub fn clear_billing_override(&mut self, provider_label: &str, model: &str) {
        let scoped = billing_override_key(provider_label, model);
        self.billing_overrides.remove(&scoped);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PricingCatalogCache {
    pub fetched_at_unix: u64,
    pub models: BTreeMap<String, CatalogModelPrice>,
}

impl PricingCatalogCache {
    pub fn cache_path() -> Option<PathBuf> {
        state_base().map(|b| b.join("ai-personas/llm-pricing-cache.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::cache_path() else {
            return Self::default();
        };
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::cache_path() else {
            return;
        };
        if let Ok(data) = serde_json::to_vec(self) {
            let _ = write_atomic_json(&path, &data);
        }
    }

    pub fn is_stale(&self) -> bool {
        if self.models.is_empty() {
            return true;
        }
        let now = now_unix();
        now.saturating_sub(self.fetched_at_unix) > 24 * 3600
    }
}

pub(crate) fn state_base() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v));
    }
    ai_personas::platform::home_dir().map(|h| h.join(".local/state"))
}

fn write_atomic_json(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Could not resolve parent state directory.".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Failed creating state dir: {e}"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("Failed creating temp file: {e}"))?;
    tmp.as_file_mut()
        .write_all(data)
        .map_err(|e| format!("Failed writing temp file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    let _ = tmp.as_file().sync_all();
    tmp.persist(path)
        .map_err(|e| format!("Failed persisting {}: {}", path.display(), e.error))?;
    Ok(())
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Infer billing mode for a specific call, preserving measured positive API charges
/// (`actual_cost_microusd > 0`) as `PayPerToken` unless the call is OAuth/Local or has
/// an explicit user billing override.
pub fn infer_billing_mode_for_call(
    transport_profile: &str,
    provider_label: &str,
    model: &str,
    actual_cost_microusd: Option<u64>,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
) -> BillingMode {
    if let Some(mode) = config.billing_override(provider_label, model) {
        return mode;
    }
    let lower_prof = transport_profile.to_ascii_lowercase();
    let lower_provider = provider_label.to_ascii_lowercase();
    let lower_model = model.to_ascii_lowercase();

    if lower_prof.contains("colab") || lower_provider.contains("colab") {
        return BillingMode::ColabCompute;
    }
    if lower_prof.contains("chatgpt")
        || lower_prof.contains("siwc")
        || lower_prof.contains("oauth")
        || lower_prof == "acp_stdio_v1"
        || lower_prof.starts_with("acp_")
        || lower_prof.contains("acp_stdio")
        || lower_provider.contains("acp cli")
        || lower_provider.starts_with("acp ·")
        || lower_provider.starts_with("acp ")
        || lower_model.starts_with("acp/")
    {
        return BillingMode::SubscriptionOAuth;
    }
    if lower_prof.contains("local")
        || lower_prof.contains("ollama")
        || lower_prof.contains("vllm")
        || lower_prof.contains("llama")
        || provider_label.eq_ignore_ascii_case("local llm")
        || lower_model.starts_with("local/")
        || lower_model.starts_with("ollama/")
        || (lower_prof == "unknown" && lower_model.starts_with("hf/"))
    {
        return BillingMode::LocalSelfHosted;
    }
    // Never zero out a positive provider-reported billed charge under inferred FreeApi.
    if actual_cost_microusd.is_some_and(|m| m > 0) {
        return BillingMode::PayPerToken;
    }
    if lower_model.ends_with(":free")
        || catalog.models.get(model).is_some_and(|p| p.is_free)
    {
        return BillingMode::FreeApi;
    }
    BillingMode::PayPerToken
}

fn catalog_to_rate(id: &str, p: &CatalogModelPrice) -> RateCard {
    let cached_read = p
        .cached_read_per_m
        .unwrap_or_else(|| (p.input_per_m * 0.25).max(0.0));
    let cache_write = p.cache_write_per_m.unwrap_or(p.input_per_m);
    let cache_write_1h = id
        .to_ascii_lowercase()
        .contains("claude-")
        .then(|| (p.input_per_m * 2.0).max(cache_write));
    RateCard {
        input_per_m: p.input_per_m,
        cached_read_per_m: cached_read,
        cache_write_per_m: cache_write,
        cache_write_1h_per_m: cache_write_1h,
        output_per_m: p.output_per_m,
        label: id.to_owned(),
    }
}

const BARE_VENDOR_PREFIXES: &[&str] = &[
    "openai/",
    "anthropic/",
    "google/",
    "x-ai/",
    "deepseek/",
    "qwen/",
    "meta-llama/",
    "meta/",
    "mistralai/",
    "microsoft/",
    "z-ai/",
    "moonshotai/",
    "cohere/",
    "nvidia/",
    "allenai/",
    "ibm-granite/",
    "minimax/",
];

/// Community Hugging Face packaging/quantization orgs whose prefix should be stripped
/// when resolving the canonical upstream model in the live commercial pricing catalog.
const HF_PACKAGING_ORGS: &[&str] = &[
    "unsloth/",
    "bartowski/",
    "ggml-org/",
    "lmstudio-community/",
    "quantfactory/",
    "mradermacher/",
    "thebloke/",
    "mlx-community/",
    "maziyarpanahi/",
    "bullerwins/",
    "hugging-quants/",
    "neuralmagic/",
    "redhatai/",
];

/// Upstream Hugging Face org slugs that differ from OpenRouter's canonical vendor slug.
const HF_ORG_ALIASES: &[(&str, &str)] = &[
    ("deepseek-ai/", "deepseek/"),
    ("zai-org/", "z-ai/"),
    ("thudm/", "z-ai/"),
    ("cohereforai/", "cohere/"),
];

/// Weight-format / quantization repository suffixes stripped when normalizing HF / GGUF model IDs.
const MODEL_FORMAT_SUFFIXES: &[&str] = &[
    "-gguf",
    "-fp8-dynamic",
    "-fp8",
    "-fp16",
    "-bf16",
    "-awq",
    "-gptq",
    "-exl2",
    "-mlx",
    "-imatrix",
    "-4bit",
    "-8bit",
    "-nvfp4",
    "-mxfp4_moe",
    "-mxfp4-moe",
    "-mxfp4",
];

/// Resolve the market-equivalent API rate for ANY model (including `:free`, OAuth, or self-hosted).
pub fn resolve_market_rate(
    model: &str,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
) -> ResolvedRate {
    let clean = model.trim();
    if let Some(custom) = config.custom_model_rates.get(clean) {
        return ResolvedRate {
            rate: custom.clone(),
            source: RateSource::UserCustom,
            matched_id: clean.to_owned(),
        };
    }

    // Strip leading `acp/<agent>:` prefix BEFORE any `:` suffix splitting so
    // `acp/antigravity:gemini-4-neon-high` or `acp/opencode:openai/gpt-5` resolves
    // the underlying model rather than truncating at the `acp/<agent>:` delimiter.
    let clean_unwrapped = if clean.len() > 4 && clean.as_bytes()[..4].eq_ignore_ascii_case(b"acp/") {
        clean[4..]
            .split_once(':')
            .map(|(_, rest)| rest.trim())
            .filter(|rest| !rest.is_empty())
            .unwrap_or(clean)
    } else {
        clean
    };
    if clean_unwrapped != clean {
        if let Some(custom) = config.custom_model_rates.get(clean_unwrapped) {
            return ResolvedRate {
                rate: custom.clone(),
                source: RateSource::UserCustom,
                matched_id: clean_unwrapped.to_owned(),
            };
        }
    }

    let lookup_paid = |id: &str, source: RateSource| -> Option<ResolvedRate> {
        let price = catalog.models.get(id)?;
        if !price.is_free && (price.input_per_m > 0.0 || price.output_per_m > 0.0) {
            Some(ResolvedRate {
                rate: catalog_to_rate(id, price),
                source,
                matched_id: id.to_owned(),
            })
        } else {
            None
        }
    };

    // 1. Exact paid entry in live OpenRouter catalogue.
    if let Some(res) = lookup_paid(clean, RateSource::LiveCatalog) {
        return res;
    }
    if clean_unwrapped != clean {
        if let Some(res) = lookup_paid(clean_unwrapped, RateSource::LiveCatalog) {
            return res;
        }
    }

    // 2. Strip routing/quant suffix (`:free`, `:exacto`, `:Q4_K_M`, `:MXFP4`, etc.)
    //    and build normalized candidates (including Hugging Face / GGUF normalization).
    //    Handle `hf:<org>/<repo>:<quant>` syntax without truncating at the leading `hf:`.
    let clean_norm: std::borrow::Cow<'_, str> = if clean_unwrapped.len() > 3
        && clean_unwrapped.as_bytes()[..3].eq_ignore_ascii_case(b"hf:")
    {
        std::borrow::Cow::Owned(format!(
            "hf/{}",
            clean_unwrapped[3..].trim_start_matches('/')
        ))
    } else {
        std::borrow::Cow::Borrowed(clean_unwrapped)
    };
    let base_slug = clean_norm
        .split(':')
        .next()
        .unwrap_or(clean_norm.as_ref())
        .trim();
    let is_free_variant = clean_unwrapped.to_ascii_lowercase().ends_with(":free")
        || catalog.models.get(clean).is_some_and(|p| p.is_free)
        || (clean_unwrapped != clean
            && catalog
                .models
                .get(clean_unwrapped)
                .is_some_and(|p| p.is_free));
    let catalog_src = if is_free_variant {
        RateSource::LiveCatalogPaidCounterpart
    } else {
        RateSource::LiveCatalog
    };

    let mut candidates: Vec<String> = Vec::new();
    let mut seen_cand: BTreeSet<String> = BTreeSet::new();
    let mut push_cand = |s: String| {
        if !s.is_empty() && seen_cand.insert(s.clone()) {
            candidates.push(s);
        }
    };

    push_cand(base_slug.to_owned());
    if let Some(dotted) = anthropic_hyphen_version_to_dot(base_slug) {
        push_cand(dotted);
    }
    for stripped in strip_model_version_suffixes(base_slug) {
        if let Some(dotted) = anthropic_hyphen_version_to_dot(&stripped) {
            push_cand(dotted);
        }
        push_cand(stripped);
    }

    // 2a. Normalize Hugging Face / GGUF / quantized model identifiers to lowercase canonical slugs.
    for norm in normalize_hf_and_quant_candidates(base_slug) {
        push_cand(norm);
    }

    // 2b. Check all direct/stripped/dotted/HF-normalized candidates against live catalog.
    for cand in &candidates {
        if let Some(res) = lookup_paid(cand, catalog_src) {
            return res;
        }
    }

    // 3. Bare model slugs (without vendor prefix): try known commercial/open-weight vendor prefixes.
    for cand in &candidates {
        if cand.contains('/') {
            continue;
        }
        for prefix in BARE_VENDOR_PREFIXES {
            let full = format!("{prefix}{cand}");
            if let Some(res) = lookup_paid(&full, catalog_src) {
                return res;
            }
        }
    }

    // 4. Built-in reference market price family table (published commercial API tiers).
    let lower = base_slug.to_ascii_lowercase();
    if let Some((family, inp, cached, write, write_1h, out)) = catalog::match_builtin_family(&lower)
    {
        return ResolvedRate {
            rate: RateCard {
                input_per_m: inp,
                cached_read_per_m: cached,
                cache_write_per_m: write,
                cache_write_1h_per_m: write_1h,
                output_per_m: out,
                label: family.to_owned(),
            },
            source: RateSource::BuiltinFamily,
            matched_id: family.to_owned(),
        };
    }

    // 5. User-configurable default fallback benchmark.
    ResolvedRate {
        rate: config.default_fallback_rate.clone(),
        source: RateSource::DefaultBenchmark,
        matched_id: config.default_fallback_rate.label.clone(),
    }
}

/// Strip a trailing hyphenated GGUF quant token such as `-q4_k_m`, `-q8_0`, `-iq4_xs`,
/// `-ud-q4_k_xl`, `-f16`, or `-f32` from a lowercase model slug.
fn strip_hyphen_quant_suffix(slug: &str) -> Option<&str> {
    if let Some(rest) = slug.strip_suffix("-f16").or_else(|| slug.strip_suffix("-f32")) {
        if !rest.is_empty() {
            return Some(rest);
        }
    }
    let (head, tail) = slug.rsplit_once('-')?;
    if head.is_empty() || !tail.contains('_') {
        return None;
    }
    let quant_body = tail.strip_prefix("iq").or_else(|| tail.strip_prefix('q'))?;
    let mut chars = quant_body.chars();
    let first = chars.next()?;
    if !matches!(first, '1'..='8') {
        return None;
    }
    if chars.all(|c| matches!(c, '_' | '0'..='9' | 'k' | 's' | 'm' | 'l' | 'x' | 'n')) {
        let stripped = head.strip_suffix("-ud").filter(|s| !s.is_empty()).unwrap_or(head);
        return Some(stripped);
    }
    None
}

/// Expand a lowercase slug (with or without vendor prefix) into ordered catalog lookup
/// variants by stripping `.gguf`, format/quant suffixes (`-gguf`, `-fp8`, `-awq`, `-gptq`, ...),
/// version/date tags, optional `-instruct` fallback, and naming aliases (`meta-llama-`, `qwen2.5-`).
fn expand_hf_model_variants(slug: &str) -> Vec<String> {
    fn push(out: &mut Vec<String>, v: String) {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    }
    let mut out: Vec<String> = Vec::new();

    let mut cur = slug.strip_suffix(".gguf").unwrap_or(slug);
    push(&mut out, cur.to_owned());

    loop {
        let mut stripped_any = false;
        for suf in MODEL_FORMAT_SUFFIXES {
            if let Some(next) = cur.strip_suffix(suf) {
                if !next.is_empty() {
                    cur = next;
                    push(&mut out, cur.to_owned());
                    stripped_any = true;
                    break;
                }
            }
        }
        if stripped_any {
            continue;
        }
        if let Some(next) = strip_hyphen_quant_suffix(cur) {
            if !next.is_empty() && next != cur {
                cur = next;
                push(&mut out, cur.to_owned());
                continue;
            }
        }
        break;
    }

    let snapshot = out.clone();
    for v in &snapshot {
        for stripped in strip_model_version_suffixes(v) {
            push(&mut out, stripped);
        }
    }

    // Try `-instruct`-stripped forms AFTER keeping `-instruct` intact so OpenRouter IDs
    // with `-instruct` (e.g. `meta-llama/llama-3.1-8b-instruct`) match first, while models
    // listed without `-instruct` (e.g. `qwen/qwen3.5-9b`) also match `*-Instruct-GGUF` repos.
    let snapshot = out.clone();
    for v in &snapshot {
        if let Some(no_inst) = v.strip_suffix("-instruct") {
            if !no_inst.is_empty() {
                push(&mut out, no_inst.to_owned());
            }
        }
    }

    // Normalize upstream naming quirks (`Meta-Llama-3.1-*` -> `llama-3.1-*`,
    // `Qwen2.5-*` -> `qwen-2.5-*`, `Qwen-3.5-*` -> `qwen3.5-*`, and Bartowski's
    // `Vendor_Model` underscore convention such as `Qwen_Qwen3.5-9B`).
    let snapshot = out.clone();
    for v in &snapshot {
        if let Some(rest) = v.strip_prefix("meta-llama-") {
            if !rest.is_empty() {
                push(&mut out, format!("llama-{rest}"));
            }
        }
        if let Some(rest) = v.strip_prefix("qwen2.5-") {
            if !rest.is_empty() {
                push(&mut out, format!("qwen-2.5-{rest}"));
            }
        } else if v.contains("/qwen2.5-") {
            push(&mut out, v.replacen("/qwen2.5-", "/qwen-2.5-", 1));
        }
        if let Some(rest) = v.strip_prefix("qwen-3.") {
            if !rest.is_empty() {
                push(&mut out, format!("qwen3.{rest}"));
            }
        } else if v.contains("/qwen-3.") {
            push(&mut out, v.replacen("/qwen-3.", "/qwen3.", 1));
        }
        if !v.contains('/') {
            if let Some((org, model_part)) = v.split_once('_') {
                if !org.is_empty()
                    && !model_part.is_empty()
                    && org
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'-')
                {
                    push(&mut out, format!("{org}/{model_part}"));
                    push(&mut out, model_part.to_owned());
                }
            }
        }
    }

    out
}

/// Produce lowercase normalized candidates for Hugging Face, GGUF, and local model slugs.
fn normalize_hf_and_quant_candidates(base_slug: &str) -> Vec<String> {
    let lower_raw = base_slug.trim().to_ascii_lowercase();
    if lower_raw.is_empty() {
        return Vec::new();
    }

    let (lower, had_repo_prefix) = if let Some(rest) = lower_raw
        .strip_prefix("hf/")
        .or_else(|| lower_raw.strip_prefix("hf.co/"))
        .or_else(|| lower_raw.strip_prefix("huggingface/"))
        .or_else(|| lower_raw.strip_prefix("huggingface.co/"))
        .or_else(|| lower_raw.strip_prefix("local/"))
        .or_else(|| lower_raw.strip_prefix("ollama/"))
    {
        (rest, true)
    } else {
        (lower_raw.as_str(), false)
    };
    if lower.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<String> = Vec::new();
    let mut push = |v: String| {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    };

    // 1. Direct normalized `owner/model` (or bare `model`) variants.
    for v in expand_hf_model_variants(lower) {
        push(v);
    }

    // 2. Rewrite Hugging Face org aliases to OpenRouter's canonical vendor prefix.
    for &(hf_org, or_org) in HF_ORG_ALIASES {
        if let Some(rest) = lower.strip_prefix(hf_org) {
            for v in expand_hf_model_variants(&format!("{or_org}{rest}")) {
                push(v);
            }
        }
    }

    // 3. Strip known GGUF/quant packaging orgs (or uploader org when prefixed with `hf/`/`local/`/`ollama/`
    //    or when the repo name itself carries a GGUF suffix) so Step 3 can resolve
    //    `<vendor>/<normalized-model>` (e.g. `qwen/qwen3.5-9b`, `qwen/qwen3-8b`).
    let bare_source = HF_PACKAGING_ORGS
        .iter()
        .find_map(|org| lower.strip_prefix(org))
        .or_else(|| had_repo_prefix.then(|| lower.split_once('/').map(|(_, m)| m)).flatten())
        .or_else(|| {
            lower.split_once('/').and_then(|(_, m)| {
                (m.ends_with("-gguf") || m.ends_with(".gguf")).then_some(m)
            })
        });
    if let Some(bare) = bare_source {
        if let Some((repo_part, file_part)) = bare.split_once('/') {
            // 3-segment HF path such as `hf/unsloth/Qwen3.5-9B-GGUF/Qwen3.5-9B-Q4_K_M.gguf`.
            for v in expand_hf_model_variants(repo_part) {
                push(v);
            }
            let file_name = file_part.rsplit('/').next().unwrap_or(file_part);
            for v in expand_hf_model_variants(file_name) {
                push(v);
            }
        } else {
            for v in expand_hf_model_variants(bare) {
                push(v);
            }
        }
    }

    out
}

fn strip_single_suffix(slug: &str) -> Option<&str> {
    let bytes = slug.as_bytes();
    // `-latest` (7 bytes)
    if bytes.len() > 7 && bytes[bytes.len() - 7..].eq_ignore_ascii_case(b"-latest") {
        return slug.get(..bytes.len() - 7);
    }
    // `-YYYY-MM-DD` (11 bytes)
    if bytes.len() > 11 {
        let b = &bytes[bytes.len() - 11..];
        if b[0] == b'-'
            && b[1] == b'2'
            && b[2] == b'0'
            && b[3].is_ascii_digit()
            && b[4].is_ascii_digit()
            && b[5] == b'-'
            && b[6].is_ascii_digit()
            && b[7].is_ascii_digit()
            && b[8] == b'-'
            && b[9].is_ascii_digit()
            && b[10].is_ascii_digit()
        {
            return slug.get(..bytes.len() - 11);
        }
    }
    // `-YYYYMMDD` (9 bytes)
    if bytes.len() > 9 {
        let b = &bytes[bytes.len() - 9..];
        if b[0] == b'-'
            && b[1] == b'2'
            && b[2] == b'0'
            && b[3..9].iter().all(u8::is_ascii_digit)
        {
            return slug.get(..bytes.len() - 9);
        }
    }
    // `-YYMM` release suffix (5 bytes, e.g. `-2506`, `-2507`, `-2407`)
    if bytes.len() > 5 {
        let b = &bytes[bytes.len() - 5..];
        if b[0] == b'-' && b[1..5].iter().all(u8::is_ascii_digit) {
            let yy = (b[1] - b'0') * 10 + (b[2] - b'0');
            let mm = (b[3] - b'0') * 10 + (b[4] - b'0');
            if (20..=39).contains(&yy) && (1..=12).contains(&mm) {
                return slug.get(..bytes.len() - 5);
            }
        }
    }
    // `-preview-MM-DD` (14 bytes)
    if bytes.len() > 14 {
        let b = &bytes[bytes.len() - 14..];
        if b[..9].eq_ignore_ascii_case(b"-preview-")
            && b[9].is_ascii_digit()
            && b[10].is_ascii_digit()
            && b[11] == b'-'
            && b[12].is_ascii_digit()
            && b[13].is_ascii_digit()
        {
            return slug.get(..bytes.len() - 14);
        }
    }
    // `-preview` (8 bytes)
    if bytes.len() > 8 && bytes[bytes.len() - 8..].eq_ignore_ascii_case(b"-preview") {
        return slug.get(..bytes.len() - 8);
    }
    None
}

fn strip_model_version_suffixes(slug: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = slug;
    while let Some(next) = strip_single_suffix(cur) {
        if next.is_empty() || next == cur {
            break;
        }
        out.push(next.to_owned());
        cur = next;
    }
    out
}

/// Convert Anthropic hyphenated minor versions like `claude-sonnet-4-5`,
/// `anthropic/claude-opus-4-6`, or `claude-3-7-sonnet` into dotted style
/// (`claude-sonnet-4.5`, `anthropic/claude-opus-4.6`, `claude-3.7-sonnet`).
fn anthropic_hyphen_version_to_dot(slug: &str) -> Option<String> {
    let lower = slug.to_ascii_lowercase();
    if !lower.contains("claude-") {
        return None;
    }
    let bytes = slug.as_bytes();
    let mut out = String::with_capacity(slug.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-'
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && (i < 2 || !bytes[i - 2].is_ascii_digit())
            && (i + 2 == bytes.len() || !bytes[i + 2].is_ascii_digit())
        {
            out.push('.');
            changed = true;
        } else {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    changed.then_some(out)
}
