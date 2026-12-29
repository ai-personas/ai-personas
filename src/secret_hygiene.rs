//! Secret hygiene: live-credential collection, high-precision secret scanning,
//! idempotent redaction, URL userinfo scrubbing, environment filtering, and
//! export-border disclosure reporting.

use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::OnceLock;
use url::Url;
use zip::ZipArchive;

const MIN_LIVE_SECRET_BYTES: usize = 12;
const MAX_ZIP_MEMBERS: usize = 256;
const MAX_ZIP_MEMBER_BYTES: usize = 8 * 1024 * 1024;
const MAX_ZIP_DEPTH: usize = 2;
const MAX_ZIP_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;
const MAX_PEM_BLOCK_BYTES: usize = 32 * 1024;
const MAX_DISPLAYED_FINDINGS: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    LiveRuntimeEnvSecret,
    LiveProviderCredential,
    OpenAiApiKey,
    AnthropicApiKey,
    OpenRouterApiKey,
    XaiApiKey,
    GroqApiKey,
    PerplexityApiKey,
    GitHubToken,
    AwsAccessKeyId,
    AwsSecretAccessKey,
    GoogleApiKey,
    GoogleOAuthToken,
    AiPersonasToken,
    HuggingFaceToken,
    StripeLiveKey,
    SlackToken,
    GitLabToken,
    PackageRegistryToken,
    PemPrivateKey,
    AuthorizationHeader,
    ApiKeyHeader,
    BearerToken,
    JwtToken,
    UrlUserinfo,
    UninspectedArchiveContent,
}

impl SecretKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LiveRuntimeEnvSecret => "live_runtime_env_secret",
            Self::LiveProviderCredential => "live_provider_credential",
            Self::OpenAiApiKey => "open_ai_api_key",
            Self::AnthropicApiKey => "anthropic_api_key",
            Self::OpenRouterApiKey => "open_router_api_key",
            Self::XaiApiKey => "xai_api_key",
            Self::GroqApiKey => "groq_api_key",
            Self::PerplexityApiKey => "perplexity_api_key",
            Self::GitHubToken => "git_hub_token",
            Self::AwsAccessKeyId => "aws_access_key_id",
            Self::AwsSecretAccessKey => "aws_secret_access_key",
            Self::GoogleApiKey => "google_api_key",
            Self::GoogleOAuthToken => "google_oauth_token",
            Self::AiPersonasToken => "ai_personas_token",
            Self::HuggingFaceToken => "hugging_face_token",
            Self::StripeLiveKey => "stripe_live_key",
            Self::SlackToken => "slack_token",
            Self::GitLabToken => "git_lab_token",
            Self::PackageRegistryToken => "package_registry_token",
            Self::PemPrivateKey => "pem_private_key",
            Self::AuthorizationHeader => "authorization_header",
            Self::ApiKeyHeader => "api_key_header",
            Self::BearerToken => "bearer_token",
            Self::JwtToken => "jwt_token",
            Self::UrlUserinfo => "url_userinfo",
            Self::UninspectedArchiveContent => "uninspected_archive_content",
        }
    }

    const fn priority(self) -> u8 {
        match self {
            Self::LiveProviderCredential => 0,
            Self::LiveRuntimeEnvSecret => 1,
            Self::PemPrivateKey => 2,
            Self::OpenAiApiKey
            | Self::AnthropicApiKey
            | Self::OpenRouterApiKey
            | Self::XaiApiKey
            | Self::GroqApiKey
            | Self::PerplexityApiKey
            | Self::GitHubToken
            | Self::AwsAccessKeyId
            | Self::AwsSecretAccessKey
            | Self::GoogleApiKey
            | Self::GoogleOAuthToken
            | Self::AiPersonasToken
            | Self::HuggingFaceToken
            | Self::StripeLiveKey
            | Self::SlackToken
            | Self::GitLabToken
            | Self::PackageRegistryToken => 3,
            Self::JwtToken => 4,
            Self::UrlUserinfo => 5,
            Self::AuthorizationHeader | Self::ApiKeyHeader => 6,
            Self::BearerToken => 7,
            Self::UninspectedArchiveContent => 8,
        }
    }

    fn redaction_tag(self) -> String {
        format!("[REDACTED:{}]", self.as_str())
    }
}

impl fmt::Display for SecretKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFinding {
    pub kind: SecretKind,
    pub location: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub redacted_preview: String,
    pub sha256_prefix: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub findings: Vec<SecretFinding>,
}

impl ScanReport {
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn merge(&mut self, other: ScanReport) {
        self.findings.extend(other.findings);
    }

    pub fn format_block_error(&self, surface: &str, override_hint: &str) -> String {
        let total = self.findings.len();
        let mut out = format!(
            "Blocked {surface}: detected {total} potential secret finding{}:\n",
            if total == 1 { "" } else { "s" }
        );
        for finding in self.findings.iter().take(MAX_DISPLAYED_FINDINGS) {
            out.push_str("  - ");
            out.push_str(finding.kind.as_str());
            out.push_str(" at ");
            out.push_str(&finding.location);
            if let Some(line) = finding.line {
                out.push(':');
                out.push_str(&line.to_string());
            }
            out.push_str(" (");
            out.push_str(&finding.redacted_preview);
            out.push_str(", sha256:");
            out.push_str(&finding.sha256_prefix);
            out.push_str(")\n");
        }
        if total > MAX_DISPLAYED_FINDINGS {
            let extra = total - MAX_DISPLAYED_FINDINGS;
            out.push_str(&format!(
                "  ... and {extra} additional finding{}.\n",
                if extra == 1 { "" } else { "s" }
            ));
        }
        let hint = override_hint.trim();
        if !hint.is_empty() {
            out.push_str(hint);
        } else if out.ends_with('\n') {
            out.pop();
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionResult {
    pub text: String,
    pub redacted_count: usize,
    pub kinds: Vec<SecretKind>,
}

#[derive(Clone)]
struct LiveSecretEntry {
    value: String,
    kind: SecretKind,
}

#[derive(Clone, Default)]
pub struct LiveSecretSet {
    entries: Vec<LiveSecretEntry>,
}

impl fmt::Debug for LiveSecretSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted {} secrets>", self.entries.len())
    }
}

impl LiveSecretSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn insert(&mut self, value: &str, kind: SecretKind) {
        let trimmed = value.trim();
        if trimmed.len() < MIN_LIVE_SECRET_BYTES || is_fallback_placeholder_secret(trimmed) {
            return;
        }
        if let Some(existing) = self.entries.iter_mut().find(|e| e.value == trimmed) {
            if kind.priority() < existing.kind.priority() {
                existing.kind = kind;
            }
            return;
        }
        self.entries.push(LiveSecretEntry {
            value: trimmed.to_owned(),
            kind,
        });
        self.entries.sort_by(|a, b| {
            b.value
                .len()
                .cmp(&a.value.len())
                .then_with(|| a.value.cmp(&b.value))
        });
    }

    pub fn insert_runtime_env(&mut self, value: &str) {
        self.insert(value, SecretKind::LiveRuntimeEnvSecret);
    }

    pub fn insert_provider_credential(&mut self, value: &str) {
        self.insert(value, SecretKind::LiveProviderCredential);
    }

