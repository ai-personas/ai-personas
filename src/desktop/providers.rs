//! Workspace-scoped provider configuration. Secrets are never projected into View.
use super::journal::{self, Journal, Result};
use ai_personas::provider::{AccessMode, DirectSettings};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// Cap Anthropic catalog default `max_tokens` to avoid reserving 32K-64K OTPM
/// per concurrent persona turn and tripping Anthropic rate limits.
const ANTHROPIC_DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8192;

static PROVIDER_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static PROVIDER_HTTP_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn provider_http_client() -> Result<&'static reqwest::Client> {
    if let Some(client) = PROVIDER_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "Could not initialize provider connection.")?;
    let _ = PROVIDER_HTTP_CLIENT.set(client);
    PROVIDER_HTTP_CLIENT
        .get()
        .ok_or_else(|| "Could not initialize provider connection.".into())
}

fn provider_http_runtime() -> Result<&'static tokio::runtime::Runtime> {
    if let Some(runtime) = PROVIDER_HTTP_RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("desktop-provider-http")
        .enable_all()
        .build()
        .map_err(journal::io)?;
    let _ = PROVIDER_HTTP_RUNTIME.set(runtime);
    PROVIDER_HTTP_RUNTIME
        .get()
        .ok_or_else(|| "Could not initialize provider runtime.".into())
}

