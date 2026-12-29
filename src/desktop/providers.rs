//! Workspace-scoped provider configuration. Secrets are never projected into View.
use super::helpers::{self, Result};
use ai_personas::provider::AccessMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Cap Anthropic catalog default `max_tokens` to avoid reserving 32K-64K OTPM
/// per concurrent persona turn and tripping Anthropic rate limits.
const ANTHROPIC_DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8192;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const CATALOGUE_PAGE_TIMEOUT: Duration = Duration::from_secs(20);
const KEY_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOGUE_PAGES: usize = 32;
const MAX_CATALOGUE_MODELS: usize = 10_000;
const MAX_CATALOGUE_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_KEY_QUOTA_BODY_BYTES: usize = 1024 * 1024;

static PROVIDER_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static PROVIDER_HTTP_CLIENT_INIT: Mutex<()> = Mutex::new(());
static PROVIDER_HTTP_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static PROVIDER_HTTP_RUNTIME_INIT: Mutex<()> = Mutex::new(());

fn provider_http_client() -> Result<&'static reqwest::Client> {
    if let Some(client) = PROVIDER_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let _guard = PROVIDER_HTTP_CLIENT_INIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = PROVIDER_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let client = ai_personas::http_fetch::client_builder_for_remote_https(reqwest::Client::builder())
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_DEFAULT_TIMEOUT)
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
    let _guard = PROVIDER_HTTP_RUNTIME_INIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(runtime) = PROVIDER_HTTP_RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("desktop-provider-http")
        .enable_all()
        .build()
        .map_err(helpers::io)?;
    let _ = PROVIDER_HTTP_RUNTIME.set(runtime);
    PROVIDER_HTTP_RUNTIME
        .get()
        .ok_or_else(|| "Could not initialize provider runtime.".into())
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    read_err: &str,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!(
            "{read_err} (response exceeds {} MiB limit).",
            (max_bytes / (1024 * 1024)).max(1)
        ));
    }
    let initial_cap = response
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| n.min(max_bytes).min(256 * 1024));
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response.chunk().await.map_err(|_| read_err)? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "{read_err} (response exceeds {} MiB limit).",
                (max_bytes / (1024 * 1024)).max(1)
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Name only a recognized transport profile, not a credential file or account.
/// Unknown or historical profiles can still be inspected on the exact receipt.
pub(super) fn transport_label(profile: &str) -> Option<&'static str> {
    AccessMode::ALL
        .into_iter()
        .find(|mode| mode.profile() == profile)
        .map(|mode| match mode {
            AccessMode::ChatgptOAuth => "ChatGPT OAuth",
            AccessMode::SiwcOAuth => "OpenAI OAuth",
            AccessMode::PlatformApiKey => "OpenAI API key",
            AccessMode::OpenRouterApiKey => "OpenRouter API key",
            AccessMode::AnthropicApiKey => "Anthropic API key",
            AccessMode::OpenCodeApiKey => "OpenCode API key",
            AccessMode::LocalLlm => "Local LLM",
            AccessMode::ColabCli => "Google Colab CLI",
            AccessMode::GeminiApiKey => "Google Gemini API key",
            AccessMode::RemoteEndpoint => "Remote GPU endpoint",
            AccessMode::Acp => "ACP CLI harness",
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProvider { OpenAi, OpenRouter, Anthropic, OpenCode, Gemini }
impl ApiProvider {
    pub fn label(self) -> &'static str { match self {
        Self::OpenAi => "OpenAI", Self::OpenRouter => "OpenRouter", Self::Anthropic => "Anthropic", Self::OpenCode => "OpenCode", Self::Gemini => "Google Gemini",
    }}
    fn models_url(self) -> &'static str { match self {
        Self::OpenAi => "https://api.openai.com/v1/models",
        Self::OpenRouter => "https://openrouter.ai/api/v1/models",
        Self::Anthropic => "https://api.anthropic.com/v1/models",
        Self::OpenCode => "https://opencode.ai/inference/v1/models",
        Self::Gemini => "https://generativelanguage.googleapis.com/v1beta/models",
    }}
}