    pub fn extend(&mut self, other: &LiveSecretSet) {
        for entry in &other.entries {
            self.insert(&entry.value, entry.kind);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportBorderReport {
    pub border: String,
    pub included: Vec<String>,
    pub excluded_local_only: Vec<String>,
    pub secret_scan_status: String,
    pub overridden_findings: usize,
}

impl ExportBorderReport {
    pub fn clean(
        border: impl Into<String>,
        included: Vec<String>,
        excluded_local_only: Vec<String>,
    ) -> Self {
        Self {
            border: border.into(),
            included,
            excluded_local_only,
            secret_scan_status: "clean".to_owned(),
            overridden_findings: 0,
        }
    }

    pub fn overridden(
        border: impl Into<String>,
        included: Vec<String>,
        excluded_local_only: Vec<String>,
        overridden_findings: usize,
    ) -> Self {
        Self {
            border: border.into(),
            included,
            excluded_local_only,
            secret_scan_status: "overridden".to_owned(),
            overridden_findings,
        }
    }

    pub fn blocked(
        border: impl Into<String>,
        included: Vec<String>,
        excluded_local_only: Vec<String>,
    ) -> Self {
        Self {
            border: border.into(),
            included,
            excluded_local_only,
            secret_scan_status: "blocked".to_owned(),
            overridden_findings: 0,
        }
    }
}

fn is_fallback_placeholder_secret(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ai-personas-local-llm" | "ai-personas-colab-cli" | "local-llm" | "colab-cli"
    )
}

/// Returns `true` if the environment variable name is a known secret,
/// provider credential, cloud account/route key, or credential-suffixed key
/// that should be stripped from child command environments.
pub fn is_secret_env_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("PERSONAS_SIWC_") || upper.starts_with("COLAB_CLI_") {
        return true;
    }
    if matches!(
        upper.as_str(),
        "API_KEY"
            | "SECRET"
            | "TOKEN"
            | "PASSWORD"
            | "PERSONAS_OPENAI_API_KEY"
            | "PERSONAS_OPENAI_BINDING"
            | "PERSONAS_OPENROUTER_API_KEY"
            | "PERSONAS_OPENROUTER_BINDING"
            | "PERSONAS_ANTHROPIC_API_KEY"
            | "PERSONAS_ANTHROPIC_BINDING"
            | "PERSONAS_OPENCODE_API_KEY"
            | "PERSONAS_OPENCODE_BINDING"
            | "PERSONAS_LOCAL_LLM_API_KEY"
            | "PERSONAS_LOCAL_LLM_BINDING"
            | "AI_PERSONAS_LOCAL_LLM_URL"
            | "AI_PERSONAS_LOCAL_LLM_MODEL"
            | "AI_PERSONAS_LOCAL_LLM_API_KEY"
            | "PERSONAS_COLAB_CLI_API_KEY"
            | "PERSONAS_COLAB_CLI_BINDING"
            | "AI_PERSONAS_COLAB_URL"
            | "AI_PERSONAS_COLAB_MODEL"
            | "AI_PERSONAS_COLAB_API_KEY"
            | "AI_PERSONAS_COLAB_BIN"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "GOOGLE_APPLICATION_CREDENTIALS_JSON"
            | "GOOGLE_CREDENTIALS"
            | "GOOGLE_AUTH_CREDENTIALS"
            | "GOOGLE_IMPERSONATE_SERVICE_ACCOUNT"
            | "GOOGLE_API_CERTIFICATE_CONFIG"
            | "GOOGLE_CLOUD_QUOTA_PROJECT"
            | "GOOGLE_CLOUD_PROJECT"
            | "GCLOUD_PROJECT"
            | "CLOUDSDK_CONFIG"
            | "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"
            | "CLOUDSDK_CONTEXT_AWARE_CERTIFICATE_CONFIG_FILE_PATH"
            | "CLOUDSDK_CORE_ACCOUNT"
            | "PYTHON_KEYRING_BACKEND"
            | "COLAB_CLI_PUBLIC_API"
            | "COLAB_RELEASE_TAG"
            | "OPENAI_API_KEY"
            | "OPENAI_BASE_URL"
            | "OPENROUTER_API_KEY"
            | "ANTHROPIC_API_KEY"
            | "OPENCODE_API_KEY"
            | "GEMINI_API_KEY"
            | "GOOGLE_API_KEY"
            | "AZURE_OPENAI_API_KEY"
            | "AZURE_CLIENT_SECRET"
            | "HF_TOKEN"
            | "HUGGING_FACE_HUB_TOKEN"
            | "HF_HUB_TOKEN"
            | "CODEX_HOME"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "AWS_SECURITY_TOKEN"
            | "AWS_BEARER_TOKEN_BEDROCK"
            | "GITHUB_TOKEN"
            | "GH_TOKEN"
            | "NPM_TOKEN"
            | "PYPI_TOKEN"
            | "TWINE_PASSWORD"
            | "DOCKER_PASSWORD"
            | "VAULT_TOKEN"
            | "GIT_ASKPASS"
            | "GIT_CREDENTIALS"
            | "NETRC"
            | "SEARXNG_URL"
            | "PGPASSWORD"
            | "MYSQL_PWD"
            | "SSH_AUTH_SOCK"
            | "LLAMA_API_KEY"
            | "LLAMA_ARG_API_KEY_FILE"
    ) {
        return true;
    }
    if (upper.starts_with("PERSONAS_") || upper.starts_with("AI_PERSONAS_"))
        && (upper.ends_with("_BINDING")
            || upper.ends_with("_KEY")
            || upper.ends_with("_KEY_FILE")
            || upper.ends_with("_VAULT")
            || upper.contains("_CREDENTIAL")
            || upper.contains("_AUTH")
            || upper.contains("_OAUTH")
            || upper.contains("_SIWC_"))
    {
        return true;
    }
    const SECRET_SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_APIKEY",
        "_SECRET",
        "_SECRET_KEY",
        "_CLIENT_SECRET",
        "_PRIVATE_KEY",
        "_ACCESS_KEY",
        "_ACCESS_KEY_ID",
        "_SIGNING_KEY",
        "_TOKEN",
        "_AUTH_TOKEN",
        "_AUTH",
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_PASSWORD",
        "_PASS",
        "_PASSWD",
        "_PWD",
        "_COOKIE",
        "_SESSION",
        "_BEARER",
        "_PAT",
        "_JWT",
    ];
    if upper.ends_with("_SESSION")
        && (upper.starts_with("DBUS_SESSION_")
            || upper.starts_with("XDG_SESSION_")
            || matches!(
                upper.as_str(),
                "DESKTOP_SESSION"
                    | "GDMSESSION"
                    | "GDM_SESSION"
                    | "GNOME_SESSION"
                    | "KDE_SESSION"
                    | "TMUX_SESSION"
                    | "SCREEN_SESSION"
                    | "ZELLIJ_SESSION"
            ))
    {
        return false;
    }
    SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

fn is_url_or_dsn_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.ends_with("_PROXY")
        || upper.ends_with("_URL")
        || upper.ends_with("_URI")
        || upper.ends_with("_DSN")
        || matches!(upper.as_str(), "PROXY" | "URL" | "URI" | "DSN")
}

/// Returns `true` if `key` holds a raw secret string value (as opposed to a
/// filesystem path, socket path, non-secret binding hash, project ID, or URL).
fn is_live_secret_value_env_key(key: &str) -> bool {
    if !is_secret_env_key(key) {
        return false;
    }
    let upper = key.trim().to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CODEX_HOME"
            | "SSH_AUTH_SOCK"
            | "NETRC"
            | "GIT_ASKPASS"
            | "LLAMA_ARG_API_KEY_FILE"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "GOOGLE_API_CERTIFICATE_CONFIG"
            | "GOOGLE_IMPERSONATE_SERVICE_ACCOUNT"
            | "GOOGLE_CLOUD_QUOTA_PROJECT"
            | "GOOGLE_CLOUD_PROJECT"
            | "GCLOUD_PROJECT"
            | "CLOUDSDK_CONFIG"
            | "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"
            | "CLOUDSDK_CONTEXT_AWARE_CERTIFICATE_CONFIG_FILE_PATH"
            | "CLOUDSDK_CORE_ACCOUNT"
            | "PYTHON_KEYRING_BACKEND"
            | "COLAB_CLI_PUBLIC_API"
            | "COLAB_RELEASE_TAG"
            | "OPENAI_BASE_URL"
            | "SEARXNG_URL"
            | "AI_PERSONAS_LOCAL_LLM_URL"
            | "AI_PERSONAS_LOCAL_LLM_MODEL"
            | "AI_PERSONAS_COLAB_URL"
            | "AI_PERSONAS_COLAB_MODEL"
            | "AI_PERSONAS_COLAB_BIN"
            | "DBUS_SESSION_BUS_ADDRESS"
            | "XDG_SESSION"
    ) {
        return false;
    }
    if upper.starts_with("XDG_SESSION_") || upper.starts_with("DBUS_SESSION_") {
        return false;
    }
    if upper.ends_with("_SESSION")
        && (upper.ends_with("_DBUS_SESSION")
            || upper.ends_with("_DESKTOP_SESSION")
            || upper.ends_with("_TERMINAL_SESSION")
            || upper.ends_with("_TERM_SESSION")
            || upper.starts_with("KONSOLE_")
            || upper.starts_with("GNOME_")
            || upper.starts_with("KDE_")
            || upper.starts_with("XDG_")
            || upper.starts_with("DBUS_")
            || matches!(
                upper.as_str(),
                "DESKTOP_SESSION"
                    | "GDM_SESSION"
                    | "KDE_FULL_SESSION"
                    | "KDE_SESSION"
                    | "GNOME_SESSION"
                    | "PLASMA_SESSION"
                    | "WAYLAND_SESSION"
                    | "X11_SESSION"
                    | "TMUX_SESSION"
                    | "SCREEN_SESSION"
                    | "ZELLIJ_SESSION"
                    | "ITERM_SESSION"
                    | "KITTY_SESSION"
                    | "WEZTERM_SESSION"
                    | "TERM_SESSION"
            ))
    {
        return false;
    }
    const NON_SECRET_VALUE_SUFFIXES: &[&str] = &[
        "_BINDING",
        "_FILE",
        "_PATH",
        "_DIR",
        "_HOME",
        "_SOCK",
        "_BIN",
        "_URL",
        "_URI",
        "_MODEL",
        "_PROJECT",
        "_ACCOUNT",
        "_TAG",
        "_BACKEND",
    ];
    !NON_SECRET_VALUE_SUFFIXES
        .iter()
        .any(|suffix| upper.ends_with(suffix))
}

fn dsn_password_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s;?&])(?:password|pwd)\s*=\s*([^\s;&]+)").expect("valid DSN regex")
    })
}

/// Detects embedded `user:pass@` userinfo or `password=`/`pwd=` conninfo in
/// `*_PROXY`/`*_URL`/`*_URI`/`*_DSN`/`DSN` values, or high-confidence secret
/// patterns in any environment variable value.
pub fn env_value_contains_secret(key: &str, value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_url_or_dsn_env_key(key) {
        if let Ok(parsed) = Url::parse(trimmed) {
            if parsed.has_authority()
                && (parsed.password().is_some_and(|p| !p.is_empty())
                    || (!parsed.username().is_empty()
                        && !matches!(
                            parsed.username().to_ascii_lowercase().as_str(),
                            "git" | "anonymous" | "public"
                        )))
            {
                return true;
            }
        }
        if dsn_password_regex().is_match(trimmed) {
            return true;
        }
    }
    !find_pattern_matches(trimmed).is_empty()
}

/// Strip `username[:password]@` userinfo from a URL if present, returning
/// `Some(cleaned_url)` when userinfo was removed or `None` if absent/invalid.
pub fn strip_url_userinfo(raw_url: &str) -> Option<String> {
    let mut parsed = Url::parse(raw_url.trim()).ok()?;
    if !parsed.has_authority() || (parsed.username().is_empty() && parsed.password().is_none()) {
        return None;
    }
    parsed.set_username("").ok()?;
    parsed.set_password(None).ok()?;
    Some(parsed.into())
}