/// Name only a recognized transport profile, not a credential file or account.
/// Unknown or historical profiles can still be inspected on the exact receipt.
pub(super) fn transport_label(profile: &str) -> Option<&'static str> {
    if let Some(mode) = AccessMode::ALL.into_iter().find(|mode| mode.profile() == profile) {
        return Some(match mode {
            AccessMode::ChatgptOAuth => "ChatGPT OAuth",
            AccessMode::SiwcOAuth => "OpenAI OAuth",
            AccessMode::PlatformApiKey => "OpenAI API key",
            AccessMode::OpenRouterApiKey => "OpenRouter API key",
            AccessMode::AnthropicApiKey => "Anthropic API key",
            AccessMode::OpenCodeApiKey => "OpenCode API key",
            AccessMode::LocalLlm => "Local LLM",
            AccessMode::ColabCli => "Google Colab CLI",
        });
    }
    match profile {
        "anthropic_messages_v1" | "anthropic_messages_v2" => Some("Anthropic"),
        "local_llm_chat_v1" | "local_llm_chat_v2" => Some("Local LLM"),
        "colab_cli_chat_v1" => Some("Google Colab CLI"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProvider { OpenAi, OpenRouter, Anthropic, OpenCode }
impl ApiProvider {
    pub const ALL: [Self; 4] = [Self::OpenAi, Self::OpenRouter, Self::Anthropic, Self::OpenCode];
    pub fn label(self) -> &'static str { match self {
        Self::OpenAi => "OpenAI", Self::OpenRouter => "OpenRouter", Self::Anthropic => "Anthropic", Self::OpenCode => "OpenCode",
    }}
    pub fn mode(self) -> AccessMode { match self {
        Self::OpenAi => AccessMode::PlatformApiKey, Self::OpenRouter => AccessMode::OpenRouterApiKey,
        Self::Anthropic => AccessMode::AnthropicApiKey, Self::OpenCode => AccessMode::OpenCodeApiKey,
    }}
    fn models_url(self) -> &'static str { match self {
        Self::OpenAi => "https://api.openai.com/v1/models",
        Self::OpenRouter => "https://openrouter.ai/api/v1/models",
        Self::Anthropic => "https://api.anthropic.com/v1/models",
        Self::OpenCode => "https://opencode.ai/inference/v1/models",
    }}
    fn prefix(self) -> String { format!("PERSONAS_{}", self.mode().destination().to_ascii_uppercase()) }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub model: String,
    pub effort: String,
    pub max_output_tokens: Option<u64>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configuration {
    pub selected: Option<ApiProvider>,
    pub defaults: BTreeMap<ApiProvider, Selection>,
}
// Intentionally no Debug implementation and no place in the public UI state.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials { keys: BTreeMap<ApiProvider, String> }
impl Credentials {
    pub fn load(j: &Journal) -> Result<Self> {
        j.read("provider-credentials.json")?.map(|raw| serde_json::from_slice(&raw)
            .map_err(|_| "The private provider credential file is invalid.".into())).unwrap_or_else(|| Ok(Self::default()))
    }
    pub fn configured(&self) -> BTreeSet<ApiProvider> { self.keys.keys().copied().collect() }
    pub fn key(&self, provider: ApiProvider) -> Result<String> {
        self.keys.get(&provider).cloned().ok_or_else(|| format!("Add the {} API key in Workspace settings.", provider.label()))
    }
    pub fn save_key(&mut self, j: &Journal, provider: ApiProvider, key: String) -> Result<()> {
        journal::require(!key.is_empty() && key.bytes().all(|c| c.is_ascii_graphic()), "Enter a nonempty API key without spaces.")?;
        let mut next = self.keys.clone(); next.insert(provider, key);
        j.write("provider-credentials.json", &Self { keys:next.clone() })?;
        self.keys = next;
        Ok(())
    }
    pub fn remove(&mut self, j: &Journal, provider: ApiProvider) -> Result<()> {
        let mut next = self.keys.clone(); next.remove(&provider);
        j.write("provider-credentials.json", &Self { keys:next.clone() })?;
        self.keys = next;
        Ok(())
    }
    fn binding(provider: ApiProvider, key: &str) -> String {
        // This is a local credential fingerprint, never a claimed provider account ID.
        format!("desktop-key:{}:{}", provider.mode().destination(), hex::encode(Sha256::digest(key.as_bytes())))
    }
    pub fn settings(&self, provider: ApiProvider, selection: &Selection) -> Result<DirectSettings> {
        let binding = Self::binding(provider, &self.key(provider)?);
        let prefix = provider.prefix();
        let settings: DirectSettings = serde_json::from_value(json!({
            "mode":provider.mode(), "model":selection.model, "effort":selection.effort,
            "max_output_tokens":selection.max_output_tokens,
            "credentials":{"kind":"api_key","key_env":{"env":format!("{prefix}_API_KEY")},"account_env":{"env":format!("{prefix}_BINDING")}},
            "evidence":{"mode":provider.mode(),"model":selection.model,"efforts":[],
                "account_env":{"env":format!("{prefix}_BINDING")},"account_sha256":hex::encode(Sha256::digest(binding.as_bytes())),
                "transport_profile":provider.mode().profile()}
        })).map_err(|_| "Provider settings could not be constructed.".to_owned())?;
        settings.validate().map_err(|e| e.to_string())?;
        Ok(settings)
    }
    pub fn environment(&self, required: &[DirectSettings]) -> Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        for settings in required {
            if matches!(settings.mode, AccessMode::LocalLlm | AccessMode::ColabCli) {
                if let Some(url) = settings.endpoint_url.as_deref() {
                    ai_personas::local_llm::normalize_loopback_endpoint_base(url)?;
                }
                continue;
            }
            let provider = ApiProvider::ALL.into_iter().find(|p| p.mode() == settings.mode).ok_or("The workspace uses an unsupported credential route.")?;
            let key = self.key(provider)?;
            let binding = Self::binding(provider, &key);
            journal::require(settings.evidence.account_sha256 == hex::encode(Sha256::digest(binding.as_bytes())),
                "The saved API key differs from this workspace's current binding. Apply the provider connection in Settings, or restore the bound key.")?;
            let expected = self.settings(provider, &Selection { model:settings.model.clone(), effort:settings.effort.clone(), max_output_tokens:settings.max_output_tokens })?;
            journal::require(serde_json::to_value(&expected.credentials).ok() == serde_json::to_value(&settings.credentials).ok(), "The workspace uses different credential references.")?;
            env.insert(format!("{}_API_KEY", provider.prefix()), key);
            env.insert(format!("{}_BINDING", provider.prefix()), binding);
        }
        Ok(env)
    }
}
impl Configuration {
    pub fn load(j: &Journal) -> Result<Self> {
        j.read("provider-settings.json")?.map(|raw| serde_json::from_slice(&raw)
            .map_err(|_| "The provider settings file is invalid.".into())).unwrap_or_else(|| Ok(Self::default()))
    }
    pub fn save(&self, j: &Journal) -> Result<()> { j.write("provider-settings.json", self) }
}