/// Metadata only; does not generate tokens or treat model listing as inference verification.
pub fn catalogue(provider: ApiProvider, key: String, cancel: helpers::Cancel) -> Result<Value> {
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
            let response = client
                .get("https://openrouter.ai/api/v1/key")
                .timeout(KEY_CHECK_TIMEOUT)
                .bearer_auth(&key)
                .send()
                .await
                .map_err(|_| "Could not check the OpenRouter key.")?;
            helpers::require(response.status().is_success(), &format!("OpenRouter key verification returned HTTP {}.", response.status().as_u16()))?;
        }
        let mut after = None;
        let mut seen = BTreeSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            let mut request = client.get(provider.models_url()).timeout(CATALOGUE_PAGE_TIMEOUT);
            if provider == ApiProvider::Anthropic {
                request = request.header("x-api-key", &key).header("anthropic-version", "2026-10-21");
                if let Some(cursor) = &after { request = request.query(&[("after_id", cursor)]); }
            } else if provider == ApiProvider::Gemini {
                request = request.header("x-goog-api-key", &key);
                if let Some(cursor) = &after { request = request.query(&[("pageToken", cursor)]); }
            } else { request = request.bearer_auth(&key); }
            let response = request.send().await.map_err(|_| format!("Could not reach {}. Check your connection or use manual model entry.", provider.label()))?;
            helpers::require(response.status().is_success(), &format!("{} model discovery returned HTTP {}. Check the API key and account access.", provider.label(), response.status().as_u16()))?;
            let bytes = read_bounded_body(response, MAX_CATALOGUE_BODY_BYTES, "Could not read the model catalogue.").await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| "The provider returned an invalid model catalogue.")?;
            if provider == ApiProvider::Gemini {
                let data = value["models"].as_array().ok_or("The Gemini catalogue is missing its models list.")?;
                for m in data {
                    if models.len() >= MAX_CATALOGUE_MODELS {
                        break;
                    }
                    let raw_name = m["name"].as_str().unwrap_or("");
                    let id = raw_name.strip_prefix("models/").unwrap_or(raw_name).trim();
                    if id.is_empty() || id.chars().any(char::is_whitespace) {
                        continue;
                    }
                    models.push(json!({
                        "slug": id,
                        "display_name": m["displayName"].as_str().unwrap_or(id),
                        "description": m["description"].as_str().unwrap_or("Listed by Google Gemini"),
                        "default_effort": "default",
                        "efforts": [],
                        "max_output_tokens": m["outputTokenLimit"],
                        "context_length": m["inputTokenLimit"],
                        "is_free": false,
                    }));
                }
                if pages >= MAX_CATALOGUE_PAGES || models.len() >= MAX_CATALOGUE_MODELS {
                    break;
                }
                let Some(next_token) = value["nextPageToken"].as_str().filter(|s| !s.is_empty()) else {
                    break;
                };
                helpers::require(seen.insert(next_token.to_owned()), "The Gemini catalogue repeated a page.")?;
                after = Some(next_token.to_owned());
                continue;
            }
            let data = value["data"].as_array().ok_or("The provider catalogue is missing its model list.")?;
            for m in data {
                if models.len() >= MAX_CATALOGUE_MODELS {
                    break;
                }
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
            if provider != ApiProvider::Anthropic
                || value["has_more"] != true
                || pages >= MAX_CATALOGUE_PAGES
                || models.len() >= MAX_CATALOGUE_MODELS
            {
                break;
            }
            let cursor = value["last_id"].as_str().ok_or("The provider catalogue omitted its next page cursor.")?.to_owned();
            helpers::require(seen.insert(cursor.clone()), "The provider catalogue repeated a page.")?;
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
        helpers::require(
            response.status().is_success(),
            &format!(
                "OpenRouter pricing catalogue returned HTTP {}.",
                response.status().as_u16()
            ),
        )?;
        let bytes = read_bounded_body(
            response,
            MAX_CATALOGUE_BODY_BYTES,
            "Could not read OpenRouter pricing catalogue.",
        )
        .await?;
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
        helpers::require(
            response.status().is_success(),
            &format!(
                "OpenRouter key check returned HTTP {}.",
                response.status().as_u16()
            ),
        )?;
        let bytes = read_bounded_body(
            response,
            MAX_KEY_QUOTA_BODY_BYTES,
            "Could not read OpenRouter key metadata.",
        )
        .await?;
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