/// Collect live runtime secrets from the current process environment plus any
/// caller-supplied extra secrets. Values shorter than 12 bytes and known
/// local/Colab fallback placeholders are excluded.
pub fn collect_live_secrets(extra: &[&str]) -> LiveSecretSet {
    let mut set = LiveSecretSet::new();
    for (name, raw_val) in std::env::vars_os() {
        let key = name.to_string_lossy();
        let val = raw_val.to_string_lossy();
        let trimmed = val.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_live_secret_value_env_key(&key) {
            set.insert_runtime_env(trimmed);
            continue;
        }
        if is_url_or_dsn_env_key(&key) {
            if let Ok(parsed) = Url::parse(trimmed) {
                if parsed.has_authority() {
                    if let Some(pass) = parsed.password().filter(|p| !p.is_empty()) {
                        set.insert_runtime_env(pass);
                        if !parsed.username().is_empty() {
                            set.insert_runtime_env(&format!("{}:{pass}", parsed.username()));
                        }
                    } else if !parsed.username().is_empty()
                        && !matches!(
                            parsed.username().to_ascii_lowercase().as_str(),
                            "git" | "anonymous" | "public"
                        )
                    {
                        set.insert_runtime_env(parsed.username());
                    }
                }
            }
            for caps in dsn_password_regex().captures_iter(trimmed) {
                if let Some(pass) = caps.get(1) {
                    let cleaned = pass.as_str().trim_matches(|c| c == '\'' || c == '"');
                    if !is_placeholder_url_password(cleaned) {
                        set.insert_runtime_env(cleaned);
                    }
                }
            }
        }
        for m in find_pattern_matches(trimmed) {
            set.insert_runtime_env(&trimmed[m.start..m.end]);
        }
    }
    if let Some(hf_token) = crate::colab_cli::runtime::effective_hf_token() {
        set.insert_provider_credential(&hf_token);
    }
    for &secret in extra {
        set.insert_provider_credential(secret);
    }
    set
}

fn read_key_file_secrets(path: &Path, set: &mut LiveSecretSet) {
    #[cfg(not(unix))]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
            return;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let mut raw = String::new();
    if file.take(MAX_KEY_FILE_BYTES).read_to_string(&mut raw).is_err() {
        return;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.starts_with('{') {
        if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
            if let Some(keys) = json.get("keys").and_then(Value::as_object) {
                for val in keys.values() {
                    if let Some(s) = val.as_str() {
                        set.insert_provider_credential(s);
                    }
                }
            }
            for field in ["api_key", "token", "access_token", "refresh_token"] {
                if let Some(s) = json.get(field).and_then(Value::as_str) {
                    set.insert_provider_credential(s);
                }
            }
        }
    } else {
        set.insert_provider_credential(trimmed);
    }
}

fn collect_local_llm_key(endpoint_base: &str, set: &mut LiveSecretSet) {
    let trimmed = endpoint_base.trim();
    if trimmed.is_empty() {
        return;
    }
    match crate::local_llm::resolve_local_api_key(trimmed) {
        crate::local_llm::ResolvedLocalApiKey::Managed(k)
        | crate::local_llm::ResolvedLocalApiKey::EnvOverride(k) => {
            set.insert_provider_credential(&k);
        }
        crate::local_llm::ResolvedLocalApiKey::UnauthenticatedDefault
        | crate::local_llm::ResolvedLocalApiKey::ManagedKeyUnavailable
        | crate::local_llm::ResolvedLocalApiKey::InvalidEnvKey => {}
    }
}

fn collect_colab_key(endpoint_base: &str, set: &mut LiveSecretSet) {
    let trimmed = endpoint_base.trim();
    let endpoint = if trimmed.is_empty() {
        crate::colab_cli::default_endpoint_base(crate::colab_cli::DEFAULT_COLAB_CLI_PORT)
    } else {
        trimmed.to_owned()
    };
    match crate::colab_cli::resolve_colab_api_key(&endpoint) {
        crate::colab_cli::ResolvedColabApiKey::Managed(k)
        | crate::colab_cli::ResolvedColabApiKey::EnvOverride(k) => {
            set.insert_provider_credential(&k);
        }
        crate::colab_cli::ResolvedColabApiKey::UnauthenticatedDefault
        | crate::colab_cli::ResolvedColabApiKey::ManagedKeyUnavailable
        | crate::colab_cli::ResolvedColabApiKey::InvalidEnvKey => {}
    }
}

fn read_codex_auth_secrets(codex_home: &Path, set: &mut LiveSecretSet) {
    let auth_path = codex_home.join("auth.json");
    #[cfg(not(unix))]
    {
        let Ok(meta) = std::fs::symlink_metadata(&auth_path) else {
            return;
        };
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
            return;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(&auth_path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let mut raw = String::new();
    if file.take(MAX_KEY_FILE_BYTES).read_to_string(&mut raw).is_err() {
        return;
    }
    let Ok(json) = serde_json::from_str::<Value>(raw.trim()) else {
        return;
    };
    for field in [
        "OPENAI_API_KEY",
        "openai_api_key",
        "api_key",
        "token",
        "access_token",
        "refresh_token",
        "id_token",
    ] {
        if let Some(s) = json.get(field).and_then(Value::as_str) {
            set.insert_provider_credential(s);
        }
    }
    if let Some(tokens) = json.get("tokens").and_then(Value::as_object) {
        for field in ["access_token", "refresh_token", "id_token", "token"] {
            if let Some(s) = tokens.get(field).and_then(Value::as_str) {
                set.insert_provider_credential(s);
            }
        }
    }
}

/// Collect live secrets from the process environment, `extra`, and any active
/// provider credentials configured in the workspace SQLite database (key files,
/// Codex OAuth `auth.json`, managed Local LLM / Colab loopback keys, and
/// persona-referenced env vars).
pub fn collect_live_secrets_for_db(db: &Connection, extra: &[&str]) -> LiveSecretSet {
    let mut set = collect_live_secrets(extra);

    if let Ok(mut stmt) = db.prepare(
        "SELECT o.bytes FROM heads h JOIN objects o ON h.digest = o.digest \
         WHERE h.kind = 'config' AND h.id = 'runtime' LIMIT 1",
    ) {
        if let Ok(bytes) = stmt.query_row([], |row| row.get::<_, Vec<u8>>(0)) {
            if let Ok(cfg) = serde_json::from_slice::<Value>(&bytes) {
                for field in ["platform_key_file", "openrouter_key_file"] {
                    if let Some(path_str) = cfg.get(field).and_then(Value::as_str) {
                        read_key_file_secrets(Path::new(path_str), &mut set);
                    }
                }
                if let Some(auth_route) = cfg.get("auth_route") {
                    if let Some(codex_home) = auth_route.get("codex_home").and_then(Value::as_str) {
                        read_codex_auth_secrets(Path::new(codex_home), &mut set);
                    }
                }
                if let Some(local) = cfg.get("local_llm") {
                    if let Some(endpoint) = local.get("endpoint_base").and_then(Value::as_str) {
                        collect_local_llm_key(endpoint, &mut set);
                    }
                }
                if let Some(colab) = cfg.get("colab_cli") {
                    let endpoint = colab
                        .get("endpoint_base")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    collect_colab_key(endpoint, &mut set);
                }
            }
        }
    }

    if let Ok(mut stmt) = db.prepare(
        "SELECT o.bytes FROM heads h JOIN objects o ON h.digest = o.digest \
         WHERE h.kind = 'persona'",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)) {
            for bytes in rows.flatten() {
                let Ok(persona) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let Some(provider) = persona.get("provider") else {
                    continue;
                };
                if let Some(creds) = provider.get("credentials") {
                    for env_field in ["key_env", "token_env"] {
                        if let Some(env_name) = creds
                            .get(env_field)
                            .and_then(|v| v.get("env"))
                            .and_then(Value::as_str)
                        {
                            if let Ok(val) = std::env::var(env_name) {
                                set.insert_provider_credential(&val);
                            }
                        }
                    }
                }
                let mode = provider
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let endpoint = provider
                    .get("endpoint_url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if mode == "local_llm" && !endpoint.is_empty() {
                    collect_local_llm_key(endpoint, &mut set);
                } else if mode == "colab_cli" {
                    collect_colab_key(endpoint, &mut set);
                }
            }
        }
    }

    set
}

fn is_ssh_private_key_basename(basename: &str) -> bool {
    const SSH_KEY_STEMS: &[&str] = &[
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        "id_ecdsa_sk",
        "id_ed25519_sk",
        "id_xmss",
    ];
    if basename.ends_with(".pub") {
        return false;
    }
    SSH_KEY_STEMS.iter().any(|stem| {
        basename == *stem
            || basename
                .strip_prefix(stem)
                .is_some_and(|rest| rest.starts_with(['.', '_', '-']))
    })
}