/// Metadata only; does not generate tokens or treat model listing as inference verification.
pub fn catalogue(provider: ApiProvider, key: String, cancel: super::helpers::Cancel) -> Result<Value> {
    let client = provider_http_client()?;
    let runtime = provider_http_runtime()?;
    runtime.block_on(async move {
      tokio::select! {
        biased;
        _ = async { while !cancel.load(std::sync::atomic::Ordering::Acquire) { tokio::time::sleep(std::time::Duration::from_millis(50)).await; } } => Err("Model loading cancelled.".into()),
        result = async {
        let mut models = Vec::new();
        if provider == ApiProvider::OpenRouter {
            // The model catalogue is public; verify this key separately.
            let response = client.get("https://openrouter.ai/api/v1/key").bearer_auth(&key)
                .send().await.map_err(|_| "Could not check the OpenRouter key.")?;
            journal::require(response.status().is_success(), &format!("OpenRouter key verification returned HTTP {}.", response.status().as_u16()))?;
        }
        let mut after = None;
        let mut seen = BTreeSet::new();
        loop {
            let mut request = client.get(provider.models_url());
            if provider == ApiProvider::Anthropic {
                request = request.header("x-api-key", &key).header("anthropic-version", "2026-10-21");
                if let Some(cursor) = &after { request = request.query(&[("after_id", cursor)]); }
            } else { request = request.bearer_auth(&key); }
            let response = request.send().await.map_err(|_| format!("Could not reach {}. Check your connection or use manual model entry.", provider.label()))?;
            journal::require(response.status().is_success(), &format!("{} model discovery returned HTTP {}. Check the API key and account access.", provider.label(), response.status().as_u16()))?;
            let bytes = response.bytes().await.map_err(|_| "Could not read the model catalogue.")?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| "The provider returned an invalid model catalogue.")?;
            let data = value["data"].as_array().ok_or("The provider catalogue is missing its model list.")?;
            for m in data {
                let id = m["id"].as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace)).ok_or("The provider returned an invalid model ID.")?;
                let is_free = provider == ApiProvider::OpenRouter
                    && (id.ends_with(":free")
                        || (parse_per_token_to_per_m(&m["pricing"]["prompt"]) == Some(0.0)
                            && parse_per_token_to_per_m(&m["pricing"]["completion"]) == Some(0.0)));
                let max_output_tokens = if provider == ApiProvider::Anthropic {
                    Value::from(
                        m["max_tokens"]
                            .as_u64()
                            .filter(|&n| n > 0)
                            .map_or(ANTHROPIC_DEFAULT_MAX_OUTPUT_TOKENS, |n| {
                                n.min(ANTHROPIC_DEFAULT_MAX_OUTPUT_TOKENS)
                            }),
                    )
                } else {
                    m["max_tokens"].clone()
                };
                models.push(json!({
                    "slug": id,
                    "display_name": m["display_name"].as_str().or(m["name"].as_str()).unwrap_or(id),
                    "description": m["description"].as_str().unwrap_or("Listed by provider"),
                    "default_effort": "default",
                    "efforts": [],
                    "max_output_tokens": max_output_tokens,
                    "context_length": m["context_length"],
                    "is_free": is_free,
                }));
            }
            if provider != ApiProvider::Anthropic || value["has_more"] != true { break; }
            let cursor = value["last_id"].as_str().ok_or("The provider catalogue omitted its next page cursor.")?.to_owned();
            journal::require(seen.insert(cursor.clone()), "The provider catalogue repeated a page.")?;
            after = Some(cursor);
        }
        models.sort_by(|a,b| a["slug"].as_str().cmp(&b["slug"].as_str()));
        Ok(json!({"models":models,"provider":provider,"inference_verified":false}))
        } => result,
      }
    })
}