/// Returns `true` if `rel_path` names a sensitive credential/key/config file
/// that should not be silently bundled or exported from a workspace.
pub fn is_sensitive_workspace_filename(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let mut trimmed = normalized.trim();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed = trimmed.trim_start_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for sensitive_dir in [
        ".git",
        ".agents",
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        ".docker",
        ".claude",
        ".gemini",
        ".codex",
    ] {
        let slash = format!("{sensitive_dir}/");
        let nested = format!("/{sensitive_dir}/");
        let suffix = format!("/{sensitive_dir}");
        if lower == sensitive_dir
            || lower.starts_with(&slash)
            || lower.contains(&nested)
            || lower.ends_with(&suffix)
        {
            return true;
        }
    }
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    let is_env_template = matches!(
        basename,
        ".env.example" | ".env.template" | ".env.sample" | ".env.dist"
    );
    if (!is_env_template && (basename == ".env" || basename.starts_with(".env.")))
        || basename == "neural.sqlite"
        || basename.starts_with("neural.sqlite-")
        || basename == "fabric.sqlite"
        || basename.starts_with("fabric.sqlite-")
        || basename.starts_with(".stream-")
        || is_ssh_private_key_basename(basename)
    {
        return true;
    }
    if matches!(
        basename,
        ".npmrc"
            | ".pypirc"
            | ".netrc"
            | "_netrc"
            | ".envrc"
            | ".vault-token"
            | ".git-credentials"
            | ".pgpass"
            | "application_default_credentials.json"
            | "provider-credentials.json"
            | "auth.json"
            | "credentials.json"
            | "secrets.json"
            | "plugin-secrets.json"
    ) {
        return true;
    }
    basename.ends_with(".pem")
        || basename.ends_with(".key")
        || basename.ends_with(".p12")
        || basename.ends_with(".pfx")
        || basename.ends_with(".p8")
        || basename.ends_with(".jks")
        || basename.ends_with(".kdbx")
}

struct CompiledPatterns {
    openai_scoped: Regex,
    openai_legacy_marker: Regex,
    openai_legacy_generic: Regex,
    anthropic: Regex,
    openrouter: Regex,
    xai: Regex,
    groq: Regex,
    perplexity: Regex,
    github: Regex,
    aws_access_key_id: Regex,
    aws_secret_access_key: Regex,
    google_api_key: Regex,
    google_oauth: Regex,
    ai_personas_token: Regex,
    huggingface: Regex,
    stripe_live: Regex,
    slack: Regex,
    gitlab: Regex,
    package_registry: Regex,
    pem_private_key_begin: Regex,
    pem_private_key_end: Regex,
    jwt: Regex,
    url_userinfo: Regex,
    authorization_header: Regex,
    api_key_header: Regex,
    bearer_token: Regex,
}

fn patterns() -> &'static CompiledPatterns {
    static PATTERNS: OnceLock<CompiledPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| CompiledPatterns {
        openai_scoped: Regex::new(r"sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}")
            .expect("valid openai_scoped regex"),
        openai_legacy_marker: Regex::new(r"sk-(?:None-)?[A-Za-z0-9]{16,}T3BlbkFJ[A-Za-z0-9]{16,}")
            .expect("valid openai_legacy_marker regex"),
        openai_legacy_generic: Regex::new(r"sk-[A-Za-z0-9]{32,}")
            .expect("valid openai_legacy_generic regex"),
        anthropic: Regex::new(
            r"sk-ant-(?:(?:api|admin|sid|oat)\d{2}-[A-Za-z0-9_-]{20,}|[A-Za-z0-9_-]{32,})",
        )
        .expect("valid anthropic regex"),
        openrouter: Regex::new(r"sk-or-(?:v1-[0-9a-fA-F]{32,}|[A-Za-z0-9_-]{32,})")
            .expect("valid openrouter regex"),
        xai: Regex::new(r"xai-[A-Za-z0-9_-]{20,}").expect("valid xai regex"),
        groq: Regex::new(r"gsk_[A-Za-z0-9_-]{20,}").expect("valid groq regex"),
        perplexity: Regex::new(r"pplx[-_][A-Za-z0-9_-]{20,}").expect("valid perplexity regex"),
        github: Regex::new(r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}")
            .expect("valid github regex"),
        aws_access_key_id: Regex::new(r"(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}")
            .expect("valid aws_access_key_id regex"),
        aws_secret_access_key: Regex::new(
            r#"(?i)(?:^|[^A-Za-z0-9_-])["']?(?:aws[_-]?secret[_-]?access[_-]?key|awsSecretAccessKey)["']?\s*[:=]\s*["']?([A-Za-z0-9/+=]{40})"#,
        )
        .expect("valid aws_secret_access_key regex"),
        google_api_key: Regex::new(r"AIza[0-9A-Za-z_-]{35}")
            .expect("valid google_api_key regex"),
        google_oauth: Regex::new(r"ya29\.[0-9A-Za-z_.-]{20,}")
            .expect("valid google_oauth regex"),
        ai_personas_token: Regex::new(
            r"\b(?:ap_(?:lease|boot|oauth|refresh|code)|ap-sec)_[A-Za-z0-9_-]{16,}",
        )
        .expect("valid ai_personas_token regex"),
        huggingface: Regex::new(r"hf_[A-Za-z0-9]{25,}").expect("valid huggingface regex"),
        stripe_live: Regex::new(r"(?:sk|rk)_live_[0-9A-Za-z]{20,}")
            .expect("valid stripe_live regex"),
        slack: Regex::new(r"xox[baprs]-[0-9A-Za-z-]{18,}|xapp-\d-[A-Za-z0-9-]{20,}")
            .expect("valid slack regex"),
        gitlab: Regex::new(r"(?:glpat|gldt|gloas|glrt|glcbt)-[A-Za-z0-9_-]{20,}")
            .expect("valid gitlab regex"),
        package_registry: Regex::new(
            r"npm_[A-Za-z0-9]{30,}|pypi-AgEI[A-Za-z0-9_-]{30,}|pypi-[A-Za-z0-9_-]{40,}|dckr_pat_[A-Za-z0-9_-]{20,}|rubygems_[0-9a-f]{48}",
        )
        .expect("valid package_registry regex"),
        pem_private_key_begin: Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----")
            .expect("valid pem_private_key_begin regex"),
        pem_private_key_end: Regex::new(r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----")
            .expect("valid pem_private_key_end regex"),
        jwt: Regex::new(r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{16,}")
            .expect("valid jwt regex"),
        url_userinfo: Regex::new(
            r#"[A-Za-z][A-Za-z0-9+.-]{1,15}://[^\s"'<>()\[\]{}`|/?#]+@[^\s"'<>()\[\]{}`|,;/?#]+"#,
        )
        .expect("valid url_userinfo regex"),
        authorization_header: Regex::new(
            r#"(?i)(?:^|[^A-Za-z0-9_-])["']?(?:Proxy-)?Authorization["']?\s*[:=]\s*["']?(?:Bearer|Basic|Token|ApiKey|Api-Key)\s+([A-Za-z0-9._~+/=-]{10,})"#,
        )
        .expect("valid authorization_header regex"),
        api_key_header: Regex::new(
            r#"(?i)(?:^|[^A-Za-z0-9_-])["']?(?:x-api-key|x-goog-api-key|api-key)["']?\s*[:=]\s*["']?([A-Za-z0-9._~+/=-]{10,})"#,
        )
        .expect("valid api_key_header regex"),
        bearer_token: Regex::new(r"(?i)\bBearer\s+([A-Za-z0-9._~+/=-]{16,})")
            .expect("valid bearer_token regex"),
    })
}

struct RawMatch {
    start: usize,
    end: usize,
    kind: SecretKind,
    preview: String,
    sha256_prefix: String,
}

fn sha256_prefix_12(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(12);
    for &b in &digest[..6] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn make_redacted_preview(secret: &str, kind: SecretKind) -> String {
    if kind == SecretKind::PemPrivateKey {
        let first_line = secret.lines().next().unwrap_or("-----BEGIN PRIVATE KEY-----");
        let first_line = first_line.split("\\r\\n").next().unwrap_or(first_line);
        let first_line = first_line.split("\\n").next().unwrap_or(first_line);
        let capped: String = first_line.chars().take(40).collect();
        return format!("{capped}...[REDACTED]");
    }
    let char_count = secret.chars().count();
    if char_count < 16 {
        return format!("*** (len={char_count})");
    }
    if char_count < 24 {
        let head: String = secret.chars().take(2).collect();
        return format!("{head}… (len={char_count})");
    }
    let head: String = secret.chars().take(4).collect();
    let tail: String = secret
        .chars()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}…{tail} (len={char_count})")
}

fn has_ident_prefix(text: &str, start: usize, allow_hyphen_before: bool) -> bool {
    if start == 0 {
        return false;
    }
    let prev = text.as_bytes()[start - 1];
    prev.is_ascii_alphanumeric() || prev == b'_' || (!allow_hyphen_before && prev == b'-')
}

fn has_ident_suffix(text: &str, end: usize, check_hyphen_after: bool) -> bool {
    if end >= text.len() {
        return false;
    }
    let next = text.as_bytes()[end];
    next.is_ascii_alphanumeric() || next == b'_' || (check_hyphen_after && next == b'-')
}

fn distinct_byte_count(s: &str) -> usize {
    let mut seen = [false; 256];
    let mut count = 0usize;
    for &b in s.as_bytes() {
        if !seen[b as usize] {
            seen[b as usize] = true;
            count += 1;
        }
    }
    count
}

fn has_long_repeated_run(s: &str, run_len: usize) -> bool {
    let mut prev: Option<u8> = None;
    let mut current = 0usize;
    for &b in s.as_bytes() {
        if prev == Some(b) {
            current += 1;
            if current >= run_len {
                return true;
            }
        } else {
            prev = Some(b);
            current = 1;
        }
    }
    false
}

fn is_single_char_dominated(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let mut counts = [0usize; 256];
    let mut max_count = 0usize;
    for &b in s.as_bytes() {
        let c = &mut counts[b as usize];
        *c += 1;
        if *c > max_count {
            max_count = *c;
        }
    }
    max_count * 10 >= s.len() * 6
}