/// Live per-token market pricing (USD per 1M tokens) fetched from a public catalogue.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CatalogModelPrice {
    pub input_per_m: f64,
    #[serde(default)]
    pub cached_read_per_m: Option<f64>,
    #[serde(default)]
    pub cache_write_per_m: Option<f64>,
    pub output_per_m: f64,
    #[serde(default)]
    pub is_free: bool,
    #[serde(default)]
    pub context_length: Option<u64>,
}

/// Live OpenRouter API key credit & tier metadata from `/api/v1/key` (never contains secret).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OpenRouterKeyQuota {
    pub label: Option<String>,
    pub is_free_tier: bool,
    pub usage_usd: f64,
    pub usage_daily_usd: f64,
    pub usage_weekly_usd: f64,
    pub usage_monthly_usd: f64,
    pub limit_usd: Option<f64>,
    pub limit_remaining_usd: Option<f64>,
    /// OpenRouter documents 50 free requests/day on free-tier accounts and 1,000/day with >=10 credits.
    pub free_daily_cap: Option<u64>,
    /// One-way SHA-256 account binding hashes for this local key (never contains the secret).
    #[serde(default)]
    pub matched_account_hashes: Vec<String>,
    pub fetched_at_unix: u64,
}

fn parse_per_token_to_per_m(val: &Value) -> Option<f64> {
    let raw = match val {
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    if !raw.is_finite() || raw < 0.0 {
        return None;
    }
    Some(raw * 1_000_000.0)
}

/// Fetch live public model pricing from OpenRouter `/api/v1/models` (no credentials sent).
pub fn fetch_openrouter_market_pricing() -> Result<BTreeMap<String, CatalogModelPrice>> {
    let client = provider_http_client()?;
    let runtime = provider_http_runtime()?;
    runtime.block_on(async move {
        let response = client
            .get("https://openrouter.ai/api/v1/models")
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|_| "Could not reach OpenRouter pricing catalogue.")?;
        journal::require(
            response.status().is_success(),
            &format!(
                "OpenRouter pricing catalogue returned HTTP {}.",
                response.status().as_u16()
            ),
        )?;
        let bytes = response
            .bytes()
            .await
            .map_err(|_| "Could not read OpenRouter pricing catalogue.")?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "OpenRouter pricing catalogue returned invalid JSON.")?;
        let data = value["data"]
            .as_array()
            .ok_or("OpenRouter pricing catalogue is missing data array.")?;
        let mut out = BTreeMap::new();
        for m in data {
            let Some(id) = m["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let pricing = &m["pricing"];
            let parsed_input = parse_per_token_to_per_m(&pricing["prompt"]);
            let parsed_output = parse_per_token_to_per_m(&pricing["completion"]);
            let input_per_m = parsed_input.unwrap_or(0.0);
            let output_per_m = parsed_output.unwrap_or(0.0);
            let cached_read_per_m = parse_per_token_to_per_m(&pricing["input_cache_read"]);
            let cache_write_per_m = parse_per_token_to_per_m(&pricing["input_cache_write"]);
            let is_free = id.ends_with(":free")
                || (parsed_input == Some(0.0) && parsed_output == Some(0.0));
            out.insert(
                id.to_owned(),
                CatalogModelPrice {
                    input_per_m,
                    cached_read_per_m,
                    cache_write_per_m,
                    output_per_m,
                    is_free,
                    context_length: m["context_length"].as_u64(),
                },
            );
        }
        Ok(out)
    })
}

fn extract_openrouter_key_from_file(path: &std::path::Path) -> Option<String> {
    ai_personas::neural::platform_key::read_key_for_mode(AccessMode::OpenRouterApiKey, path).ok()
}

/// Locate all unique local OpenRouter API keys (env, default state key file, and
/// any workspace-configured key/credential files) without ever logging secrets.
pub fn locate_openrouter_keys(extra_files: &[std::path::PathBuf]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen_hashes = BTreeSet::new();
    let mut push_unique = |k: String| {
        let trimmed = k.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
            return;
        }
        let digest = hex::encode(Sha256::digest(trimmed.as_bytes()));
        if seen_hashes.insert(digest) {
            keys.push(trimmed.to_owned());
        }
    };

    for var in ["OPENROUTER_API_KEY", "PERSONAS_OPENROUTER_API_KEY"] {
        if let Ok(v) = std::env::var(var) {
            push_unique(v);
        }
    }
    if let Some(state_base) = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            ai_personas::platform::home_dir().map(|h| h.join(".local/state"))
        })
    {
        if let Some(k) = extract_openrouter_key_from_file(&state_base.join("ai-personas/keys/openrouter.key")) {
            push_unique(k);
        }
    }
    for path in extra_files {
        if let Some(k) = extract_openrouter_key_from_file(path) {
            push_unique(k);
        }
    }
    keys
}

/// Query live OpenRouter key quota and spend metadata from `/api/v1/key`.
pub fn fetch_openrouter_key_quota(key: &str) -> Result<OpenRouterKeyQuota> {
    let key = key.trim().to_owned();
    if key.is_empty() {
        return Err("No OpenRouter API key configured.".into());
    }
    let client = provider_http_client()?;
    let runtime = provider_http_runtime()?;
    runtime.block_on(async move {
        let response = client
            .get("https://openrouter.ai/api/v1/key")
            .timeout(std::time::Duration::from_secs(10))
            .bearer_auth(&key)
            .send()
            .await
            .map_err(|_| "Could not reach OpenRouter key endpoint.")?;
        journal::require(
            response.status().is_success(),
            &format!(
                "OpenRouter key check returned HTTP {}.",
                response.status().as_u16()
            ),
        )?;
        let bytes = response
            .bytes()
            .await
            .map_err(|_| "Could not read OpenRouter key metadata.")?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "OpenRouter key endpoint returned invalid JSON.")?;
        let d = &value["data"];
        let is_free_tier = d["is_free_tier"].as_bool().unwrap_or(false);
        let limit_usd = d["limit"].as_f64();
        let limit_remaining_usd = d["limit_remaining"].as_f64();
        let free_daily_cap = if is_free_tier { Some(50) } else { Some(1000) };
        let key_sha = hex::encode(Sha256::digest(key.as_bytes()));
        let matched_account_hashes = vec![
            hex::encode(Sha256::digest(
                format!("studio-openrouter-key:{key_sha}").as_bytes(),
            )),
            hex::encode(Sha256::digest(
                format!("desktop-key:openrouter:{key_sha}").as_bytes(),
            )),
        ];
        let fetched_at_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|dur| dur.as_secs())
            .unwrap_or(0);
        Ok(OpenRouterKeyQuota {
            label: d["label"].as_str().filter(|s| !s.is_empty()).map(ToOwned::to_owned),
            is_free_tier,
            usage_usd: d["usage"].as_f64().unwrap_or(0.0),
            usage_daily_usd: d["usage_daily"].as_f64().unwrap_or(0.0),
            usage_weekly_usd: d["usage_weekly"].as_f64().unwrap_or(0.0),
            usage_monthly_usd: d["usage_monthly"].as_f64().unwrap_or(0.0),
            limit_usd,
            limit_remaining_usd,
            free_daily_cap,
            matched_account_hashes,
            fetched_at_unix,
        })
    })
}