fn is_placeholder_token(body: &str, min_distinct: usize) -> bool {
    if body.is_empty()
        || distinct_byte_count(body) < min_distinct
        || is_single_char_dominated(body)
        || has_long_repeated_run(body, 8)
    {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    const PLACEHOLDER_FRAGMENTS: &[&str] = &[
        "your-key",
        "your_key",
        "yourkey",
        "your-api-key",
        "your_api_key",
        "your-token",
        "your_token",
        "yourtoken",
        "your-secret",
        "your_secret",
        "placeholder",
        "example",
        "changeme",
        "insert-here",
        "insert_here",
        "replace-me",
        "replace_me",
        "redacted",
        "dummy-key",
        "dummy_key",
        "fake-key",
        "fake_key",
        "sample-key",
        "sample_key",
    ];
    PLACEHOLDER_FRAGMENTS
        .iter()
        .any(|frag| lower.contains(frag))
}

fn is_placeholder_url_password(pass: &str) -> bool {
    let trimmed = pass.trim();
    if trimmed.is_empty() {
        return true;
    }
    if (trimmed.starts_with('<') && trimmed.ends_with('>'))
        || (trimmed.starts_with("${") && trimmed.ends_with('}'))
        || (trimmed.starts_with("{{") && trimmed.ends_with("}}"))
        || (trimmed.starts_with('%') && trimmed.ends_with('%') && trimmed.len() >= 3)
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || trimmed.starts_with('$')
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "pass"
            | "password"
            | "passwd"
            | "pwd"
            | "secret"
            | "token"
            | "changeme"
            | "placeholder"
            | "example"
            | "dummy"
            | "fake"
            | "redacted"
            | "your-password"
            | "your_password"
            | "yourpassword"
    ) {
        return true;
    }
    trimmed.len() >= 4 && is_single_char_dominated(trimmed) && distinct_byte_count(trimmed) <= 2
}

fn is_example_doc_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "example.com"
        || h == "example.org"
        || h == "example.net"
        || h.ends_with(".example.com")
        || h.ends_with(".example.org")
        || h.ends_with(".example.net")
        || h.ends_with(".example")
        || h == "example.invalid"
        || h.ends_with(".invalid")
}

fn is_generic_doc_username(user: &str) -> bool {
    matches!(
        user.to_ascii_lowercase().as_str(),
        "" | "user" | "username" | "admin" | "root" | "test" | "demo" | "example"
    )
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = val(chunk[2])?;
        let d = val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }
    let rem = chunks.remainder();
    match rem.len() {
        0 => {}
        2 => {
            let a = val(rem[0])?;
            let b = val(rem[1])?;
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = val(rem[0])?;
            let b = val(rem[1])?;
            let c = val(rem[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }
    Some(out)
}

fn is_pem_header_line(trimmed: &str) -> bool {
    trimmed.starts_with("Proc-Type:")
        || trimmed.starts_with("DEK-Info:")
        || trimmed.starts_with("Version:")
        || trimmed.starts_with("Comment:")
}

fn is_pem_base64_line(trimmed: &str, min_len: usize) -> bool {
    trimmed.len() >= min_len
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn next_pem_segment(rest: &str) -> (&str, usize, bool) {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => return (&rest[..i], i + 1, false),
            b'"' => return (&rest[..i], i, true),
            b'\\' => {
                if rest[i..].starts_with("\\r\\n") {
                    return (&rest[..i], i + 4, false);
                }
                if rest[i..].starts_with("\\n") {
                    return (&rest[..i], i + 2, false);
                }
            }
            _ => {}
        }
        i += 1;
    }
    (rest, rest.len(), true)
}

fn find_pem_block_end(text: &str, begin_start: usize, begin_end: usize, end_re: &Regex) -> usize {
    let window_end = text
        .len()
        .min(begin_start.saturating_add(MAX_PEM_BLOCK_BYTES));
    let mut safe_window_end = window_end;
    while safe_window_end > begin_end && !text.is_char_boundary(safe_window_end) {
        safe_window_end -= 1;
    }
    let tail = &text[begin_end..safe_window_end];
    if let Some(end_match) = end_re.find(tail) {
        return begin_end + end_match.end();
    }
    // Truncated PEM without END line: consume contiguous header/base64 lines,
    // supporting raw newlines, JSON-escaped `\n`/`\r\n`, RFC 1421 blank-line
    // separators after headers, and short final base64 lines.
    let mut cursor = begin_end;
    let mut last_valid_end = begin_end;
    let mut saw_base64 = false;
    let mut skipped_pre_body_blank = false;
    while cursor < safe_window_end {
        let rest = &text[cursor..safe_window_end];
        let (line, advance, stop_after) = next_pem_segment(rest);
        let trimmed = line.trim();
        if cursor == begin_end && trimmed.is_empty() {
            if advance == 0 {
                break;
            }
            cursor += advance;
            if stop_after {
                break;
            }
            continue;
        }
        if trimmed.is_empty() {
            if !saw_base64 && !skipped_pre_body_blank && advance > 0 {
                skipped_pre_body_blank = true;
                cursor += advance;
                if stop_after {
                    break;
                }
                continue;
            }
            break;
        }
        if !saw_base64 && is_pem_header_line(trimmed) {
            cursor += advance;
            last_valid_end = cursor;
            if stop_after || advance == 0 {
                break;
            }
            continue;
        }
        let is_body_line = if saw_base64 {
            is_pem_base64_line(trimmed, 16)
                || (is_pem_base64_line(trimmed, 4)
                    && (trimmed.ends_with('=')
                        || stop_after
                        || has_token_diversity(trimmed)
                        || trimmed.contains('+')
                        || trimmed.contains('/')))
        } else {
            is_pem_base64_line(trimmed, 16)
        };
        if is_body_line {
            saw_base64 = true;
            cursor += advance;
            last_valid_end = cursor;
            if stop_after || advance == 0 || trimmed.len() < 16 || trimmed.ends_with('=') {
                break;
            }
        } else {
            break;
        }
    }
    last_valid_end
}

fn has_token_diversity(s: &str) -> bool {
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
    has_digit || (has_upper && has_lower)
}

fn find_pattern_matches(text: &str) -> Vec<RawMatch> {
    let p = patterns();
    let mut out = Vec::new();

    // 1. PEM Private Keys (excludes PUBLIC KEY / CERTIFICATE).
    let mut pem_search_from = 0usize;
    while pem_search_from < text.len() {
        let Some(m) = p.pem_private_key_begin.find_at(text, pem_search_from) else {
            break;
        };
        let end = find_pem_block_end(text, m.start(), m.end(), &p.pem_private_key_end);
        let slice = &text[m.start()..end];
        out.push(RawMatch {
            start: m.start(),
            end,
            kind: SecretKind::PemPrivateKey,
            preview: make_redacted_preview(slice, SecretKind::PemPrivateKey),
            sha256_prefix: sha256_prefix_12(slice.as_bytes()),
        });
        pem_search_from = end.max(m.end());
    }

    // 2. Anthropic API keys (checked cleanly alongside OpenAI).
    for m in p.anthropic.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.strip_prefix("sk-ant-").unwrap_or(s);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::AnthropicApiKey,
            preview: make_redacted_preview(s, SecretKind::AnthropicApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 3. OpenRouter API keys.
    for m in p.openrouter.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s
            .strip_prefix("sk-or-v1-")
            .or_else(|| s.strip_prefix("sk-or-"))
            .unwrap_or(s);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::OpenRouterApiKey,
            preview: make_redacted_preview(s, SecretKind::OpenRouterApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 4. OpenAI API keys (scoped + legacy marker + legacy alphanumeric).
    for (re, prefix_strip, min_distinct) in [
        (&p.openai_scoped, true, 6usize),
        (&p.openai_legacy_marker, false, 8usize),
        (&p.openai_legacy_generic, false, 8usize),
    ] {
        for m in re.find_iter(text) {
            if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
                continue;
            }
            let s = m.as_str();
            if s.starts_with("sk-ant-") || s.starts_with("sk-or-") {
                continue;
            }
            let body = if prefix_strip {
                s.splitn(3, '-').nth(2).unwrap_or(s)
            } else {
                s.strip_prefix("sk-").unwrap_or(s)
            };
            if is_placeholder_token(body, min_distinct) || !has_token_diversity(body) {
                continue;
            }
            out.push(RawMatch {
                start: m.start(),
                end: m.end(),
                kind: SecretKind::OpenAiApiKey,
                preview: make_redacted_preview(s, SecretKind::OpenAiApiKey),
                sha256_prefix: sha256_prefix_12(s.as_bytes()),
            });
        }
    }

    // 5. GitHub tokens.
    for m in p.github.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s
            .strip_prefix("github_pat_")
            .or_else(|| s.get(4..))
            .unwrap_or(s);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::GitHubToken,
            preview: make_redacted_preview(s, SecretKind::GitHubToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 6. AWS Access Key IDs.
    for m in p.aws_access_key_id.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = &s[4..];
        if is_placeholder_token(body, 6) {
            continue;
        }
        // Explicitly reject known AWS documentation examples.
        if s == "AKIAIOSFODNN7EXAMPLE" || s == "AKIAI44QH8DHBEXAMPLE" || s.ends_with("EXAMPLE") {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::AwsAccessKeyId,
            preview: make_redacted_preview(s, SecretKind::AwsAccessKeyId),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 7. Google API keys.
    for m in p.google_api_key.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), true) {
            continue;
        }
        let s = m.as_str();
        let body = &s[4..];
        if is_placeholder_token(body, 10) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::GoogleApiKey,
            preview: make_redacted_preview(s, SecretKind::GoogleApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 8. Google OAuth tokens.
    for m in p.google_oauth.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.strip_prefix("ya29.").unwrap_or(s);
        if is_placeholder_token(body, 8) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::GoogleOAuthToken,
            preview: make_redacted_preview(s, SecretKind::GoogleOAuthToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 8b. AI Personas internal workcell lease / bootstrap / OAuth tokens.
    for m in p.ai_personas_token.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::AiPersonasToken,
            preview: make_redacted_preview(s, SecretKind::AiPersonasToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 9. Hugging Face tokens.
    for m in p.huggingface.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.strip_prefix("hf_").unwrap_or(s);
        if is_placeholder_token(body, 8) || !has_token_diversity(body) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::HuggingFaceToken,
            preview: make_redacted_preview(s, SecretKind::HuggingFaceToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 10. Stripe live keys.
    for m in p.stripe_live.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = &s[8..];
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::StripeLiveKey,
            preview: make_redacted_preview(s, SecretKind::StripeLiveKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 11. Slack tokens.
    for m in p.slack.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.get(5..).unwrap_or(s);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::SlackToken,
            preview: make_redacted_preview(s, SecretKind::SlackToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 12. GitLab tokens.
    for m in p.gitlab.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.split_once('-').map_or(s, |(_, b)| b);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::GitLabToken,
            preview: make_redacted_preview(s, SecretKind::GitLabToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 13. Package registry tokens (npm, PyPI, Docker Hub, RubyGems).
    for m in p.package_registry.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s
            .strip_prefix("npm_")
            .or_else(|| s.strip_prefix("pypi-"))
            .or_else(|| s.strip_prefix("dckr_pat_"))
            .or_else(|| s.strip_prefix("rubygems_"))
            .unwrap_or(s);
        if is_placeholder_token(body, 6) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::PackageRegistryToken,
            preview: make_redacted_preview(s, SecretKind::PackageRegistryToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 14. JWT tokens (valid JSON header & payload + non-placeholder signature).
    for m in p.jwt.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let mut parts = s.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if is_placeholder_token(sig_b64, 6) {
            continue;
        }
        let valid_json_obj = |seg: &str| -> bool {
            decode_base64url(seg).is_some_and(|raw| {
                raw.first() == Some(&b'{')
                    && serde_json::from_slice::<Value>(&raw).is_ok_and(|v| v.is_object())
            })
        };
        if !valid_json_obj(header_b64) || !valid_json_obj(payload_b64) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::JwtToken,
            preview: make_redacted_preview(s, SecretKind::JwtToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 15. URL userinfo (`scheme://user:pass@host` or username-only token URLs `https://token@host`).
    for m in p.url_userinfo.find_iter(text) {
        let mut candidate = m.as_str();
        while let Some(stripped) = candidate.strip_suffix(['.', ',', ';', ':', '!', '?']) {
            candidate = stripped;
        }
        let Ok(parsed) = Url::parse(candidate) else {
            continue;
        };
        if !parsed.has_authority() {
            continue;
        }
        let Some(host) = parsed.host_str() else {
            continue;
        };
        if let Some(pass) = parsed.password().filter(|p| !p.is_empty()) {
            if is_placeholder_url_password(pass) {
                continue;
            }
            if is_example_doc_host(host) && is_generic_doc_username(parsed.username()) {
                continue;
            }
        } else {
            let user = parsed.username();
            if user.len() < MIN_LIVE_SECRET_BYTES
                || !matches!(
                    parsed.scheme(),
                    "http"
                        | "https"
                        | "git"
                        | "ftp"
                        | "ftps"
                        | "ws"
                        | "wss"
                        | "redis"
                        | "rediss"
                        | "postgres"
                        | "postgresql"
                        | "mysql"
                        | "mongodb"
                        | "mongodb+srv"
                        | "amqp"
                        | "amqps"
                )
                || is_placeholder_url_password(user)
                || is_generic_doc_username(user)
                || matches!(
                    user.to_ascii_lowercase().as_str(),
                    "git"
                        | "anonymous"
                        | "public"
                        | "oauth2"
                        | "x-access-token"
                        | "x-token-auth"
                        | "token"
                )
                || is_placeholder_token(user, 6)
                || !has_token_diversity(user)
            {
                continue;
            }
        }
        let Some(scheme_sep) = candidate.find("://") else {
            continue;
        };
        let after_scheme = scheme_sep + 3;
        let authority_end = candidate[after_scheme..]
            .find(['/', '?', '#'])
            .map_or(candidate.len(), |i| after_scheme + i);
        let Some(at_rel) = candidate[after_scheme..authority_end].rfind('@') else {
            continue;
        };
        let userinfo_start = m.start() + after_scheme;
        let userinfo_end = m.start() + after_scheme + at_rel;
        if userinfo_start >= userinfo_end {
            continue;
        }
        let userinfo_slice = &text[userinfo_start..userinfo_end];
        out.push(RawMatch {
            start: userinfo_start,
            end: userinfo_end,
            kind: SecretKind::UrlUserinfo,
            preview: format!("{}://[REDACTED]@{host}", parsed.scheme()),
            sha256_prefix: sha256_prefix_12(userinfo_slice.as_bytes()),
        });
    }

    // 16. Authorization headers (`Authorization: Bearer|Basic|Token|ApiKey <secret>`).
    for caps in p.authorization_header.captures_iter(text) {
        let Some(tok) = caps.get(1) else {
            continue;
        };
        let s = tok.as_str();
        if is_placeholder_token(s, 6) || !has_token_diversity(s) {
            continue;
        }
        out.push(RawMatch {
            start: tok.start(),
            end: tok.end(),
            kind: SecretKind::AuthorizationHeader,
            preview: make_redacted_preview(s, SecretKind::AuthorizationHeader),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 17. API-key headers (`x-api-key: <secret>`).
    for caps in p.api_key_header.captures_iter(text) {
        let Some(tok) = caps.get(1) else {
            continue;
        };
        let s = tok.as_str();
        if is_placeholder_token(s, 6) || !has_token_diversity(s) {
            continue;
        }
        out.push(RawMatch {
            start: tok.start(),
            end: tok.end(),
            kind: SecretKind::ApiKeyHeader,
            preview: make_redacted_preview(s, SecretKind::ApiKeyHeader),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 18. Standalone Bearer tokens (`Bearer <token>`).
    for caps in p.bearer_token.captures_iter(text) {
        let Some(tok) = caps.get(1) else {
            continue;
        };
        let s = tok.as_str();
        if is_placeholder_token(s, 8) || !has_token_diversity(s) {
            continue;
        }
        out.push(RawMatch {
            start: tok.start(),
            end: tok.end(),
            kind: SecretKind::BearerToken,
            preview: make_redacted_preview(s, SecretKind::BearerToken),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 19. Contextual AWS Secret Access Keys (`aws_secret_access_key = <40-char>`).
    for caps in p.aws_secret_access_key.captures_iter(text) {
        let Some(tok) = caps.get(1) else {
            continue;
        };
        if text
            .as_bytes()
            .get(tok.end())
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'='))
        {
            continue;
        }
        let s = tok.as_str();
        if is_placeholder_token(s, 10) || !has_token_diversity(s) {
            continue;
        }
        out.push(RawMatch {
            start: tok.start(),
            end: tok.end(),
            kind: SecretKind::AwsSecretAccessKey,
            preview: make_redacted_preview(s, SecretKind::AwsSecretAccessKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 20. xAI API keys (`xai-...`).
    for m in p.xai.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.strip_prefix("xai-").unwrap_or(s);
        if is_placeholder_token(body, 6) || !has_token_diversity(body) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::XaiApiKey,
            preview: make_redacted_preview(s, SecretKind::XaiApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 21. Groq API keys (`gsk_...`).
    for m in p.groq.find_iter(text) {
        if has_ident_prefix(text, m.start(), true) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.strip_prefix("gsk_").unwrap_or(s);
        if is_placeholder_token(body, 6) || !has_token_diversity(body) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::GroqApiKey,
            preview: make_redacted_preview(s, SecretKind::GroqApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    // 22. Perplexity API keys (`pplx-...` / `pplx_...`).
    for m in p.perplexity.find_iter(text) {
        if has_ident_prefix(text, m.start(), false) || has_ident_suffix(text, m.end(), false) {
            continue;
        }
        let s = m.as_str();
        let body = s.get(5..).unwrap_or(s);
        if is_placeholder_token(body, 6) || !has_token_diversity(body) {
            continue;
        }
        out.push(RawMatch {
            start: m.start(),
            end: m.end(),
            kind: SecretKind::PerplexityApiKey,
            preview: make_redacted_preview(s, SecretKind::PerplexityApiKey),
            sha256_prefix: sha256_prefix_12(s.as_bytes()),
        });
    }

    out
}

fn find_live_matches(text: &str, live: &LiveSecretSet) -> Vec<RawMatch> {
    let mut out = Vec::new();
    for entry in &live.entries {
        if entry.value.len() < MIN_LIVE_SECRET_BYTES {
            continue;
        }
        let mut from = 0usize;
        while from < text.len() {
            let Some(rel) = text[from..].find(&entry.value) else {
                break;
            };
            let start = from + rel;
            let end = start + entry.value.len();
            out.push(RawMatch {
                start,
                end,
                kind: entry.kind,
                preview: make_redacted_preview(&entry.value, entry.kind),
                sha256_prefix: sha256_prefix_12(entry.value.as_bytes()),
            });
            from = end;
        }
    }
    out
}

fn collect_non_overlapping_matches(text: &str, live: &LiveSecretSet) -> Vec<RawMatch> {
    let mut candidates = find_live_matches(text, live);
    candidates.extend(find_pattern_matches(text));
    if candidates.is_empty() {
        return candidates;
    }

    candidates.sort_by(|a, b| {
        a.kind
            .priority()
            .cmp(&b.kind.priority())
            .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
            .then_with(|| a.start.cmp(&b.start))
    });

    let mut accepted: Vec<RawMatch> = Vec::new();
    for cand in candidates {
        let has_overlap = accepted
            .iter()
            .any(|acc| cand.start < acc.end && acc.start < cand.end);
        if !has_overlap {
            accepted.push(cand);
            continue;
        }
        let already_covered = accepted
            .iter()
            .any(|acc| acc.start <= cand.start && cand.end <= acc.end);
        if already_covered {
            continue;
        }
        // Generalize strict-enclosure replacement across ALL SecretKinds so a
        // short higher-priority live-env match never leaves an enclosing JWT,
        // API key, URL userinfo, or PEM private key partially exposed.
        let strictly_encloses_all_overlaps = accepted
            .iter()
            .filter(|acc| cand.start < acc.end && acc.start < cand.end)
            .all(|acc| {
                acc.start >= cand.start
                    && acc.end <= cand.end
                    && (cand.end - cand.start) > (acc.end - acc.start)
            });
        if strictly_encloses_all_overlaps {
            accepted.retain(|acc| !(cand.start < acc.end && acc.start < cand.end));
            accepted.push(cand);
            continue;
        }
        // Partial / staggered overlap: merge the overlapping intervals into their
        // full covering union so no bytes from either secret can remain exposed.
        let mut merged_start = cand.start;
        let mut merged_end = cand.end;
        let mut best_kind = cand.kind;
        let mut best_priority = cand.kind.priority();
        let mut best_len = cand.end - cand.start;
        for acc in accepted
            .iter()
            .filter(|acc| cand.start < acc.end && acc.start < cand.end)
        {
            merged_start = merged_start.min(acc.start);
            merged_end = merged_end.max(acc.end);
            let acc_priority = acc.kind.priority();
            let acc_len = acc.end - acc.start;
            if acc_priority < best_priority || (acc_priority == best_priority && acc_len > best_len)
            {
                best_kind = acc.kind;
                best_priority = acc_priority;
                best_len = acc_len;
            }
        }
        accepted.retain(|acc| !(cand.start < acc.end && acc.start < cand.end));
        let merged_slice = &text[merged_start..merged_end];
        accepted.push(RawMatch {
            start: merged_start,
            end: merged_end,
            kind: best_kind,
            preview: make_redacted_preview(merged_slice, best_kind),
            sha256_prefix: sha256_prefix_12(merged_slice.as_bytes()),
        });
    }

    accepted.sort_by_key(|m| m.start);
    accepted
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' && idx + 1 < text.len() {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_for_offset(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&start| start <= offset).max(1)
}

/// Scan UTF-8 text at `location` for live runtime/provider secrets and
/// high-confidence secret patterns.
pub fn scan_text(location: &str, text: &str, live: &LiveSecretSet) -> ScanReport {
    let matches = collect_non_overlapping_matches(text, live);
    if matches.is_empty() {
        return ScanReport::default();
    }
    let starts = line_starts(text);
    let findings = matches
        .into_iter()
        .map(|m| SecretFinding {
            kind: m.kind,
            location: location.to_owned(),
            line: Some(line_for_offset(&starts, m.start)),
            redacted_preview: m.preview,
            sha256_prefix: m.sha256_prefix,
        })
        .collect();
    ScanReport { findings }
}

fn looks_like_zip(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && matches!(
            &bytes[..4],
            b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08"
        )
}

fn scan_bytes_inner(
    location: &str,
    bytes: &[u8],
    live: &LiveSecretSet,
    zip_depth: usize,
    total_zip_bytes: &mut usize,
) -> ScanReport {
    if looks_like_zip(bytes) {
        let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
            Ok(archive) => archive,
            Err(_) => {
                let mut report = ScanReport {
                    findings: vec![SecretFinding {
                        kind: SecretKind::UninspectedArchiveContent,
                        location: location.to_owned(),
                        line: None,
                        redacted_preview:
                            "unable to open ZIP archive for secret scan (corrupt or unsupported)"
                                .to_owned(),
                        sha256_prefix: sha256_prefix_12(bytes),
                    }],
                };
                let lossy = String::from_utf8_lossy(bytes);
                report.merge(scan_text(location, &lossy, live));
                return report;
            }
        };
        let mut report = ScanReport::default();
        let total_members = archive.len();
        let limit = total_members.min(MAX_ZIP_MEMBERS);
        if total_members > MAX_ZIP_MEMBERS {
            report.findings.push(SecretFinding {
                kind: SecretKind::UninspectedArchiveContent,
                location: location.to_owned(),
                line: None,
                redacted_preview: format!(
                    "archive member count ({total_members}) exceeds scan cap ({MAX_ZIP_MEMBERS}); {} member(s) uninspected",
                    total_members - MAX_ZIP_MEMBERS
                ),
                sha256_prefix: sha256_prefix_12(bytes),
            });
        }
        for idx in 0..limit {
            let entry = match archive.by_index(idx) {
                Ok(entry) => entry,
                Err(_) => {
                    report.findings.push(SecretFinding {
                        kind: SecretKind::UninspectedArchiveContent,
                        location: format!("{location}!#{idx}"),
                        line: None,
                        redacted_preview:
                            "unable to open archive member for secret scan".to_owned(),
                        sha256_prefix: sha256_prefix_12(bytes),
                    });
                    continue;
                }
            };
            if entry.is_dir() {
                continue;
            }
            let member_name = entry.name().to_owned();
            let member_loc = format!("{location}!{member_name}");
            if entry.size() > MAX_ZIP_MEMBER_BYTES as u64 {
                report.findings.push(SecretFinding {
                    kind: SecretKind::UninspectedArchiveContent,
                    location: member_loc,
                    line: None,
                    redacted_preview: format!(
                        "archive member size ({} bytes) exceeds scan cap ({MAX_ZIP_MEMBER_BYTES} bytes)",
                        entry.size()
                    ),
                    sha256_prefix: sha256_prefix_12(member_name.as_bytes()),
                });
                continue;
            }
            if *total_zip_bytes >= MAX_ZIP_TOTAL_BYTES {
                report.findings.push(SecretFinding {
                    kind: SecretKind::UninspectedArchiveContent,
                    location: member_loc,
                    line: None,
                    redacted_preview: format!(
                        "archive total uncompressed scan cap ({MAX_ZIP_TOTAL_BYTES} bytes) exceeded; remaining member(s) uninspected"
                    ),
                    sha256_prefix: sha256_prefix_12(member_name.as_bytes()),
                });
                break;
            }
            let mut member_bytes = Vec::new();
            let mut limited = entry.take((MAX_ZIP_MEMBER_BYTES as u64).saturating_add(1));
            if limited.read_to_end(&mut member_bytes).is_err() {
                report.findings.push(SecretFinding {
                    kind: SecretKind::UninspectedArchiveContent,
                    location: member_loc,
                    line: None,
                    redacted_preview:
                        "failed to read archive member bytes for secret scan".to_owned(),
                    sha256_prefix: sha256_prefix_12(member_name.as_bytes()),
                });
                continue;
            }
            if member_bytes.len() > MAX_ZIP_MEMBER_BYTES {
                member_bytes.truncate(MAX_ZIP_MEMBER_BYTES);
                report.findings.push(SecretFinding {
                    kind: SecretKind::UninspectedArchiveContent,
                    location: member_loc.clone(),
                    line: None,
                    redacted_preview: format!(
                        "archive member uncompressed size exceeds scan cap ({MAX_ZIP_MEMBER_BYTES} bytes); scan truncated"
                    ),
                    sha256_prefix: sha256_prefix_12(&member_bytes),
                });
            }
            *total_zip_bytes = total_zip_bytes.saturating_add(member_bytes.len());
            if looks_like_zip(&member_bytes) {
                if zip_depth < MAX_ZIP_DEPTH {
                    report.merge(scan_bytes_inner(
                        &member_loc,
                        &member_bytes,
                        live,
                        zip_depth + 1,
                        total_zip_bytes,
                    ));
                } else {
                    report.findings.push(SecretFinding {
                        kind: SecretKind::UninspectedArchiveContent,
                        location: member_loc,
                        line: None,
                        redacted_preview: format!(
                            "nested archive depth exceeds scan cap ({MAX_ZIP_DEPTH}); inner contents uninspected"
                        ),
                        sha256_prefix: sha256_prefix_12(&member_bytes),
                    });
                }
            } else {
                let member_text = String::from_utf8_lossy(&member_bytes);
                report.merge(scan_text(&member_loc, &member_text, live));
            }
        }
        return report;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => scan_text(location, text, live),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes);
            scan_text(location, &lossy, live)
        }
    }
}

/// Scan raw bytes at `location`: scans UTF-8 text (or lossy non-UTF-8 bytes)
/// directly, or inspects up to 256 members (<= 8 MiB each, recursing up to
/// depth 2 into nested ZIP archives) when `bytes` is a ZIP archive.
pub fn scan_bytes(location: &str, bytes: &[u8], live: &LiveSecretSet) -> ScanReport {
    let mut total_zip_bytes = 0usize;
    scan_bytes_inner(location, bytes, live, 0, &mut total_zip_bytes)
}

/// Recursively scan all string values (and map keys) inside a JSON value
/// without risking stack overflow on deeply nested inputs.
pub fn scan_json_value(location: &str, value: &Value, live: &LiveSecretSet) -> ScanReport {
    let mut report = ScanReport::default();
    let mut stack: Vec<(String, &Value)> = vec![(location.to_owned(), value)];
    while let Some((path, current)) = stack.pop() {
        match current {
            Value::String(s) => {
                report.merge(scan_text(&path, s, live));
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate().rev() {
                    stack.push((format!("{path}[{idx}]"), item));
                }
            }
            Value::Object(map) => {
                let mut child_paths: Vec<(String, &Value)> = Vec::with_capacity(map.len());
                for (k, v) in map {
                    let key_scan = scan_text(&format!("{path}.<key>"), k, live);
                    let child_path = if key_scan.is_clean() {
                        format!("{path}.{k}")
                    } else {
                        report.merge(key_scan);
                        format!("{path}.<redacted-key>")
                    };
                    child_paths.push((child_path, v));
                }
                for child in child_paths.into_iter().rev() {
                    stack.push(child);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    report
}

/// Redact all live secrets and high-confidence secret patterns in `text`
/// using typed `[REDACTED:<kind>]` placeholders. Redaction is idempotent.
pub fn redact_text(text: &str, live: &LiveSecretSet) -> RedactionResult {
    let matches = collect_non_overlapping_matches(text, live);
    if matches.is_empty() {
        return RedactionResult {
            text: text.to_owned(),
            redacted_count: 0,
            kinds: Vec::new(),
        };
    }
    let mut out = String::with_capacity(text.len());
    let mut kinds = BTreeSet::new();
    let mut cursor = 0usize;
    let redacted_count = matches.len();
    for m in matches {
        out.push_str(&text[cursor..m.start]);
        out.push_str(&m.kind.redaction_tag());
        kinds.insert(m.kind);
        cursor = m.end;
    }
    out.push_str(&text[cursor..]);
    RedactionResult {
        text: out,
        redacted_count,
        kinds: kinds.into_iter().collect(),
    }
}

#[cfg(test)]
mod sensitive_workspace_filename_tests {
    use super::*;

    #[test]
    fn flags_sensitive_workspace_paths_and_allows_templates_and_source_files() {
        let sensitive = [
            ".git/hooks/pre-commit",
            ".git/config",
            ".agents/workcells/wc_1.json",
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".gemini/oauth_creds.json",
            "credentials.json",
            ".env",
            ".env.local",
            "./.git/config",
            "nested/.agents/mcp_config.json",
            "subdir\\.ssh\\id_ed25519",
            "neural.sqlite",
            "neural.sqlite-wal",
            "server.pem",
            "private.key",
            "id_rsa",
            "id_ed25519",
            "id_ed25519_sk",
            "id_ecdsa_sk",
            "id_xmss",
            "keys/id_rsa_deploy",
            ".envrc",
            ".vault-token",
            "gcloud/application_default_credentials.json",
        ];
        for path in sensitive {
            assert!(
                is_sensitive_workspace_filename(path),
                "expected '{path}' to be flagged sensitive"
            );
        }

        let safe = [
            ".env.example",
            ".env.template",
            ".env.sample",
            ".env.dist",
            "README.md",
            "src/main.rs",
            "notes/target.txt",
            "config/.env.example",
            "id_map.json",
            "src/id_generator.py",
            "id_map.rs",
            "id_rsa.pub",
        ];
        for path in safe {
            assert!(
                !is_sensitive_workspace_filename(path),
                "expected '{path}' NOT to be flagged sensitive"
            );
        }
    }

    #[test]
    fn redacts_openai_and_google_api_keys_idempotently() {
        let live = LiveSecretSet::default();
        let openai_key = "sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx";
        let google_key = "AIzaSyB7kL9mN2pQ4rS6tU8vW0xY1zA3bC5dE7f";
        let input = format!("safe=NONCE_VERIFY_42 openai={openai_key} google={google_key}");

        let first = redact_text(&input, &live);
        assert_eq!(first.redacted_count, 2);
        assert!(first.text.contains("NONCE_VERIFY_42"));
        assert!(!first.text.contains(openai_key));
        assert!(!first.text.contains(google_key));
        assert!(first.text.contains("[REDACTED:open_ai_api_key]"));
        assert!(first.text.contains("[REDACTED:google_api_key]"));

        let second = redact_text(&first.text, &live);
        assert_eq!(second.redacted_count, 0);
        assert_eq!(second.text, first.text);
    }

    #[test]
    fn redacts_url_userinfo_nested_comma_empty_password_and_multi_at() {
        let live = LiveSecretSet::default();

        // Nested URL inside query parameter of a non-credentialed URL.
        let nested = "https://a.com/cb?next=https://admin:SuperSecret99@db.internal:5432/prod";
        let nested_res = redact_text(nested, &live);
        assert_eq!(nested_res.redacted_count, 1);
        assert!(!nested_res.text.contains("SuperSecret99"));
        assert_eq!(
            nested_res.text,
            "https://a.com/cb?next=https://[REDACTED:url_userinfo]@db.internal:5432/prod"
        );

        // Comma-joined credentialed URLs.
        let comma = "https://u1:PassSecret11@a.internal,https://u2:PassSecret22@b.internal";
        let comma_res = redact_text(comma, &live);
        assert_eq!(comma_res.redacted_count, 2);
        assert!(!comma_res.text.contains("PassSecret11"));
        assert!(!comma_res.text.contains("PassSecret22"));

        // Empty-password Basic Auth token URL (`https://token:@host`).
        let empty_pass = "https://VendorApiToken9f8e7d6c5b:@api.vendor.com/v1";
        let empty_pass_res = redact_text(empty_pass, &live);
        assert_eq!(empty_pass_res.redacted_count, 1);
        assert!(!empty_pass_res.text.contains("VendorApiToken9f8e7d6c5b"));
        assert_eq!(
            empty_pass_res.text,
            "https://[REDACTED:url_userinfo]@api.vendor.com/v1"
        );

        // Username-only token URL (`https://token@host`).
        let user_only = "https://VendorApiToken9f8e7d6c5b@api.vendor.com/v1";
        let user_only_res = redact_text(user_only, &live);
        assert_eq!(user_only_res.redacted_count, 1);
        assert!(!user_only_res.text.contains("VendorApiToken9f8e7d6c5b"));

        // Password containing `@`.
        let multi_at = "https://svc:p@ssW0rdSecret@db.internal/app";
        let multi_at_res = redact_text(multi_at, &live);
        assert_eq!(multi_at_res.redacted_count, 1);
        assert!(!multi_at_res.text.contains("ssW0rdSecret"));
        assert_eq!(
            multi_at_res.text,
            "https://[REDACTED:url_userinfo]@db.internal/app"
        );
    }

    #[test]
    fn env_value_contains_secret_catches_dsn_and_libpq_url_passwords() {
        assert!(env_value_contains_secret(
            "DSN",
            "host=db.internal user=app password=RealPassword123"
        ));
        assert!(env_value_contains_secret(
            "DATABASE_URL",
            "host=db.internal user=app password=RealPassword123"
        ));
        assert!(env_value_contains_secret(
            "DATABASE_URL",
            "postgres://db.internal/mydb?sslmode=require&password=RealPassword123"
        ));
        assert!(env_value_contains_secret(
            "API_URL",
            "https://VendorApiToken9f8e7d6c5b:@api.vendor.com/v1"
        ));
        assert!(!env_value_contains_secret(
            "DATABASE_URL",
            "https://api.example.com/v1/health"
        ));
    }

    #[test]
    fn redacts_proxy_authorization_google_and_azure_api_key_headers_idempotently() {
        let live = LiveSecretSet::default();
        let sample = "Proxy-Authorization: Basic dXNlcjpzZWNyZXQ5OTk=\n\
                      x-goog-api-key: GemHeaderSecret987654\n\
                      api-key: AzureKeyAbcDef1234567890";
        let first = redact_text(sample, &live);
        assert_eq!(first.redacted_count, 3);
        assert!(!first.text.contains("dXNlcjpzZWNyZXQ5OTk="));
        assert!(!first.text.contains("GemHeaderSecret987654"));
        assert!(!first.text.contains("AzureKeyAbcDef1234567890"));
        assert!(first.text.contains("[REDACTED:authorization_header]"));
        assert!(first.text.contains("[REDACTED:api_key_header]"));

        let second = redact_text(&first.text, &live);
        assert_eq!(second.redacted_count, 0);
        assert_eq!(second.text, first.text);
    }

    #[test]
    fn redacts_truncated_rfc1421_encrypted_pem_with_blank_line_and_short_tail() {
        let live = LiveSecretSet::default();
        let sample = "prefix\n\
-----BEGIN RSA PRIVATE KEY-----\n\
Proc-Type: 4,ENCRYPTED\n\
DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF\n\
\n\
MIIEpAIBAAKCAQEA1234567890abcdefABCDEF0123456789\n\
abcd==\n\
safe trailing text";
        let res = redact_text(sample, &live);
        assert_eq!(res.redacted_count, 1);
        assert!(res.text.contains("prefix"));
        assert!(res.text.contains("safe trailing text"));
        assert!(!res.text.contains("MIIEpAIBAAKCAQEA1234567890abcdef"));
        assert!(!res.text.contains("abcd=="));
        assert!(res.text.contains("[REDACTED:pem_private_key]"));
    }

    #[test]
    fn scan_bytes_fails_closed_on_corrupt_zip() {
        let live = LiveSecretSet::default();
        let report = scan_bytes("corrupt.zip", b"PK\x03\x04corrupt_not_a_valid_zip", &live);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == SecretKind::UninspectedArchiveContent),
            "expected UninspectedArchiveContent finding, got {:?}",
            report.findings
        );
    }
}
