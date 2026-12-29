//! Local LLM runtime manager: auto-installs GPU/CPU `llama-server` binary
//! (with CUDA runtime companion verification via `--list-devices`), pulls
//! Hugging Face GGUF models with ETag/Content-Range resume & disk-space
//! validation, and manages an authenticated loopback OpenAI-compatible HTTP
//! server lifecycle.
use super::{
    catalog::{add_hf_auth, hf_http_error, LocalModelSpec},
    hardware::{
        run_cmd_with_timeout, AcceleratorKind, ExecutionFit, LocalHardwareProfile,
        ModelHardwareEstimate,
    },
};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_LOCAL_LLM_PORT: u16 = 18080;
pub const PINNED_LLAMA_CPP_TAG: &str = "b13638";
pub const DEFAULT_FALLBACK_LOCAL_API_KEY: &str = "local-llm";
pub const LOCAL_LLM_API_KEY_ENV: &str = "PERSONAS_LOCAL_LLM_API_KEY";
const MAX_PROBE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_GITHUB_RELEASES_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOG_TAIL_READ_BYTES: u64 = 64 * 1024;
const MAX_PORT_WAIT_ATTEMPTS: usize = 20;

static RUNTIME_OP_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static PROBED_ENGINE_CACHE: OnceLock<Mutex<HashMap<String, LocalServingEngine>>> = OnceLock::new();
static PROBE_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

const LIVE_SERVER_STATE_CACHE_TTL: Duration = Duration::from_secs(2);

#[derive(Default)]
struct LiveServerStateCache {
    snapshot: Option<(PathBuf, Option<ManagedServerState>, Instant)>,
    liveness: HashMap<(u32, u16), (bool, Instant)>,
}

static LIVE_SERVER_STATE_CACHE: OnceLock<Mutex<LiveServerStateCache>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalServingEngine {
    #[default]
    LlamaServer,
    Vllm,
    Sglang,
    Ollama,
    ExternalOpenAi,
}

impl LocalServingEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LlamaServer => "llama_server",
            Self::Vllm => "vllm",
            Self::Sglang => "sglang",
            Self::Ollama => "ollama",
            Self::ExternalOpenAi => "external_open_ai",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::LlamaServer => "llama-server",
            Self::Vllm => "vLLM",
            Self::Sglang => "SGLang",
            Self::Ollama => "Ollama",
            Self::ExternalOpenAi => "OpenAI-compatible server",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PullProgress {
    pub phase: String,
    pub message: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: f64,
}

impl PullProgress {
    pub fn pct(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&t| t > 0)?;
        Some((self.downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedServerState {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    pub endpoint_base: String,
    pub chat_completions_url: String,
    pub model_id: String,
    pub hf_repo: String,
    pub hf_file: String,
    pub model_path: PathBuf,
    pub accelerator: String,
    pub gpu_layers: i32,
    pub threads: usize,
    pub ctx_size: u32,
    pub parallel_slots: u32,
    #[serde(default)]
    pub per_slot_context_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_budget: Option<u32>,
    pub started_unix: u64,
    pub log_path: PathBuf,
    #[serde(default)]
    pub auth_enabled: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub owner_pid: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalServerStatus {
    pub healthy: bool,
    pub managed: bool,
    pub endpoint_base: String,
    pub active_model: Option<String>,
    pub served_models: Vec<String>,
    pub state: Option<ManagedServerState>,
    pub detail: String,
}

impl LocalServerStatus {
    /// Best-effort serving engine detected for this local endpoint.
    pub fn detected_engine(&self) -> LocalServingEngine {
        if self.managed {
            return LocalServingEngine::LlamaServer;
        }
        detected_local_engine(Some(&self.endpoint_base))
    }
}

fn probed_engine_cache() -> &'static Mutex<HashMap<String, LocalServingEngine>> {
    PROBED_ENGINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_engine_cache_key(endpoint_url: &str) -> String {
    let base = normalize_loopback_endpoint_base(endpoint_url)
        .unwrap_or_else(|_| endpoint_url.trim().trim_end_matches('/').to_owned());
    if let Ok(parsed) = url::Url::parse(&base) {
        if let Some(host) = parsed.host_str() {
            let canonical_host = if host.eq_ignore_ascii_case("localhost") {
                "127.0.0.1".to_owned()
            } else if host == "::1" {
                "[::1]".to_owned()
            } else {
                host.to_ascii_lowercase()
            };
            let path = parsed.path().trim_end_matches('/');
            let stripped = path.strip_suffix("/chat/completions").unwrap_or(path);
            let base_path = if stripped.is_empty() { "/v1" } else { stripped };
            return if let Some(port) = parsed.port_or_known_default() {
                format!(
                    "{}://{}:{}{}",
                    parsed.scheme().to_ascii_lowercase(),
                    canonical_host,
                    port,
                    base_path
                )
            } else {
                format!(
                    "{}://{}{}",
                    parsed.scheme().to_ascii_lowercase(),
                    canonical_host,
                    base_path
                )
            };
        }
    }
    base.to_ascii_lowercase()
}

fn cache_detected_engine(endpoint_base: &str, engine: LocalServingEngine) {
    let key = canonical_engine_cache_key(endpoint_base);
    if let Ok(mut guard) = probed_engine_cache().lock() {
        if guard.len() >= 128 && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, engine);
    }
}

fn evict_cached_engine(endpoint_base: &str) {
    let key = canonical_engine_cache_key(endpoint_base);
    if let Ok(mut guard) = probed_engine_cache().lock() {
        guard.remove(&key);
    }
}

fn lookup_cached_engine(endpoint_url: &str) -> Option<LocalServingEngine> {
    let key = canonical_engine_cache_key(endpoint_url);
    probed_engine_cache()
        .lock()
        .ok()
        .and_then(|guard| guard.get(&key).copied())
}

fn resolve_endpoint_target(endpoint_url: Option<&str>) -> String {
    endpoint_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            normalize_loopback_endpoint_base(raw)
                .unwrap_or_else(|_| raw.trim_end_matches('/').to_owned())
        })
        .unwrap_or_else(|| default_endpoint_base(DEFAULT_LOCAL_LLM_PORT))
}

fn classify_engine_from_headers(headers: &reqwest::header::HeaderMap) -> Option<LocalServingEngine> {
    for (name, val) in headers.iter() {
        let name_lower = name.as_str().to_ascii_lowercase();
        let val_lower = val
            .to_str()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        if name_lower.starts_with("x-vllm") || val_lower.contains("vllm") {
            return Some(LocalServingEngine::Vllm);
        }
        if name_lower.starts_with("x-sglang") || val_lower.contains("sglang") {
            return Some(LocalServingEngine::Sglang);
        }
        if name_lower.contains("ollama") || val_lower.contains("ollama") {
            return Some(LocalServingEngine::Ollama);
        }
        if val_lower.contains("llama.cpp")
            || val_lower.contains("llama-server")
            || val_lower.contains("llamacpp")
        {
            return Some(LocalServingEngine::LlamaServer);
        }
    }
    None
}

fn classify_engine_from_models_json(val: &Value) -> Option<LocalServingEngine> {
    let arr = val["data"].as_array()?;
    for item in arr {
        if let Some(owned_by) = item["owned_by"].as_str() {
            let lower = owned_by.trim().to_ascii_lowercase();
            if lower == "vllm" || lower.contains("vllm") {
                return Some(LocalServingEngine::Vllm);
            }
            if lower == "sglang" || lower.contains("sglang") {
                return Some(LocalServingEngine::Sglang);
            }
            if lower == "llamacpp"
                || lower == "llama.cpp"
                || lower == "llama-server"
                || lower.contains("llamacpp")
                || lower.contains("llama.cpp")
            {
                return Some(LocalServingEngine::LlamaServer);
            }
            if lower == "library" || lower == "ollama" || lower.contains("ollama") {
                return Some(LocalServingEngine::Ollama);
            }
        }
    }
    if val["models"].is_array()
        && arr.iter().any(|item| item["meta"]["n_ctx_train"].is_number())
    {
        return Some(LocalServingEngine::LlamaServer);
    }
    None
}

/// Return the detected serving engine for a local LLM endpoint.
///
/// Checks live managed `llama-server` state first, then the cached classification
/// populated by [`probe_server`], falling back to `LlamaServer` on the default
/// managed port (`18080`) and `ExternalOpenAi` on unprobed custom ports.
pub fn detected_local_engine(endpoint_url: Option<&str>) -> LocalServingEngine {
    let target = resolve_endpoint_target(endpoint_url);
    if let Some(state) = load_live_server_state() {
        if endpoint_matches_managed(&state, &target) {
            return LocalServingEngine::LlamaServer;
        }
    }
    if let Some(engine) = lookup_cached_engine(&target) {
        return engine;
    }
    let is_default_port = url::Url::parse(&target)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .is_some_and(|port| port == DEFAULT_LOCAL_LLM_PORT);
    if is_default_port {
        LocalServingEngine::LlamaServer
    } else {
        LocalServingEngine::ExternalOpenAi
    }
}

/// Returns `true` if the probed local endpoint is running `vLLM` or `SGLang`.
pub fn is_vllm_or_sglang_endpoint(endpoint_url: Option<&str>) -> bool {
    matches!(
        detected_local_engine(endpoint_url),
        LocalServingEngine::Vllm | LocalServingEngine::Sglang
    )
}

/// Returns `true` if `endpoint_url` targets a managed or probed `llama-server`
/// (or the default local llama.cpp port `18080` when not yet probed).
pub fn is_llama_cpp_endpoint(endpoint_url: Option<&str>) -> bool {
    detected_local_engine(endpoint_url) == LocalServingEngine::LlamaServer
}

#[derive(Clone, PartialEq, Eq)]
pub enum ResolvedLocalApiKey {
    Managed(String),
    EnvOverride(String),
    UnauthenticatedDefault,
    ManagedKeyUnavailable,
    InvalidEnvKey,
}

impl std::fmt::Debug for ResolvedLocalApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Managed(_) => f.write_str("ResolvedLocalApiKey::Managed([REDACTED])"),
            Self::EnvOverride(_) => f.write_str("ResolvedLocalApiKey::EnvOverride([REDACTED])"),
            Self::UnauthenticatedDefault => {
                f.write_str("ResolvedLocalApiKey::UnauthenticatedDefault")
            }
            Self::ManagedKeyUnavailable => {
                f.write_str("ResolvedLocalApiKey::ManagedKeyUnavailable")
            }
            Self::InvalidEnvKey => f.write_str("ResolvedLocalApiKey::InvalidEnvKey"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstallMeta {
    tag: String,
    asset_name: String,
    gpu_capable: bool,
}

pub fn default_endpoint_base(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

pub fn chat_completions_url_from_base(endpoint_base: &str) -> String {
    let trimmed = endpoint_base.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        return trimmed.to_owned();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let path = parsed.path().trim_end_matches('/');
        if path.is_empty() {
            return format!("{trimmed}/v1/chat/completions");
        }
        return format!("{trimmed}/chat/completions");
    }
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

pub fn normalize_loopback_endpoint_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default_endpoint_base(DEFAULT_LOCAL_LLM_PORT));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "Enter a valid local HTTP URL such as http://127.0.0.1:18080/v1".to_owned())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(
            "Local LLM endpoint must use http:// on loopback (127.0.0.1 or localhost).".into(),
        );
    }
    let host = parsed.host_str().unwrap_or("");
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    if !is_loopback {
        return Err(format!(
            "Local LLM endpoint must stay on loopback (127.0.0.1 / localhost), got host '{host}'."
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("Local LLM endpoint must not include credentials, query, or fragment.".into());
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(DEFAULT_LOCAL_LLM_PORT);
    let path = parsed.path().trim_end_matches('/');
    let stripped = path.strip_suffix("/chat/completions").unwrap_or(path);
    let base_path = if stripped.is_empty() { "/v1" } else { stripped };
    let host_fmt = if host == "::1" { "[::1]" } else { host };
    Ok(format!(
        "{}://{}:{}{}",
        parsed.scheme(),
        host_fmt,
        port,
        base_path
    ))
}

fn health_url_from_base(normalized_base: &str) -> String {
    if let Ok(parsed) = url::Url::parse(normalized_base) {
        if let Some(host) = parsed.host_str() {
            let host_fmt = if host == "::1" { "[::1]" } else { host };
            if let Some(port) = parsed.port_or_known_default() {
                return format!("{}://{host_fmt}:{port}/health", parsed.scheme());
            }
            return format!("{}://{host_fmt}/health", parsed.scheme());
        }
    }
    format!("{}/health", normalized_base.trim_end_matches('/'))
}

pub fn endpoint_matches_managed(state: &ManagedServerState, normalized_base: &str) -> bool {
    let Ok(parsed) = url::Url::parse(normalized_base.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    if parsed.port_or_known_default() != Some(state.port) {
        return false;
    }
    if parsed.path().trim_end_matches('/') != "/v1" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let state_host = state.host.trim();
    host.eq_ignore_ascii_case(state_host)
        || (host.eq_ignore_ascii_case("127.0.0.1") && state_host.eq_ignore_ascii_case("localhost"))
        || (host.eq_ignore_ascii_case("localhost") && state_host.eq_ignore_ascii_case("127.0.0.1"))
}

pub fn server_state_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("server.json"))
}

pub fn server_key_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("server.key"))
}

pub fn server_log_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("llama-server.log"))
}

fn ensure_private_state_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("Failed creating local-llm state dir: {e}"))?;
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed inspecting local-llm state dir: {e}"))?;
    if !meta.is_dir() {
        return Err(format!(
            "Local LLM state path {} is not a real directory.",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed setting permissions on local-llm state dir: {e}"))?;
    }
    Ok(())
}

fn write_file_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid state file path {}", path.display()))?;
    ensure_private_state_dir(parent)?;

    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix)
        .map_err(|e| format!("Failed generating temporary file suffix: {e}"))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state");
    let tmp = parent.join(format!(".{fname}.{}.tmp", hex::encode(suffix)));

    let open_result = {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(&tmp)
    };
    let mut file = open_result.map_err(|e| format!("Failed creating temporary file: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed setting 0600 permissions: {e}"));
        }
    }

    if let Err(e) = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing {}: {e}", path.display()));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp, path) {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if let Err(e2) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("Failed saving {}: {e2}", path.display()));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed saving {}: {e}", path.display()));
        }
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn generate_local_api_key() -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw)
        .map_err(|e| format!("Failed generating local LLM API key: {e}"))?;
    Ok(format!("local-{}", hex::encode(raw)))
}

fn is_valid_api_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.starts_with('#')
        && key.bytes().all(|b| b.is_ascii_graphic())
}

fn save_server_key(key: &str) -> Result<PathBuf, String> {
    if !is_valid_api_key(key) {
        return Err("Refusing to write invalid local LLM API key.".into());
    }
    let path = server_key_path().ok_or("Could not resolve local-llm key path.")?;
    let payload = format!("{key}\n");
    write_file_atomic_private(&path, payload.as_bytes())?;
    Ok(path)
}

fn load_server_key() -> Option<String> {
    let path = server_key_path()?;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
            return None;
        }
        file
    };
    #[cfg(not(unix))]
    let mut file = {
        let file = File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        file
    };

    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    for line in buf.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_valid_api_key(trimmed) {
            return Some(trimmed.to_owned());
        }
        return None;
    }
    None
}

fn remove_server_key() {
    if let Some(path) = server_key_path() {
        let _ = fs::remove_file(path);
    }
}

fn live_server_state_cache() -> &'static Mutex<LiveServerStateCache> {
    LIVE_SERVER_STATE_CACHE.get_or_init(|| Mutex::new(LiveServerStateCache::default()))
}

fn invalidate_live_server_state_cache_for(key: Option<(u32, u16)>) {
    if let Some(lock) = LIVE_SERVER_STATE_CACHE.get() {
        if let Ok(mut guard) = lock.lock() {
            guard.snapshot = None;
            match key {
                Some(k) => {
                    guard.liveness.remove(&k);
                }
                None => {
                    guard.liveness.clear();
                }
            }
        }
    }
}

fn load_server_state_from_path(path: &Path) -> Option<ManagedServerState> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn load_server_state() -> Option<ManagedServerState> {
    let path = server_state_path()?;
    load_server_state_from_path(&path)
}

/// Read-only liveness check for managed server state (never mutates/unlinks files without lock).
/// Uses a short in-process TTL cache (2s, keyed by state path and `(pid, port)`) to avoid
/// redundant disk reads, `/proc` probes, and `ps`/`tasklist` spawns during multi-persona turns.
pub fn load_live_server_state() -> Option<ManagedServerState> {
    let path = server_state_path()?;
    let now = Instant::now();
    if let Ok(guard) = live_server_state_cache().lock() {
        if let Some((cached_path, cached_state, checked_at)) = &guard.snapshot {
            if cached_path == &path
                && now.saturating_duration_since(*checked_at) < LIVE_SERVER_STATE_CACHE_TTL
            {
                return cached_state.clone();
            }
        }
    }

    let loaded = load_server_state_from_path(&path);
    let (live_state, liveness_update) = match loaded {
        Some(state) => {
            let key = (state.pid, state.port);
            let cached_alive = live_server_state_cache().lock().ok().and_then(|guard| {
                guard.liveness.get(&key).and_then(|&(alive, checked_at)| {
                    (now.saturating_duration_since(checked_at) < LIVE_SERVER_STATE_CACHE_TTL)
                        .then_some(alive)
                })
            });
            let (alive, did_probe) = match cached_alive {
                Some(alive) => (alive, false),
                None => (process_alive(state.pid), true),
            };
            (
                alive.then_some(state),
                did_probe.then_some((key, alive)),
            )
        }
        None => (None, None),
    };

    let recorded_at = Instant::now();
    if let Ok(mut guard) = live_server_state_cache().lock() {
        if let Some((key, alive)) = liveness_update {
            if guard.liveness.len() >= 16 && !guard.liveness.contains_key(&key) {
                guard.liveness.retain(|_, &mut (_, ts)| {
                    recorded_at.saturating_duration_since(ts) < LIVE_SERVER_STATE_CACHE_TTL
                });
                if guard.liveness.len() >= 16 {
                    guard.liveness.clear();
                }
            }
            guard.liveness.insert(key, (alive, recorded_at));
        }
        guard.snapshot = Some((path, live_state.clone(), recorded_at));
    }
    live_state
}

fn save_server_state(state: &ManagedServerState) -> Result<(), String> {
    let path = server_state_path().ok_or("Could not resolve local-llm state directory.")?;
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    write_file_atomic_private(&path, &bytes)?;
    invalidate_live_server_state_cache_for(Some((state.pid, state.port)));
    Ok(())
}

fn remove_server_state() {
    if let Some(path) = server_state_path() {
        let _ = fs::remove_file(path);
    }
    invalidate_live_server_state_cache_for(None);
}

pub fn resolve_local_api_key(endpoint_base: &str) -> ResolvedLocalApiKey {
    let normalized = normalize_loopback_endpoint_base(endpoint_base)
        .unwrap_or_else(|_| endpoint_base.trim().to_owned());

    if let Some(state) = load_live_server_state() {
        if endpoint_matches_managed(&state, &normalized) && state.auth_enabled {
            return match load_server_key() {
                Some(key) => ResolvedLocalApiKey::Managed(key),
                None => ResolvedLocalApiKey::ManagedKeyUnavailable,
            };
        }
    }

    match std::env::var(LOCAL_LLM_API_KEY_ENV) {
        Ok(raw) if !raw.is_empty() => {
            let trimmed = raw.trim();
            if is_valid_api_key(trimmed) {
                ResolvedLocalApiKey::EnvOverride(trimmed.to_owned())
            } else {
                ResolvedLocalApiKey::InvalidEnvKey
            }
        }
        Err(std::env::VarError::NotUnicode(_)) => ResolvedLocalApiKey::InvalidEnvKey,
        _ => ResolvedLocalApiKey::UnauthenticatedDefault,
    }
}

#[cfg(unix)]
fn valid_unix_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&p| p > 1)
}

fn process_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;

        let Some(raw_pid) = valid_unix_pid(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc != 0 {
            return false;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{raw_pid}/stat")) else {
            return false;
        };
        let Some(after_comm) = stat.rfind(')').and_then(|idx| stat.get(idx + 1..)) else {
            return false;
        };
        let Some(state_ch) = after_comm.trim_start().chars().next() else {
            return false;
        };
        if matches!(state_ch, 'Z' | 'X' | 'x') {
            return false;
        }
        let Ok(cmdline) = fs::read(format!("/proc/{raw_pid}/cmdline")) else {
            return false;
        };
        let Some(argv0) = cmdline.split(|&b| b == 0).next().filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(basename) = Path::new(std::ffi::OsStr::from_bytes(argv0))
            .file_name()
            .and_then(|s| s.to_str())
        else {
            return false;
        };
        basename.to_ascii_lowercase().starts_with("llama-server")
    }

    #[cfg(target_os = "macos")]
    {
        let Some(raw_pid) = valid_unix_pid(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc != 0 {
            return false;
        }
        let pid_str = raw_pid.to_string();
        let mut state_cmd = Command::new("ps");
        state_cmd.args(["-p", &pid_str, "-o", "state="]);
        if let Some(state_out) = run_cmd_with_timeout(&mut state_cmd, Duration::from_secs(5)) {
            if state_out.status.success() {
                let st = String::from_utf8_lossy(&state_out.stdout);
                if st.trim().starts_with('Z') {
                    return false;
                }
            }
        }
        let mut comm_cmd = Command::new("ps");
        comm_cmd.args(["-p", &pid_str, "-o", "comm="]);
        let Some(comm_out) = run_cmd_with_timeout(&mut comm_cmd, Duration::from_secs(5)) else {
            return false;
        };
        if !comm_out.status.success() {
            return false;
        }
        let comm = String::from_utf8_lossy(&comm_out.stdout);
        let Some(basename) = Path::new(comm.trim())
            .file_name()
            .and_then(|s| s.to_str())
        else {
            return false;
        };
        basename.to_ascii_lowercase().starts_with("llama-server")
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        // Do not assume PID identity from `kill(pid, 0)` alone without process-name
        // verification, preventing accidental signaling of a reused PID.
        false
    }

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        let Some(out) = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5)) else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        stdout.contains("llama-server") && stdout.contains(&format!("\"{pid}\""))
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        false
    }
}

fn kill_and_reap_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }

    #[cfg(unix)]
    let unix_pid = valid_unix_pid(child.id());

    #[cfg(unix)]
    if let Some(pid) = unix_pid {
        let pgid = -pid;
        unsafe {
            let _ = libc::kill(pgid, libc::SIGTERM);
            let _ = libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
    }

    let _ = child.kill();
    #[cfg(unix)]
    if let Some(pid) = unix_pid {
        let pgid = -pid;
        unsafe {
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
    }
    let _ = child.wait();
}

fn stop_managed_server_locked() -> Result<bool, String> {
    let Some(state) = load_server_state() else {
        remove_server_key();
        return Ok(false);
    };
    let mut stopped = false;

    if process_alive(state.pid) {
        #[cfg(unix)]
        {
            if let Some(pid) = valid_unix_pid(state.pid) {
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGTERM);
                    let _ = libc::kill(pid, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline && process_alive(state.pid) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                if process_alive(state.pid) {
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGKILL);
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
                stopped = true;
            }
        }
        #[cfg(target_os = "windows")]
        {
            let pid_str = state.pid.to_string();
            let mut cmd = Command::new("taskkill");
            cmd.args(["/PID", &pid_str, "/T", "/F"]);
            let _ = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && process_alive(state.pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            stopped = true;
        }
    }

    evict_cached_engine(&state.endpoint_base);
    remove_server_state();
    remove_server_key();
    Ok(stopped)
}

/// Stop any managed `llama-server` process cleanly while holding the cross-process lock.
pub fn stop_managed_server() -> Result<bool, String> {
    let _lock = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(10)))?;
    stop_managed_server_locked()
}

/// Stop the managed `llama-server` ONLY if `server.json` records `owner_pid == Some(pid)`,
/// preserving CLI background daemons launched by another process.
pub fn stop_if_owned_by_pid(pid: u32) {
    let Some(state) = load_server_state() else {
        return;
    };
    if state.owner_pid != Some(pid) {
        return;
    }
    let Ok(_lock) = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(3))) else {
        return;
    };
    if load_server_state().is_some_and(|current| current.owner_pid == Some(pid)) {
        let _ = stop_managed_server_locked();
    }
}

fn build_probe_http_client(pooled: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(2));
    if pooled {
        builder = builder
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Some(Duration::from_secs(30)));
    } else {
        builder = builder.pool_max_idle_per_host(0);
    }
    builder
        .build()
        .map_err(|e| format!("Failed initializing probe HTTP client: {e}"))
}

fn probe_http_client() -> Result<&'static reqwest::Client, String> {
    if let Some(client) = PROBE_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let built = build_probe_http_client(true)?;
    let _ = PROBE_HTTP_CLIENT.set(built);
    PROBE_HTTP_CLIENT
        .get()
        .ok_or_else(|| "HTTP client unavailable".to_owned())
}

/// Query `/health` and `/v1/models` on a loopback endpoint.
pub async fn probe_server(endpoint_base: &str) -> LocalServerStatus {
    let Ok(client) = probe_http_client() else {
        let base = normalize_loopback_endpoint_base(endpoint_base)
            .unwrap_or_else(|_| endpoint_base.trim().to_owned());
        let saved = load_live_server_state();
        let managed = saved
            .as_ref()
            .is_some_and(|s| endpoint_matches_managed(s, &base));
        return LocalServerStatus {
            healthy: false,
            managed,
            endpoint_base: base,
            active_model: saved
                .as_ref()
                .filter(|_| managed)
                .map(|s| s.model_id.clone()),
            served_models: Vec::new(),
            state: if managed { saved } else { None },
            detail: "HTTP client unavailable".into(),
        };
    };
    probe_server_with_client(endpoint_base, client).await
}

async fn probe_server_with_client(
    endpoint_base: &str,
    client: &reqwest::Client,
) -> LocalServerStatus {
    let base = match normalize_loopback_endpoint_base(endpoint_base) {
        Ok(b) => b,
        Err(detail) => {
            return LocalServerStatus {
                healthy: false,
                managed: false,
                endpoint_base: endpoint_base.trim().to_owned(),
                active_model: None,
                served_models: Vec::new(),
                state: None,
                detail,
            };
        }
    };

    let health_url = health_url_from_base(&base);
    let models_url = format!("{}/models", base.trim_end_matches('/'));

    let saved = load_live_server_state();
    let managed = saved
        .as_ref()
        .is_some_and(|s| endpoint_matches_managed(s, &base));

    let resolved_key = resolve_local_api_key(&base);
    let managed_key_missing = matches!(resolved_key, ResolvedLocalApiKey::ManagedKeyUnavailable);
    let invalid_env_key = matches!(resolved_key, ResolvedLocalApiKey::InvalidEnvKey);
    let bearer_token = match &resolved_key {
        ResolvedLocalApiKey::Managed(k) | ResolvedLocalApiKey::EnvOverride(k) => Some(k.as_str()),
        _ => None,
    };

    let mut header_engine: Option<LocalServingEngine> = None;
    let health_ok = match client
        .get(&health_url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            header_engine = classify_engine_from_headers(resp.headers());
            true
        }
        Ok(resp) if resp.status().as_u16() == 503 => {
            if let Some(eng) = classify_engine_from_headers(resp.headers()) {
                cache_detected_engine(&base, eng);
            } else if managed {
                cache_detected_engine(&base, LocalServingEngine::LlamaServer);
            }
            return LocalServerStatus {
                healthy: false,
                managed,
                endpoint_base: base,
                active_model: saved
                    .as_ref()
                    .filter(|_| managed)
                    .map(|s| s.model_id.clone()),
                served_models: Vec::new(),
                state: if managed { saved } else { None },
                detail: "Local LLM server is loading model weights…".into(),
            };
        }
        Ok(resp) => {
            header_engine = classify_engine_from_headers(resp.headers());
            false
        }
        _ => false,
    };

    let mut served_models = Vec::new();
    let mut models_unauthorized = false;
    let mut models_engine: Option<LocalServingEngine> = None;
    let mut models_req = client.get(&models_url).timeout(Duration::from_secs(3));
    if let Some(token) = bearer_token {
        models_req = models_req.bearer_auth(token);
    }
    let models_ok = match models_req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if header_engine.is_none() {
                header_engine = classify_engine_from_headers(resp.headers());
            }
            if let Ok(bytes) = super::read_bounded_response_bytes(
                resp,
                MAX_PROBE_RESPONSE_BYTES,
                "/v1/models",
            )
            .await
            {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    models_engine = classify_engine_from_models_json(&val);
                    if let Some(arr) = val["data"].as_array() {
                        for item in arr {
                            if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                                served_models.push(id.to_owned());
                            }
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        }
        Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => {
            if header_engine.is_none() {
                header_engine = classify_engine_from_headers(resp.headers());
            }
            models_unauthorized = true;
            false
        }
        Ok(resp) => {
            if header_engine.is_none() {
                header_engine = classify_engine_from_headers(resp.headers());
            }
            false
        }
        _ => false,
    };

    let is_ollama_default_port = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .is_some_and(|port| port == 11434);
    let detected_engine = if managed {
        LocalServingEngine::LlamaServer
    } else if let Some(eng) = models_engine.or(header_engine) {
        eng
    } else if models_ok && !health_ok && is_ollama_default_port {
        LocalServingEngine::Ollama
    } else {
        LocalServingEngine::ExternalOpenAi
    };

    if managed {
        cache_detected_engine(&base, LocalServingEngine::LlamaServer);
    } else if models_ok || models_engine.is_some() || header_engine.is_some() {
        cache_detected_engine(&base, detected_engine);
    } else if !health_ok && !models_unauthorized {
        evict_cached_engine(&base);
    }

    let healthy = !models_unauthorized
        && !managed_key_missing
        && !invalid_env_key
        && models_ok
        && (health_ok || !served_models.is_empty());
    let active_model = saved
        .as_ref()
        .filter(|_| managed)
        .map(|s| s.model_id.clone())
        .or_else(|| served_models.first().cloned());

    let detail = if managed_key_missing {
        "Managed Local LLM API key is missing or unreadable (restart server to regenerate server.key)."
            .into()
    } else if models_unauthorized {
        "Local LLM endpoint rejected authentication (HTTP 401/403). Check server.key or PERSONAS_LOCAL_LLM_API_KEY."
            .into()
    } else if invalid_env_key {
        "PERSONAS_LOCAL_LLM_API_KEY contains invalid characters.".into()
    } else if healthy {
        let engine_tag = if managed {
            None
        } else {
            match detected_engine {
                LocalServingEngine::Vllm => Some("vLLM"),
                LocalServingEngine::Sglang => Some("SGLang"),
                LocalServingEngine::Ollama => Some("Ollama"),
                LocalServingEngine::LlamaServer => Some("llama-server"),
                LocalServingEngine::ExternalOpenAi => None,
            }
        };
        match (engine_tag, &active_model) {
            (Some(eng), Some(m)) => format!("Running ({eng}) · serving {m}"),
            (Some(eng), None) => format!("Running ({eng})"),
            (None, Some(m)) => format!("Running · serving {m}"),
            (None, None) => "Running".into(),
        }
    } else if managed
        && saved
            .as_ref()
            .is_some_and(|s| s.status.eq_ignore_ascii_case("starting"))
    {
        "Local LLM server is starting…".into()
    } else {
        "Local LLM server is not running".into()
    };

    LocalServerStatus {
        healthy,
        managed,
        endpoint_base: base,
        active_model,
        served_models,
        state: if managed { saved } else { None },
        detail,
    }
}

pub fn probe_server_blocking(endpoint_base: &str) -> LocalServerStatus {
    let base = endpoint_base.to_owned();
    let run = move || match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(async {
            // Use a non-pooled local client bound to this throwaway runtime so
            // dropping the runtime never tears down Hyper drivers in PROBE_HTTP_CLIENT.
            let Ok(client) = build_probe_http_client(false) else {
                return LocalServerStatus {
                    healthy: false,
                    managed: false,
                    endpoint_base: base.clone(),
                    active_model: None,
                    served_models: Vec::new(),
                    state: None,
                    detail: "HTTP client unavailable".into(),
                };
            };
            probe_server_with_client(&base, &client).await
        }),
        Err(_) => LocalServerStatus {
            healthy: false,
            managed: false,
            endpoint_base: base,
            active_model: None,
            served_models: Vec::new(),
            state: None,
            detail: "Async runtime unavailable".into(),
        },
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        let fallback_base = endpoint_base.to_owned();
        std::thread::spawn(run)
            .join()
            .unwrap_or_else(|_| LocalServerStatus {
                healthy: false,
                managed: false,
                endpoint_base: fallback_base,
                active_model: None,
                served_models: Vec::new(),
                state: None,
                detail: "Local LLM probe thread panicked".into(),
            })
    } else {
        run()
    }
}

/// Locate an existing working `llama-server` binary (explicit override, managed `bin/current`, `bin`, or PATH).
pub fn find_installed_llama_server() -> Option<(PathBuf, Option<PathBuf>)> {
    if let Ok(custom) = std::env::var("AI_PERSONAS_LLAMA_SERVER") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() && verify_llama_binary(&p, p.parent()) {
            let parent = p.parent().map(Path::to_path_buf);
            return Some((p, parent));
        }
    }
    if let Some(bin_dir) = super::bin_dir() {
        let current_dir = bin_dir.join("current");
        let current_bin = current_dir.join(llama_server_exe_name());
        if current_bin.is_file() && verify_llama_binary(&current_bin, Some(&current_dir)) {
            return Some((current_bin, Some(current_dir)));
        }
        let direct = bin_dir.join(llama_server_exe_name());
        if direct.is_file() && verify_llama_binary(&direct, Some(&bin_dir)) {
            return Some((direct, Some(bin_dir)));
        }
        if let Ok(entries) = fs::read_dir(&bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path != current_dir {
                    let fname = entry.file_name();
                    if fname.to_string_lossy().starts_with("extract-") {
                        continue;
                    }
                    let sub = path.join(llama_server_exe_name());
                    if sub.is_file() && verify_llama_binary(&sub, Some(&path)) {
                        return Some((sub, Some(path)));
                    }
                }
            }
        }
    }
    if verify_llama_binary(Path::new(llama_server_exe_name()), None) {
        return Some((PathBuf::from(llama_server_exe_name()), None));
    }
    None
}

fn llama_server_exe_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

fn strip_secret_env_vars(cmd: &mut Command) {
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

fn verify_llama_binary(bin: &Path, lib_dir: Option<&Path>) -> bool {
    let mut cmd = Command::new(bin);
    strip_secret_env_vars(&mut cmd);
    cmd.arg("--version");
    if let Some(dir) = lib_dir {
        apply_library_path(&mut cmd, dir);
    }
    run_cmd_with_timeout(&mut cmd, Duration::from_secs(5)).is_some_and(|out| out.status.success())
}

fn binary_help_text(bin: &Path, lib_dir: Option<&Path>) -> String {
    let mut cmd = Command::new(bin);
    strip_secret_env_vars(&mut cmd);
    cmd.arg("--help");
    if let Some(dir) = lib_dir {
        apply_library_path(&mut cmd, dir);
    }
    let Some(out) = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return String::new();
    };
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn help_contains_token(help_text: &str, token: &str) -> bool {
    let bytes = help_text.as_bytes();
    let mut start = 0;
    while let Some(rel) = help_text[start..].find(token) {
        let idx = start + rel;
        let end = idx + token.len();
        let left_ok = idx == 0 || {
            let b = bytes[idx - 1];
            !b.is_ascii_alphanumeric() && b != b'-' && b != b'_'
        };
        let right_ok = end == bytes.len() || {
            let b = bytes[end];
            !b.is_ascii_alphanumeric() && b != b'-' && b != b'_'
        };
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

fn help_contains_active_flag_token(help_text: &str, token: &str) -> bool {
    let bytes = help_text.as_bytes();
    let mut start = 0;
    while let Some(rel) = help_text[start..].find(token) {
        let idx = start + rel;
        let end = idx + token.len();
        let left_ok = idx == 0 || {
            let b = bytes[idx - 1];
            !b.is_ascii_alphanumeric() && b != b'-' && b != b'_'
        };
        let right_ok = end == bytes.len() || {
            let b = bytes[end];
            !b.is_ascii_alphanumeric() && b != b'-' && b != b'_'
        };
        if left_ok && right_ok {
            let line_start = help_text[..idx].rfind('\n').map_or(0, |n| n + 1);
            let line_end = help_text[end..]
                .find('\n')
                .map_or(help_text.len(), |n| end + n);
            let line = &help_text[line_start..line_end];
            if !line.to_ascii_lowercase().contains("has been removed") {
                return true;
            }
        }
        start = end;
    }
    false
}

fn help_supports_flag(help_text: &str, flag: &str) -> bool {
    if help_text.is_empty() {
        return false;
    }
    if help_contains_active_flag_token(help_text, flag) {
        return true;
    }
    if let Some(rest) = flag.strip_prefix("--no-") {
        return help_contains_active_flag_token(help_text, &format!("--[no-]{rest}"));
    }
    if let Some(rest) = flag.strip_prefix("--") {
        return help_contains_active_flag_token(help_text, &format!("--[no-]{rest}"));
    }
    false
}

/// Build safe, draft-model-free n-gram speculative decoding CLI arguments
/// strictly from flags verified active in `llama-server --help` output.
fn speculative_ngram_args(help_text: &str) -> Vec<&'static str> {
    if help_text.is_empty() {
        return Vec::new();
    }
    // Modern llama.cpp (e.g. b13033+) exposes `--spec-type` with comma-separated methods
    // and per-method `--spec-ngram-simple-*` / `--spec-ngram-mod-*` parameters.
    if help_supports_flag(help_text, "--spec-type") {
        if help_contains_token(help_text, "ngram-simple") {
            let mut args = vec!["--spec-type", "ngram-simple"];
            if help_supports_flag(help_text, "--spec-ngram-simple-size-n") {
                args.extend(["--spec-ngram-simple-size-n", "8"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-simple-size-m") {
                args.extend(["--spec-ngram-simple-size-m", "24"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-simple-min-hits") {
                args.extend(["--spec-ngram-simple-min-hits", "1"]);
            }
            return args;
        }
        if help_contains_token(help_text, "ngram-mod") {
            let mut args = vec!["--spec-type", "ngram-mod"];
            if help_supports_flag(help_text, "--spec-ngram-mod-n-match") {
                args.extend(["--spec-ngram-mod-n-match", "12"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-mod-n-min") {
                args.extend(["--spec-ngram-mod-n-min", "16"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-mod-n-max") {
                args.extend(["--spec-ngram-mod-n-max", "32"]);
            }
            return args;
        }
        if help_contains_token(help_text, "ngram-cache") {
            return vec!["--spec-type", "ngram-cache"];
        }
    }

    // Older or custom llama.cpp builds exposing `--speculative-type`.
    if help_supports_flag(help_text, "--speculative-type") {
        if help_contains_token(help_text, "ngram-simple") {
            let mut args = vec!["--speculative-type", "ngram-simple"];
            if help_supports_flag(help_text, "--spec-ngram-size-n") {
                args.extend(["--spec-ngram-size-n", "8"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-size-m") {
                args.extend(["--spec-ngram-size-m", "24"]);
            }
            if help_supports_flag(help_text, "--spec-ngram-min-hits") {
                args.extend(["--spec-ngram-min-hits", "1"]);
            }
            return args;
        }
        if help_contains_token(help_text, "ngram-mod") {
            return vec!["--speculative-type", "ngram-mod"];
        }
        if help_contains_token(help_text, "ngram-cache") {
            return vec!["--speculative-type", "ngram-cache"];
        }
    }

    Vec::new()
}

fn parse_llama_gpu_devices_stream(text: &str) -> Vec<String> {
    let mut in_section = false;
    let mut devices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !in_section {
            if trimmed.to_ascii_lowercase().starts_with("available devices:") {
                in_section = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        // Device lines under "Available devices:" are indented; a non-indented line ends the section.
        if !line.starts_with(' ') && !line.starts_with('\t') {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "(none)"
            || lower == "none"
            || lower.contains("llvmpipe")
            || lower.contains("lavapipe")
            || lower.contains("swiftshader")
            || lower.contains("softpipe")
            || lower.contains("microsoft basic render")
        {
            continue;
        }
        let Some((prefix, _rest)) = lower.split_once(':') else {
            continue;
        };
        let prefix = prefix.trim();
        let is_gpu_backend = [
            "cuda", "rocm", "hip", "vulkan", "metal", "mtl", "sycl", "opencl",
        ]
        .iter()
        .any(|b| prefix.starts_with(b));
        if is_gpu_backend {
            devices.push(trimmed.to_owned());
        }
    }
    devices
}

fn probe_llama_gpu_devices_checked(bin: &Path, lib_dir: Option<&Path>) -> Option<Vec<String>> {
    let mut cmd = Command::new(bin);
    strip_secret_env_vars(&mut cmd);
    cmd.arg("--list-devices");
    if let Some(dir) = lib_dir {
        apply_library_path(&mut cmd, dir);
    }
    let out = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5))?;
    if !out.status.success() {
        return None;
    }
    let mut devices = parse_llama_gpu_devices_stream(&String::from_utf8_lossy(&out.stdout));
    for dev in parse_llama_gpu_devices_stream(&String::from_utf8_lossy(&out.stderr)) {
        if !devices.contains(&dev) {
            devices.push(dev);
        }
    }
    Some(devices)
}

/// Probe hardware GPU devices actually usable by a `llama-server` binary via `--list-devices`,
/// filtering out `(none)` and software rasterizers such as `llvmpipe`.
pub fn probe_llama_gpu_devices(bin: &Path, lib_dir: Option<&Path>) -> Vec<String> {
    probe_llama_gpu_devices_checked(bin, lib_dir).unwrap_or_default()
}

fn load_install_meta(dir: &Path) -> Option<InstallMeta> {
    let bytes = fs::read(dir.join("install-meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_install_meta(dir: &Path, meta: &InstallMeta) {
    if let Ok(bytes) = serde_json::to_vec_pretty(meta) {
        let _ = fs::write(dir.join("install-meta.json"), bytes);
    }
}

fn apply_library_path(cmd: &mut Command, lib_dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        let mut paths = vec![lib_dir.to_path_buf()];
        if let Some(old) = std::env::var_os("LD_LIBRARY_PATH") {
            paths.extend(std::env::split_paths(&old));
        }
        for extra in ["/usr/local/cuda/lib64", "/opt/rocm/lib"] {
            let p = PathBuf::from(extra);
            if p.is_dir() && !paths.contains(&p) {
                paths.push(p);
            }
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("LD_LIBRARY_PATH", joined);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut paths = vec![lib_dir.to_path_buf()];
        if let Some(old) = std::env::var_os("DYLD_LIBRARY_PATH") {
            paths.extend(std::env::split_paths(&old));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("DYLD_LIBRARY_PATH", joined);
        }
    }
    #[cfg(target_os = "windows")]
    {
        let mut paths = vec![lib_dir.to_path_buf()];
        if let Some(old) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&old));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (cmd, lib_dir);
    }
}

#[derive(Clone)]
struct ReleaseCandidate {
    tag: String,
    asset_name: String,
    url: String,
    is_gpu_build: bool,
    cudart_asset: Option<(String, String)>,
}

fn release_url(tag: &str, name: &str) -> String {
    format!("https://github.com/ggml-org/llama.cpp/releases/download/{tag}/{name}")
}

fn cuda_version_at_least(cuda_version: Option<&str>, req_major: u32, req_minor: u32) -> bool {
    let Some(ver) = cuda_version else {
        return false;
    };
    let mut parts = ver.trim().split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    major > req_major || (major == req_major && minor >= req_minor)
}

fn release_asset_candidates(hw: &LocalHardwareProfile, tag: &str) -> Vec<ReleaseCandidate> {
    let mut out: Vec<ReleaseCandidate> = Vec::new();
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;

    let mut push = |name: String, is_gpu_build: bool, cudart_name: Option<String>| {
        let url = release_url(tag, &name);
        let cudart_asset = cudart_name.map(|c| {
            let cu_url = release_url(tag, &c);
            (c, cu_url)
        });
        out.push(ReleaseCandidate {
            tag: tag.to_owned(),
            asset_name: name,
            url,
            is_gpu_build,
            cudart_asset,
        });
    };

    if os == "linux" && arch == "x86_64" {
        match &hw.accelerator {
            AcceleratorKind::Cuda { cuda_version } => {
                let cuda_135 = (
                    format!("llama-{tag}-bin-ubuntu-cuda-13.5-x64.tar.gz"),
                    format!("cudart-llama-{tag}-bin-ubuntu-cuda-13.5-x64.tar.gz"),
                );
                let cuda_128 = (
                    format!("llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
                    format!("cudart-llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
                );
                if cuda_version_at_least(cuda_version.as_deref(), 13, 5) {
                    push(cuda_135.0, true, Some(cuda_135.1));
                    push(cuda_128.0, true, Some(cuda_128.1));
                } else if cuda_version.is_none()
                    || cuda_version_at_least(cuda_version.as_deref(), 12, 8)
                {
                    push(cuda_128.0, true, Some(cuda_128.1));
                    if cuda_version.is_none() {
                        push(cuda_135.0, true, Some(cuda_135.1));
                    }
                }
                push(format!("llama-{tag}-bin-ubuntu-vulkan-x64.tar.gz"), true, None);
                push(format!("llama-{tag}-bin-ubuntu-x64.tar.gz"), false, None);
            }
            AcceleratorKind::Rocm => {
                push(format!("llama-{tag}-bin-ubuntu-rocm-10.0-x64.tar.gz"), true, None);
                push(format!("llama-{tag}-bin-ubuntu-vulkan-x64.tar.gz"), true, None);
                push(format!("llama-{tag}-bin-ubuntu-x64.tar.gz"), false, None);
            }
            AcceleratorKind::Vulkan => {
                push(format!("llama-{tag}-bin-ubuntu-vulkan-x64.tar.gz"), true, None);
                push(format!("llama-{tag}-bin-ubuntu-x64.tar.gz"), false, None);
            }
            AcceleratorKind::Cpu | AcceleratorKind::Metal | AcceleratorKind::Tpu => {
                push(format!("llama-{tag}-bin-ubuntu-x64.tar.gz"), false, None);
            }
        }
    } else if os == "linux" && arch == "aarch64" {
        if let AcceleratorKind::Cuda { cuda_version } = &hw.accelerator {
            if cuda_version.is_none() || cuda_version_at_least(cuda_version.as_deref(), 13, 5) {
                push(
                    format!("llama-{tag}-bin-ubuntu-cuda-13.5-arm64.tar.gz"),
                    true,
                    Some(format!("cudart-llama-{tag}-bin-ubuntu-cuda-13.5-arm64.tar.gz")),
                );
            }
        }
        if hw.has_gpu() {
            push(format!("llama-{tag}-bin-ubuntu-vulkan-arm64.tar.gz"), true, None);
        }
        push(format!("llama-{tag}-bin-ubuntu-arm64.tar.gz"), false, None);
    } else if os == "macos" && arch == "aarch64" {
        push(
            format!("llama-{tag}-bin-macos-arm64.tar.gz"),
            hw.has_gpu(),
            None,
        );
    } else if os == "macos" {
        push(format!("llama-{tag}-bin-macos-x64.tar.gz"), false, None);
    } else if os == "windows" && arch == "x86_64" {
        match &hw.accelerator {
            AcceleratorKind::Cuda { cuda_version } => {
                // Note: Windows cudart companion zip filenames intentionally omit `{tag}`.
                let cuda_135 = (
                    format!("llama-{tag}-bin-win-cuda-13.5-x64.zip"),
                    "cudart-llama-bin-win-cuda-13.5-x64.zip".to_owned(),
                );
                let cuda_124 = (
                    format!("llama-{tag}-bin-win-cuda-12.4-x64.zip"),
                    "cudart-llama-bin-win-cuda-12.4-x64.zip".to_owned(),
                );
                if cuda_version_at_least(cuda_version.as_deref(), 13, 5) {
                    push(cuda_135.0, true, Some(cuda_135.1));
                    push(cuda_124.0, true, Some(cuda_124.1));
                } else if cuda_version.is_none()
                    || cuda_version_at_least(cuda_version.as_deref(), 12, 4)
                {
                    push(cuda_124.0, true, Some(cuda_124.1));
                    if cuda_version.is_none() {
                        push(cuda_135.0, true, Some(cuda_135.1));
                    }
                }
                push(format!("llama-{tag}-bin-win-vulkan-x64.zip"), true, None);
                push(format!("llama-{tag}-bin-win-cpu-x64.zip"), false, None);
            }
            AcceleratorKind::Rocm => {
                push(format!("llama-{tag}-bin-win-rocm-10.0-x64.zip"), true, None);
                push(format!("llama-{tag}-bin-win-vulkan-x64.zip"), true, None);
                push(format!("llama-{tag}-bin-win-cpu-x64.zip"), false, None);
            }
            AcceleratorKind::Vulkan => {
                push(format!("llama-{tag}-bin-win-vulkan-x64.zip"), true, None);
                push(format!("llama-{tag}-bin-win-cpu-x64.zip"), false, None);
            }
            AcceleratorKind::Cpu | AcceleratorKind::Metal | AcceleratorKind::Tpu => {
                push(format!("llama-{tag}-bin-win-cpu-x64.zip"), false, None);
            }
        }
    } else if os == "windows" && arch == "aarch64" {
        if let AcceleratorKind::Cuda { cuda_version } = &hw.accelerator {
            if cuda_version.is_none() || cuda_version_at_least(cuda_version.as_deref(), 13, 5) {
                push(
                    format!("llama-{tag}-bin-win-cuda-13.5-arm64.zip"),
                    true,
                    Some("cudart-llama-bin-win-cuda-13.5-arm64.zip".to_owned()),
                );
            }
        }
        if hw.has_gpu() {
            push(format!("llama-{tag}-bin-win-vulkan-arm64.zip"), true, None);
        }
        push(format!("llama-{tag}-bin-win-cpu-arm64.zip"), false, None);
    }

    out
}

fn cleanup_download_artifacts(dest: &Path) {
    let _ = fs::remove_file(dest);
    let _ = fs::remove_file(PathBuf::from(format!("{}.part", dest.display())));
    let _ = fs::remove_file(PathBuf::from(format!("{}.etag", dest.display())));
}

fn cleanup_stale_extract_dirs(bin_root: &Path) {
    if let Ok(entries) = fs::read_dir(bin_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && entry.file_name().to_string_lossy().starts_with("extract-") {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

fn validate_extracted_tree_no_escape(extract_dir: &Path) -> Result<(), String> {
    let canonical_root = crate::platform::canonicalize(extract_dir)
        .map_err(|e| format!("Failed resolving extract dir {}: {e}", extract_dir.display()))?;
    let mut stack = vec![extract_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("Failed reading extracted dir {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                format!("Failed inspecting extracted entry {}: {e}", path.display())
            })?;
            if crate::platform::is_reparse_or_symlink(&meta) {
                let resolved = crate::platform::canonicalize(&path).map_err(|_| {
                    format!(
                        "Refusing archive with dangling or unsafe symlink {}",
                        path.display()
                    )
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(format!(
                        "Refusing archive with out-of-tree symlink {}",
                        path.display()
                    ));
                }
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn extract_archive(archive_path: &Path, asset_name: &str, extract_dir: &Path) -> Result<(), String> {
    let _ = fs::remove_dir_all(extract_dir);
    fs::create_dir_all(extract_dir).map_err(|e| format!("Failed creating extract dir: {e}"))?;
    if asset_name.ends_with(".tar.gz") {
        let mut cmd = Command::new("tar");
        strip_secret_env_vars(&mut cmd);
        cmd.args(["--no-same-owner", "-xzf"])
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir);
        let out = run_cmd_with_timeout(&mut cmd, Duration::from_secs(120))
            .ok_or_else(|| "Failed executing tar (or extraction timed out).".to_owned())?;
        if out.status.success() {
            validate_extracted_tree_no_escape(extract_dir)
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if stderr.is_empty() {
                Err(format!("tar extraction failed ({})", out.status))
            } else {
                Err(format!("tar extraction failed: {stderr}"))
            }
        }
    } else {
        extract_zip_file(archive_path, extract_dir)
    }
}

fn is_shared_lib_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".dll")
        || lower.ends_with(".so")
        || lower.contains(".so.")
        || lower.ends_with(".dylib")
}

fn copy_shared_libs_recursive(src_dir: &Path, dst_dir: &Path) -> Result<usize, String> {
    let mut copied = 0usize;
    let entries = fs::read_dir(src_dir)
        .map_err(|e| format!("Failed reading extracted cudart dir {}: {e}", src_dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            copied += copy_shared_libs_recursive(&path, dst_dir)?;
            continue;
        }
        let fname = entry.file_name();
        let fname_str = fname.to_string_lossy();
        if !is_shared_lib_filename(&fname_str) {
            continue;
        }
        let dst = dst_dir.join(&fname);
        let _ = fs::remove_file(&dst);

        #[cfg(unix)]
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                let norm: Vec<_> = target
                    .components()
                    .filter(|c| !matches!(c, std::path::Component::CurDir))
                    .collect();
                if norm.len() == 1 {
                    if let std::path::Component::Normal(name) = norm[0] {
                        std::os::unix::fs::symlink(name, &dst).map_err(|e| {
                            format!("Failed creating symlink {}: {e}", dst.display())
                        })?;
                        copied += 1;
                        continue;
                    }
                }
            }
        }

        if path.is_file() {
            fs::copy(&path, &dst).map_err(|e| {
                format!(
                    "Failed copying shared library {} -> {}: {e}",
                    path.display(),
                    dst.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
            }
            copied += 1;
        }
    }
    Ok(copied)
}

/// Ensure `llama-server` is installed locally; downloads the appropriate GPU or CPU build
/// from official `ggml-org/llama.cpp` releases if not yet present, upgrading cached
/// builds when a GPU is present or the pinned tag changed.
pub async fn ensure_llama_server(
    hw: &LocalHardwareProfile,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let _lock = CrossProcessLock::acquire(cancel.as_ref()).await?;
    ensure_llama_server_locked(hw, on_progress, cancel).await
}

fn parse_llama_build_number(tag: &str) -> Option<u64> {
    tag.trim()
        .strip_prefix('b')
        .or_else(|| tag.trim().strip_prefix('B'))
        .and_then(|rest| rest.parse::<u64>().ok())
}

fn llama_tag_at_least(installed: &str, required: &str) -> bool {
    if installed.trim() == required.trim() {
        return true;
    }
    match (
        parse_llama_build_number(installed),
        parse_llama_build_number(required),
    ) {
        (Some(inst), Some(req)) => inst >= req,
        _ => false,
    }
}

/// Resolve the latest published `ggml-org/llama.cpp` binary build tag (`bNNNNN` >= `PINNED_LLAMA_CPP_TAG`)
/// so local `llama-server` automatically picks up security patches. Uses env TLS + proxy config
/// (never `.no_proxy()`) and caches the result for 15 minutes to avoid GitHub rate limits.
async fn resolve_latest_llama_cpp_tag(want_gpu: bool) -> String {
    static TAG_CACHE: OnceLock<std::sync::Mutex<Option<(bool, String, std::time::Instant)>>> =
        OnceLock::new();
    if let Ok(guard) = TAG_CACHE.get_or_init(|| std::sync::Mutex::new(None)).lock() {
        if let Some((cached_gpu, ref cached_tag, fetched_at)) = *guard {
            if cached_gpu == want_gpu && fetched_at.elapsed() < Duration::from_secs(900) {
                return cached_tag.clone();
            }
        }
    }
    let min_build = parse_llama_build_number(PINNED_LLAMA_CPP_TAG).unwrap_or(0);
    let Ok(client) = crate::http_fetch::client_builder_with_env_tls(reqwest::Client::builder())
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return PINNED_LLAMA_CPP_TAG.to_owned();
    };
    let resp = match client
        .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10")
        .header("User-Agent", "ai-personas-local-llm/0.4")
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return PINNED_LLAMA_CPP_TAG.to_owned(),
    };
    let Ok(raw) = super::read_bounded_response_bytes(
        resp,
        MAX_GITHUB_RELEASES_BYTES,
        "GitHub releases",
    )
    .await
    else {
        return PINNED_LLAMA_CPP_TAG.to_owned();
    };
    let Ok(Value::Array(releases)) = serde_json::from_slice::<Value>(&raw) else {
        return PINNED_LLAMA_CPP_TAG.to_owned();
    };
    let mut best: Option<(u64, String)> = None;
    for rel in releases {
        if rel["draft"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(tag) = rel["tag_name"].as_str().map(str::trim) else {
            continue;
        };
        let Some(num) = parse_llama_build_number(tag) else {
            continue;
        };
        if num < min_build {
            continue;
        }
        let has_binary_assets = rel["assets"].as_array().is_some_and(|arr| {
            arr.iter().any(|a| {
                a["name"].as_str().is_some_and(|n| {
                    if !n.starts_with(&format!("llama-{tag}-bin-")) {
                        return false;
                    }
                    if !want_gpu {
                        return true;
                    }
                    n.contains("-cuda-")
                        || n.contains("-vulkan-")
                        || n.contains("-rocm-")
                        || n.contains("-macos-arm64")
                })
            })
        });
        if !has_binary_assets {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| num > *b) {
            best = Some((num, tag.to_owned()));
        }
    }
    let resolved = best
        .map(|(_, t)| t)
        .unwrap_or_else(|| PINNED_LLAMA_CPP_TAG.to_owned());
    if let Ok(mut guard) = TAG_CACHE.get_or_init(|| std::sync::Mutex::new(None)).lock() {
        *guard = Some((want_gpu, resolved.clone(), std::time::Instant::now()));
    }
    resolved
}

async fn ensure_llama_server_locked(
    hw: &LocalHardwareProfile,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    // 1. Honor explicit user override immediately.
    if let Ok(custom) = std::env::var("AI_PERSONAS_LLAMA_SERVER") {
        let p = PathBuf::from(custom.trim());
        let p_check = p.clone();
        let ok = tokio::task::spawn_blocking(move || {
            p_check.is_file() && verify_llama_binary(&p_check, p_check.parent())
        })
        .await
        .unwrap_or(false);
        if ok {
            let parent = p.parent().map(Path::to_path_buf);
            return Ok((p, parent));
        }
    }

    let resolved_tag = resolve_latest_llama_cpp_tag(hw.has_gpu()).await;
    let tag = resolved_tag.as_str();
    let bin_root = super::bin_dir().ok_or("Could not resolve local-llm binary directory.")?;
    let current_dir = bin_root.join("current");
    let current_bin = current_dir.join(llama_server_exe_name());

    let mut existing_usable_fallback: Option<(PathBuf, Option<PathBuf>)> = None;

    // 2. Inspect cached managed `bin/current/` installation off the async worker thread.
    let cb = current_bin.clone();
    let cd = current_dir.clone();
    let current_ok = tokio::task::spawn_blocking(move || {
        cb.is_file() && verify_llama_binary(&cb, Some(&cd))
    })
    .await
    .unwrap_or(false);

    if current_ok {
        let meta = load_install_meta(&current_dir);
        let tag_matches = meta
            .as_ref()
            .is_some_and(|m| llama_tag_at_least(&m.tag, tag));
        if hw.has_gpu() {
            let cb = current_bin.clone();
            let cd = current_dir.clone();
            let gpu_devs =
                tokio::task::spawn_blocking(move || probe_llama_gpu_devices(&cb, Some(&cd)))
                    .await
                    .unwrap_or_default();
            if !gpu_devs.is_empty() && tag_matches {
                return Ok((current_bin, Some(current_dir)));
            }
            on_progress(PullProgress {
                phase: "runtime_install".into(),
                message: format!(
                    "Upgrading cached llama-server for {} GPU acceleration ({tag})…",
                    hw.accelerator.short_tag()
                ),
                downloaded_bytes: 0,
                total_bytes: None,
                speed_bytes_per_sec: 0.0,
            });
            // Keep any running server alive until the replacement binary downloads and verifies.
            existing_usable_fallback = Some((current_bin.clone(), Some(current_dir.clone())));
        } else if tag_matches {
            return Ok((current_bin, Some(current_dir)));
        } else {
            on_progress(PullProgress {
                phase: "runtime_install".into(),
                message: format!("Upgrading cached llama-server to {tag}…"),
                downloaded_bytes: 0,
                total_bytes: None,
                speed_bytes_per_sec: 0.0,
            });
            existing_usable_fallback = Some((current_bin.clone(), Some(current_dir.clone())));
        }
    } else if let Some((found_bin, found_lib)) =
        tokio::task::spawn_blocking(find_installed_llama_server)
            .await
            .ok()
            .flatten()
    {
        let usable = if !hw.has_gpu() {
            true
        } else {
            let fb = found_bin.clone();
            let fl = found_lib.clone();
            !tokio::task::spawn_blocking(move || probe_llama_gpu_devices(&fb, fl.as_deref()))
                .await
                .unwrap_or_default()
                .is_empty()
        };
        if usable {
            return Ok((found_bin, found_lib));
        }
        existing_usable_fallback = Some((found_bin, found_lib));
    }

    fs::create_dir_all(&bin_root).map_err(|e| format!("Failed creating bin dir: {e}"))?;
    cleanup_stale_extract_dirs(&bin_root);

    let latest_all = release_asset_candidates(hw, tag);
    let pinned_all = if tag != PINNED_LLAMA_CPP_TAG {
        release_asset_candidates(hw, PINNED_LLAMA_CPP_TAG)
    } else {
        Vec::new()
    };
    // Always try ALL GPU builds (latest GPU, then pinned GPU) before any CPU fallback
    // so a mid-upload GitHub release can never silently downgrade a GPU host to CPU-only.
    let mut candidates = Vec::new();
    candidates.extend(latest_all.iter().filter(|c| c.is_gpu_build).cloned());
    candidates.extend(pinned_all.iter().filter(|c| c.is_gpu_build).cloned());
    candidates.extend(latest_all.into_iter().filter(|c| !c.is_gpu_build));
    candidates.extend(pinned_all.into_iter().filter(|c| !c.is_gpu_build));
    if candidates.is_empty() {
        if let Some(fallback) = existing_usable_fallback {
            return Ok(fallback);
        }
        return Err(format!(
            "No prebuilt llama.cpp release matched {}/{}. Install llama-server in PATH or set AI_PERSONAS_LLAMA_SERVER.",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }

    let mut last_err = String::new();
    for candidate in candidates {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled llama-server installation.".into());
        }
        let asset_name = candidate.asset_name;
        on_progress(PullProgress {
            phase: "runtime_install".into(),
            message: format!("Downloading llama.cpp runtime ({asset_name})…"),
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bytes_per_sec: 0.0,
        });

        let archive_path = bin_root.join(&asset_name);
        if let Err(e) = download_file_resumable(
            &candidate.url,
            &archive_path,
            false,
            "runtime_install",
            &asset_name,
            on_progress,
            cancel.clone(),
        )
        .await
        {
            last_err = e;
            cleanup_download_artifacts(&archive_path);
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("Cancelled llama-server installation.".into());
            }
            continue;
        }

        on_progress(PullProgress {
            phase: "runtime_install".into(),
            message: format!("Extracting {asset_name}…"),
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bytes_per_sec: 0.0,
        });

        let extract_dir = bin_root.join(format!("extract-{tag}"));
        let ap_clone = archive_path.clone();
        let an_clone = asset_name.clone();
        let ed_clone = extract_dir.clone();
        let extracted =
            tokio::task::spawn_blocking(move || extract_archive(&ap_clone, &an_clone, &ed_clone))
                .await
                .map_err(|e| format!("Archive extraction task failed: {e}"))?;
        cleanup_download_artifacts(&archive_path);
        if let Err(e) = extracted {
            last_err = e;
            let _ = fs::remove_dir_all(&extract_dir);
            continue;
        }

        let Some((bin_path, lib_dir)) = locate_binary_in_dir(&extract_dir, llama_server_exe_name())
        else {
            last_err = format!("Archive {asset_name} did not contain llama-server.");
            let _ = fs::remove_dir_all(&extract_dir);
            continue;
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755));
        }

        let bp_probe = bin_path.clone();
        let ld_probe = lib_dir.clone();
        let (mut runnable, mut gpu_devs) = tokio::task::spawn_blocking(move || {
            let ok = verify_llama_binary(&bp_probe, Some(&ld_probe));
            let devs = if ok {
                probe_llama_gpu_devices(&bp_probe, Some(&ld_probe))
            } else {
                Vec::new()
            };
            (ok, devs)
        })
        .await
        .unwrap_or((false, Vec::new()));

        // For CUDA archives, only download companion `cudart` runtime libraries if
        // `llama-server --list-devices` did not expose any GPU devices with host libraries.
        if candidate.is_gpu_build && gpu_devs.is_empty() {
            if let Some((cudart_name, cudart_url)) = candidate.cudart_asset {
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                    let _ = fs::remove_dir_all(&extract_dir);
                    return Err("Cancelled llama-server installation.".into());
                }
                on_progress(PullProgress {
                    phase: "runtime_install".into(),
                    message: format!("Downloading companion CUDA runtime ({cudart_name})…"),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed_bytes_per_sec: 0.0,
                });
                let cudart_archive = bin_root.join(&cudart_name);
                let cudart_extract = bin_root.join(format!("extract-cudart-{tag}"));
                let dl_res = download_file_resumable(
                    &cudart_url,
                    &cudart_archive,
                    false,
                    "runtime_install",
                    &cudart_name,
                    on_progress,
                    cancel.clone(),
                )
                .await;
                if dl_res.is_ok() {
                    let ca = cudart_archive.clone();
                    let cn = cudart_name.clone();
                    let ce = cudart_extract.clone();
                    let ld = lib_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if extract_archive(&ca, &cn, &ce).is_ok() {
                            let _ = copy_shared_libs_recursive(&ce, &ld);
                        }
                    })
                    .await;
                }
                cleanup_download_artifacts(&cudart_archive);
                let _ = fs::remove_dir_all(&cudart_extract);

                let bp_probe = bin_path.clone();
                let ld_probe = lib_dir.clone();
                let (ok2, devs2) = tokio::task::spawn_blocking(move || {
                    let ok = verify_llama_binary(&bp_probe, Some(&ld_probe));
                    let devs = if ok {
                        probe_llama_gpu_devices(&bp_probe, Some(&ld_probe))
                    } else {
                        Vec::new()
                    };
                    (ok, devs)
                })
                .await
                .unwrap_or((false, Vec::new()));
                runnable = ok2;
                gpu_devs = devs2;
            }
        }

        if !runnable {
            last_err = format!(
                "Downloaded {asset_name} could not execute on this host (likely missing driver library); trying next fallback."
            );
            let _ = fs::remove_dir_all(&extract_dir);
            continue;
        }

        if candidate.is_gpu_build && hw.has_gpu() && gpu_devs.is_empty() {
            last_err = format!(
                "Downloaded GPU build {asset_name} exposed no usable GPU devices via --list-devices; trying next fallback."
            );
            let _ = fs::remove_dir_all(&extract_dir);
            continue;
        }

        let _ = tokio::task::spawn_blocking(stop_managed_server_locked).await;
        let target_dir = bin_root.join("current");
        if let Err(err) = replace_directory_safely(&lib_dir, &target_dir) {
            let _ = fs::remove_dir_all(&extract_dir);
            if let Some(fallback) = existing_usable_fallback {
                return Ok(fallback);
            }
            return Err(err);
        }
        let _ = fs::remove_dir_all(&extract_dir);
        save_install_meta(
            &target_dir,
            &InstallMeta {
                tag: candidate.tag,
                asset_name,
                gpu_capable: !gpu_devs.is_empty(),
            },
        );
        let final_bin = target_dir.join(llama_server_exe_name());
        return Ok((final_bin, Some(target_dir)));
    }

    if let Some(fallback) = existing_usable_fallback {
        return Ok(fallback);
    }

    Err(format!(
        "Could not install a working llama-server binary: {last_err}"
    ))
}

fn replace_directory_safely(src_dir: &Path, target_dir: &Path) -> Result<(), String> {
    let target_name = target_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Invalid target directory path {}", target_dir.display()))?;
    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix)
        .map_err(|e| format!("Failed generating backup directory suffix: {e}"))?;
    let backup_dir =
        target_dir.with_file_name(format!("{target_name}.bak.{}", hex::encode(suffix)));

    let moved_existing = if target_dir.exists() {
        fs::rename(target_dir, &backup_dir).map_err(|e| {
            format!(
                "Failed staging existing runtime directory {}: {e}",
                target_dir.display()
            )
        })?;
        true
    } else {
        false
    };

    if let Err(err) = fs::rename(src_dir, target_dir) {
        if moved_existing {
            let _ = fs::rename(&backup_dir, target_dir);
        }
        return Err(format!("Failed installing llama.cpp runtime: {err}"));
    }

    if moved_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    Ok(())
}

fn locate_binary_in_dir(root: &Path, name: &str) -> Option<(PathBuf, PathBuf)> {
    let direct = root.join(name);
    if direct.is_file() {
        return Some((direct, root.to_path_buf()));
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = locate_binary_in_dir(&path, name) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_zip_file(archive: &Path, dest: &Path) -> Result<(), String> {
    const MAX_ZIP_ENTRIES: usize = 1024;
    const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
    const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

    let file = File::open(archive).map_err(|e| format!("Failed opening zip: {e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {e}"))?;
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Zip archive exceeds maximum entry count ({} > {MAX_ZIP_ENTRIES})",
            zip.len()
        ));
    }
    let mut total_bytes: u64 = 0;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            let limit = MAX_ENTRY_BYTES.min(remaining);
            let mut writer = File::create(&out).map_err(|e| e.to_string())?;
            let mut limited = entry.take(limit.saturating_add(1));
            let written = match std::io::copy(&mut limited, &mut writer) {
                Ok(n) => n,
                Err(e) => {
                    drop(writer);
                    let _ = fs::remove_file(&out);
                    return Err(e.to_string());
                }
            };
            if written > limit {
                drop(writer);
                let _ = fs::remove_file(&out);
                if written > MAX_ENTRY_BYTES {
                    return Err(format!(
                        "Zip entry {} exceeds maximum size ({MAX_ENTRY_BYTES} bytes)",
                        out.display()
                    ));
                }
                return Err(format!(
                    "Zip archive exceeds maximum total extracted size ({MAX_TOTAL_BYTES} bytes)"
                ));
            }
            total_bytes = total_bytes.saturating_add(written);
        }
    }
    Ok(())
}

fn is_valid_gguf(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if meta.len() < 10_000_000 {
        return false;
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"GGUF"
}

fn available_disk_bytes(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc == 0 {
            Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
        } else {
            None
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok != 0 {
            Some(free_avail)
        } else {
            None
        }
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = dir;
        None
    }
}

fn format_byte_size(bytes: u64) -> String {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB)
    }
}

fn http_error_hint(use_hf_auth: bool) -> &'static str {
    if use_hf_auth {
        " (check network or HF_TOKEN for gated repos)"
    } else {
        " (check network connectivity)"
    }
}

fn verify_file_sha256_blocking(path: &Path, expected_hex: &str) -> Result<(), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Failed opening {} for SHA-256 verification: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed reading {} for SHA-256 verification: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if actual.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err(format!(
            "SHA-256 mismatch for {}: expected {expected_hex}, got {actual}",
            path.display()
        ))
    }
}

/// Pull a GGUF model (including all shards for split GGUFs) from Hugging Face into the
/// local models directory with cross-process locking, HTTP Range/strong-ETag resume,
/// disk-space check, live progress updates, GGUF magic check, and SHA-256 verification.
pub async fn pull_model(
    spec: &LocalModelSpec,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    let _lock = CrossProcessLock::acquire(cancel.as_ref()).await?;
    pull_model_locked(spec, on_progress, cancel).await
}

async fn pull_model_locked(
    spec: &LocalModelSpec,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    let models_dir = super::models_dir().ok_or("Could not resolve local-llm models directory.")?;
    fs::create_dir_all(&models_dir).map_err(|e| format!("Failed creating models dir: {e}"))?;

    let mut files: Vec<(&str, Option<&str>)> = Vec::with_capacity(1 + spec.hf_extra_files.len());
    files.push((spec.hf_file.as_str(), spec.sha256.as_deref()));
    for (idx, extra) in spec.hf_extra_files.iter().enumerate() {
        let shard_sha = spec
            .hf_extra_sha256s
            .get(idx)
            .and_then(|opt| opt.as_deref());
        files.push((extra.as_str(), shard_sha));
    }
    let total_shards = files.len();

    let primary_target = models_dir.join(spec.local_filename());
    let all_present = files.iter().all(|(file, _)| {
        let p = models_dir.join(spec.local_filename_for(file));
        is_valid_gguf(&p)
    });
    if all_present {
        let total_size: u64 = files
            .iter()
            .filter_map(|(file, _)| fs::metadata(models_dir.join(spec.local_filename_for(file))).ok())
            .map(|m| m.len())
            .sum();
        let size = if total_size > 0 { total_size } else { spec.size_bytes };
        on_progress(PullProgress {
            phase: "model_pull".into(),
            message: format!("Model {} already downloaded.", spec.display_name),
            downloaded_bytes: size,
            total_bytes: Some(size),
            speed_bytes_per_sec: 0.0,
        });
        return Ok(primary_target);
    }

    if spec.size_bytes > 0 {
        let already_on_disk: u64 = files
            .iter()
            .map(|(file, _)| {
                let p = models_dir.join(spec.local_filename_for(file));
                if is_valid_gguf(&p) {
                    fs::metadata(&p).map(|m| m.len()).unwrap_or(0)
                } else {
                    let part = PathBuf::from(format!("{}.part", p.display()));
                    fs::metadata(&part).map(|m| m.len()).unwrap_or(0)
                }
            })
            .sum();
        let needed = spec
            .size_bytes
            .saturating_sub(already_on_disk)
            .saturating_add(256 * 1024 * 1024);
        if let Some(avail) = available_disk_bytes(&models_dir) {
            if avail < needed {
                return Err(format!(
                    "Insufficient disk space in {} to download {}: need {} free, only {} available.",
                    models_dir.display(),
                    spec.display_name,
                    format_byte_size(needed),
                    format_byte_size(avail),
                ));
            }
        }
    }

    for (shard_idx, (hf_file, expected_spec_sha)) in files.iter().enumerate() {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(format!("Download cancelled for {}.", spec.display_name));
        }
        let target = models_dir.join(spec.local_filename_for(hf_file));
        if is_valid_gguf(&target) {
            continue;
        }
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        let url = spec.hf_download_url_for_file(hf_file)?;
        let label = if total_shards > 1 {
            format!("{} (part {}/{})", spec.display_name, shard_idx + 1, total_shards)
        } else {
            spec.display_name.clone()
        };
        let linked_sha = download_file_resumable(
            &url,
            &target,
            true,
            "model_pull",
            &label,
            on_progress,
            cancel.clone(),
        )
        .await?;

        if !is_valid_gguf(&target) {
            let _ = fs::remove_file(&target);
            return Err(format!(
                "Downloaded file for {} ({hf_file}) is not a valid GGUF model (missing GGUF header).",
                spec.model_id
            ));
        }

        let expected_sha = expected_spec_sha
            .map(ToOwned::to_owned)
            .or(linked_sha);
        if let Some(sha) = expected_sha {
            on_progress(PullProgress {
                phase: "model_pull".into(),
                message: format!("Verifying SHA-256 for {label}…"),
                downloaded_bytes: fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
                total_bytes: fs::metadata(&target).ok().map(|m| m.len()),
                speed_bytes_per_sec: 0.0,
            });
            let verify_path = target.clone();
            let verify_sha = sha.clone();
            let verified = tokio::task::spawn_blocking(move || {
                verify_file_sha256_blocking(&verify_path, &verify_sha)
            })
            .await
            .map_err(|e| format!("SHA-256 verification task failed: {e}"))?;
            if let Err(err) = verified {
                let _ = fs::remove_file(&target);
                return Err(err);
            }
        }
    }

    Ok(primary_target)
}

fn is_strong_etag(etag: &str) -> bool {
    let trimmed = etag.trim();
    !trimmed.is_empty() && !trimmed.starts_with("W/") && !trimmed.starts_with("w/")
}

fn extract_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| is_strong_etag(s))
        .map(ToOwned::to_owned)
}

fn extract_hf_linked_sha256(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-linked-etag")
        .and_then(|v| v.to_str().ok())?
        .trim();
    if raw.starts_with("W/") || raw.starts_with("w/") {
        return None;
    }
    let stripped = raw.trim_matches('"').trim();
    let stripped = stripped.strip_prefix("sha256:").unwrap_or(stripped).trim();
    if stripped.len() == 64 && stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stripped.to_ascii_lowercase())
    } else {
        None
    }
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

async fn send_with_cancel(
    req: reqwest::RequestBuilder,
    cancel: Option<&Arc<AtomicBool>>,
    label: &str,
) -> Result<reqwest::Response, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(format!("Download cancelled for {label}."));
    }
    let send_fut = req.send();
    tokio::pin!(send_fut);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            res = &mut send_fut => {
                return res.map_err(|e| format!("Download request failed for {label}: {e}"));
            }
            _ = tick.tick() => {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(format!("Download cancelled for {label}."));
                }
            }
        }
    }
}

async fn download_file_resumable(
    url: &str,
    dest: &Path,
    use_hf_auth: bool,
    phase: &str,
    label: &str,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Option<String>, String> {
    let part = PathBuf::from(format!("{}.part", dest.display()));
    let etag_path = PathBuf::from(format!("{}.etag", dest.display()));

    let client = crate::http_fetch::client_builder_with_env_tls(reqwest::Client::builder())
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .user_agent("ai-personas/local-llm-v1")
        .build()
        .map_err(|e| format!("Failed initializing download client: {e}"))?;

    for attempt in 0..2 {
        let existing_bytes = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let saved_etag = fs::read_to_string(&etag_path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| is_strong_etag(s));

        let mut req = client.get(url);
        if use_hf_auth {
            req = add_hf_auth(req);
        }
        if existing_bytes > 0 {
            req = req.header(RANGE, format!("bytes={existing_bytes}-"));
            if let Some(etag) = &saved_etag {
                req = req.header(IF_RANGE, etag);
            }
        }

        let resp = send_with_cancel(req, cancel.as_ref(), label).await?;
        let status = resp.status();

        if status.as_u16() == 416 && existing_bytes > 0 {
            // Check via HEAD whether `.part` is already the complete blob before wiping it.
            let mut head_req = client.head(url);
            if use_hf_auth {
                head_req = add_hf_auth(head_req);
            }
            if let Ok(head_resp) = send_with_cancel(head_req, cancel.as_ref(), label).await {
                if head_resp.status().is_success() {
                    let head_len = head_resp.content_length().or_else(|| {
                        head_resp
                            .headers()
                            .get(CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<u64>().ok())
                    });
                    let head_etag = extract_etag(head_resp.headers());
                    let head_linked_sha = extract_hf_linked_sha256(head_resp.headers());
                    let etag_ok = match (&saved_etag, &head_etag) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    };
                    if head_len == Some(existing_bytes) && etag_ok {
                        rename_replace(&part, dest)
                            .map_err(|e| format!("Failed finalizing {}: {e}", dest.display()))?;
                        let _ = fs::remove_file(&etag_path);
                        on_progress(PullProgress {
                            phase: phase.into(),
                            message: format!(
                                "Downloaded {label} ({}).",
                                format_byte_size(existing_bytes)
                            ),
                            downloaded_bytes: existing_bytes,
                            total_bytes: Some(existing_bytes),
                            speed_bytes_per_sec: 0.0,
                        });
                        return Ok(head_linked_sha);
                    }
                }
            }
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&etag_path);
            if attempt == 0 {
                continue;
            }
            return Err(format!(
                "Download for {label} returned HTTP 416 after restart{}.",
                http_error_hint(use_hf_auth)
            ));
        }

        if !status.is_success() {
            if use_hf_auth {
                return Err(hf_http_error(
                    &format!("Download for {label} failed"),
                    status.as_u16(),
                ));
            }
            return Err(format!(
                "Download for {label} returned HTTP {}{}",
                status.as_u16(),
                http_error_hint(use_hf_auth)
            ));
        }

        let resp_etag = extract_etag(resp.headers());
        let linked_sha = extract_hf_linked_sha256(resp.headers());

        if status.as_u16() == 206 && existing_bytes > 0 {
            let etag_changed = match (&saved_etag, &resp_etag) {
                (Some(old), Some(new)) => old != new,
                _ => false,
            };
            let range_parsed = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);
            let range_valid = range_parsed
                .is_some_and(|(start, _end, _total)| start == existing_bytes);

            if etag_changed || !range_valid {
                drop(resp);
                let _ = fs::remove_file(&part);
                let _ = fs::remove_file(&etag_path);
                if attempt == 0 {
                    continue;
                }
                return Err(format!(
                    "Upstream file or Content-Range changed while resuming {label}; restart failed."
                ));
            }

            if saved_etag.is_none() {
                if let Some(etag) = &resp_etag {
                    let _ = fs::write(&etag_path, etag);
                }
            }

            let expected_total = range_parsed
                .and_then(|(_s, _e, total)| total)
                .or_else(|| {
                    resp.content_length()
                        .map(|len| len.saturating_add(existing_bytes))
                });
            stream_response_to_part(
                resp,
                &part,
                &etag_path,
                dest,
                existing_bytes,
                expected_total,
                phase,
                label,
                on_progress,
                cancel,
            )
            .await?;
            return Ok(linked_sha);
        }

        // Full 200 OK body from byte 0.
        if let Some(etag) = &resp_etag {
            let _ = fs::write(&etag_path, etag);
        } else {
            let _ = fs::remove_file(&etag_path);
        }
        let expected_total = resp.content_length();
        stream_response_to_part(
            resp,
            &part,
            &etag_path,
            dest,
            0,
            expected_total,
            phase,
            label,
            on_progress,
            cancel,
        )
        .await?;
        return Ok(linked_sha);
    }

    Err(format!("Failed downloading {label} after resume retry."))
}

fn rename_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(dst);
                fs::rename(src, dst).map_err(|_| err)
            }
            #[cfg(not(windows))]
            {
                Err(err)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_response_to_part(
    resp: reqwest::Response,
    part: &Path,
    etag_path: &Path,
    dest: &Path,
    resume_offset: u64,
    expected_total: Option<u64>,
    phase: &str,
    label: &str,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(), String> {
    if let (Some(total), Some(parent)) = (expected_total, dest.parent()) {
        let remaining = total.saturating_sub(resume_offset);
        if remaining > 50 * 1024 * 1024 {
            let needed = remaining.saturating_add(128 * 1024 * 1024);
            if let Some(avail) = available_disk_bytes(parent) {
                if avail < needed {
                    return Err(format!(
                        "Insufficient disk space in {} for {label}: need {} more, only {} available.",
                        parent.display(),
                        format_byte_size(needed),
                        format_byte_size(avail),
                    ));
                }
            }
        }
    }

    let mut file = if resume_offset > 0 {
        let mut opts = OpenOptions::new();
        opts.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts
            .open(part)
            .map_err(|e| format!("Failed opening partial file: {e}"))?;
        let meta = f
            .metadata()
            .map_err(|e| format!("Failed reading partial file metadata: {e}"))?;
        if !meta.is_file() {
            return Err(format!("Refusing non-regular partial file for {label}."));
        }
        let actual_len = meta.len();
        if actual_len != resume_offset {
            return Err(format!(
                "Partial download offset mismatch for {label} ({actual_len} != {resume_offset}); retry download."
            ));
        }
        f.seek(SeekFrom::End(0))
            .map_err(|e| format!("Failed seeking partial file: {e}"))?;
        f
    } else {
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let f = opts
            .open(part)
            .map_err(|e| format!("Failed creating partial file: {e}"))?;
        let meta = f
            .metadata()
            .map_err(|e| format!("Failed inspecting partial file: {e}"))?;
        if !meta.is_file() {
            return Err(format!("Refusing non-regular partial file for {label}."));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f
    };

    let mut downloaded = resume_offset;
    let started = Instant::now();
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut emitted_any = false;
    let mut stream = resp.bytes_stream();
    let mut cancel_tick = tokio::time::interval(Duration::from_millis(200));
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            let _ = file.flush();
            return Err(format!("Download cancelled for {label}."));
        }
        let next_chunk = tokio::select! {
            biased;
            chunk = stream.next() => chunk,
            _ = cancel_tick.tick() => {
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                    let _ = file.flush();
                    return Err(format!("Download cancelled for {label}."));
                }
                continue;
            }
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        let bytes = chunk.map_err(|e| format!("Download stream error for {label}: {e}"))?;
        file.write_all(&bytes)
            .map_err(|e| format!("Disk write error for {label}: {e}"))?;
        downloaded = downloaded.saturating_add(bytes.len() as u64);

        if !emitted_any || last_emit.elapsed() >= Duration::from_millis(200) {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let session_bytes = downloaded.saturating_sub(resume_offset);
            let speed = session_bytes as f64 / elapsed;
            let pct_text = expected_total
                .filter(|&t| t > 0)
                .map(|t| format!("{:.1}%", (downloaded as f64 / t as f64) * 100.0))
                .unwrap_or_else(|| format_byte_size(downloaded));
            on_progress(PullProgress {
                phase: phase.into(),
                message: format!(
                    "Pulling {label} · {pct_text} ({:.1} MB/s)",
                    speed / 1_048_576.0
                ),
                downloaded_bytes: downloaded,
                total_bytes: expected_total,
                speed_bytes_per_sec: speed,
            });
            last_emit = Instant::now();
            emitted_any = true;
        }
    }

    file.flush().map_err(|e| format!("Flush error: {e}"))?;
    drop(file);

    if downloaded == 0 {
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(etag_path);
        return Err(format!("Download for {label} produced an empty file."));
    }
    if let Some(expected) = expected_total {
        if downloaded != expected {
            if downloaded > expected {
                let _ = fs::remove_file(part);
                let _ = fs::remove_file(etag_path);
            }
            return Err(format!(
                "Incomplete download for {label}: received {} of {} bytes. Retry to resume.",
                downloaded, expected
            ));
        }
    }

    rename_replace(part, dest).map_err(|e| format!("Failed finalizing {}: {e}", dest.display()))?;
    let _ = fs::remove_file(etag_path);
    on_progress(PullProgress {
        phase: phase.into(),
        message: format!("Downloaded {label} ({}).", format_byte_size(downloaded)),
        downloaded_bytes: downloaded,
        total_bytes: expected_total.or(Some(downloaded)),
        speed_bytes_per_sec: 0.0,
    });
    Ok(())
}

struct CrossProcessLock {
    file: File,
}

impl Drop for CrossProcessLock {
    fn drop(&mut self) {
        crate::platform::unlock_file(&self.file);
    }
}

impl CrossProcessLock {
    fn open_lock_file() -> Result<Option<(PathBuf, File)>, String> {
        let Some(dir) = super::state_dir() else {
            return Ok(None);
        };
        ensure_private_state_dir(&dir)?;
        let lock_path = dir.join("server.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts
            .open(&lock_path)
            .map_err(|e| format!("Failed opening local-llm lock file: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed inspecting local-llm lock file: {e}"))?;
        if !meta.is_file() {
            return Err(format!(
                "Refusing non-regular local-llm lock file {}.",
                lock_path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        Ok(Some((lock_path, file)))
    }

    async fn acquire(cancel: Option<&Arc<AtomicBool>>) -> Result<Option<Self>, String> {
        let Some((lock_path, file)) = Self::open_lock_file()? else {
            return Ok(None);
        };
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("Cancelled waiting for local LLM runtime lock.".into());
            }
            match crate::platform::try_lock_exclusive(&file) {
                Ok(true) => return Ok(Some(Self { file })),
                Ok(false) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(err) => {
                    return Err(format!("Failed locking {}: {err}", lock_path.display()));
                }
            }
        }
    }

    fn acquire_blocking(timeout: Option<Duration>) -> Result<Option<Self>, String> {
        let Some((lock_path, file)) = Self::open_lock_file()? else {
            return Ok(None);
        };
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            match crate::platform::try_lock_exclusive(&file) {
                Ok(true) => return Ok(Some(Self { file })),
                Ok(false) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Err(format!(
                            "Timed out waiting for local LLM runtime lock ({}).",
                            lock_path.display()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    return Err(format!("Failed locking {}: {err}", lock_path.display()));
                }
            }
        }
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("ChildGuard accessed after disarm")
    }

    fn disarm(mut self) -> Child {
        self.child
            .take()
            .expect("ChildGuard disarmed twice")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_and_reap_child(&mut child);
            remove_server_state();
            remove_server_key();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GpuLayersArg {
    Zero,
    All,
    AutoFit,
}

#[derive(Clone, Debug)]
struct LaunchConfig {
    gpu_layers_arg: GpuLayersArg,
    recorded_gpu_layers: i32,
    threads: usize,
    threads_batch: usize,
    ctx_size: u32,
    parallel_slots: u32,
    kv_unified_per_slot: Option<u32>,
    cache_type_k: &'static str,
    cache_type_v: &'static str,
    flash_attn: &'static str,
    batch_size: u32,
    ubatch_size: u32,
    cache_ram_mib: u32,
    use_numa_distribute: bool,
    enable_speculative: bool,
    accel_label: String,
}

#[derive(Clone, Debug)]
struct LaunchAttempt {
    label: String,
    /// Optional progress message template where `{err}` is substituted with the prior attempt error.
    retry_reason: Option<String>,
    config: LaunchConfig,
}

fn estimate_f16_kv_bytes_per_token(spec: &LocalModelSpec) -> f64 {
    super::hardware::estimate_spec_kv_bytes_per_token_f16(spec)
}

fn compute_kv_gb(f16_bytes_per_tok: f64, ctx_tokens: u32, is_q8: bool) -> f64 {
    let scale = if is_q8 { 34.0 / 64.0 } else { 1.0 };
    (f16_bytes_per_tok * scale * ctx_tokens as f64) / 1_073_741_824.0
}

fn round_down_256(mib: f64) -> u32 {
    ((mib / 256.0).floor().max(0.0) as u32) * 256
}

fn effective_available_ram_gb(hw: &LocalHardwareProfile) -> f64 {
    if hw.ram_available_gb > 0.5 {
        hw.ram_available_gb
    } else {
        hw.ram_total_gb * 0.75
    }
}

fn compute_cache_ram_mib(
    hw: &LocalHardwareProfile,
    est: &ModelHardwareEstimate,
    full_gpu_offload: bool,
) -> u32 {
    let avail_ram = effective_available_ram_gb(hw);
    let is_unified_memory = !hw.gpus.is_empty() && hw.gpus.iter().all(|g| g.unified_memory);
    if full_gpu_offload && !is_unified_memory {
        // Scale host-RAM prompt cache to ~40% of available RAM (up to 24 GiB) so multi-persona
        // Decision + Appraisal KV prefixes stay hot across turns, while always keeping >= 2.0 GiB
        // free for OS + Persona Studio on low-RAM hosts.
        let budget_gb = (avail_ram * 0.40).min((avail_ram - 2.0).max(0.0));
        let raw = (budget_gb * 1024.0).clamp(0.0, 24_576.0);
        let rounded = round_down_256(raw);
        if rounded < 512 {
            0
        } else {
            rounded.min(24_576)
        }
    } else {
        if hw.ram_total_gb <= 12.0 {
            return 0;
        }
        let headroom_gb = (avail_ram - est.required_memory_gb - 2.5).max(0.0);
        let raw = (headroom_gb * 0.45) * 1024.0;
        let clamped = raw.clamp(0.0, 12_288.0);
        let rounded = round_down_256(clamped);
        if rounded < 512 {
            0
        } else {
            rounded.min(12_288)
        }
    }
}

fn has_multi_numa_nodes() -> bool {
    cfg!(target_os = "linux") && Path::new("/sys/devices/system/node/node1").exists()
}

fn total_model_weights_gb(spec: &LocalModelSpec, model_path: &Path) -> f64 {
    let mut total_bytes: u64 = fs::metadata(model_path).map(|m| m.len()).unwrap_or(0);
    if !spec.hf_extra_files.is_empty() {
        if let Some(dir) = model_path.parent() {
            for extra in &spec.hf_extra_files {
                let p = dir.join(spec.local_filename_for(extra));
                if let Ok(m) = fs::metadata(&p) {
                    total_bytes = total_bytes.saturating_add(m.len());
                }
            }
        }
    }
    if total_bytes > 0 {
        total_bytes as f64 / 1_073_741_824.0
    } else {
        spec.size_gb()
    }
}

fn detect_runtime_accelerator(
    hw: &LocalHardwareProfile,
    probed_devs: &[String],
) -> AcceleratorKind {
    let first_lower = probed_devs
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if first_lower.starts_with("cuda") {
        match &hw.accelerator {
            AcceleratorKind::Cuda { cuda_version } => AcceleratorKind::Cuda {
                cuda_version: cuda_version.clone(),
            },
            _ => AcceleratorKind::Cuda { cuda_version: None },
        }
    } else if first_lower.starts_with("rocm") || first_lower.starts_with("hip") {
        AcceleratorKind::Rocm
    } else if first_lower.starts_with("vulkan") {
        AcceleratorKind::Vulkan
    } else if first_lower.starts_with("metal") || first_lower.starts_with("mtl") {
        AcceleratorKind::Metal
    } else {
        hw.accelerator.clone()
    }
}

fn build_cpu_launch_config(
    spec: &LocalModelSpec,
    model_path: &Path,
    hw: &LocalHardwareProfile,
    est: &ModelHardwareEstimate,
) -> LaunchConfig {
    let weights_gb = total_model_weights_gb(spec, model_path);
    let model_max_ctx = spec.context_length.max(4096);
    let fit_ctx = est.recommended_ctx_size.clamp(4096, model_max_ctx);
    let f16_bpt = estimate_f16_kv_bytes_per_token(spec);
    let f16_kv_gb = compute_kv_gb(f16_bpt, fit_ctx, false);

    // Prefer f16 KV + flash-attn on CPU whenever RAM comfortably allows it:
    // avoids the 3.1x CPU prefill collapse from q8_0 KV dequantization kernels.
    let avail_ram = effective_available_ram_gb(hw);
    let use_f16_kv = (weights_gb + f16_kv_gb + 0.6) <= (avail_ram * 0.85);
    let (cache_type_k, cache_type_v) = if use_f16_kv {
        ("f16", "f16")
    } else {
        ("q8_0", "q8_0")
    };
    // Decode (`--threads`): physical/perf cores (leaving 2 cores headroom on >=8-core CPUs
    // so OS + Persona Studio UI never stall ggml barriers).
    // Prefill (`--threads-batch`): all available logical/perf threads for maximal GEMM ingestion.
    let threads = if hw.physical_cores >= 8 {
        (hw.physical_cores - 2).clamp(1, 30)
    } else {
        hw.physical_cores.clamp(1, 32)
    };
    let threads_batch = hw.recommended_cpu_batch_threads().max(threads);
    let ubatch_size = if hw.ram_total_gb <= 12.0 { 256 } else { 512 };
    let cache_ram_mib = compute_cache_ram_mib(hw, est, false);

    // On multi-core CPUs with ample RAM headroom, enable 2–4 unified-KV parallel slots
    // so multiple personas stream concurrently via llama-server continuous batching
    // instead of queuing strictly 1-at-a-time. Scale the total pool ceiling by
    // `model_max_ctx * slots` (not `model_max_ctx` alone) so 32K models never collapse to 1 slot.
    let max_cpu_slots: u32 = if hw.physical_cores >= 24 && avail_ram >= 48.0 && weights_gb <= 20.0 {
        4
    } else if hw.physical_cores >= 14 && avail_ram >= 20.0 && weights_gb <= 8.0 {
        3
    } else if hw.physical_cores >= 8 && avail_ram >= 12.0 {
        2
    } else {
        1
    };

    let (parallel_slots, ctx_size, kv_unified_per_slot) = if max_cpu_slots > 1
        && fit_ctx >= 32_768u32.min(model_max_ctx)
        && fit_ctx >= 16_384
    {
        let kv_budget_gb = (avail_ram * 0.82 - weights_gb - 1.5).max(0.0);
        let bytes_per_tok = f16_bpt * if use_f16_kv { 1.0 } else { 34.0 / 64.0 };
        let max_ram_kv_tokens =
            ((kv_budget_gb * 1_073_741_824.0) / bytes_per_tok.max(1024.0)) as u64;
        let max_ram_pool_ctx = ((max_ram_kv_tokens / 4096) * 4096).min(u32::MAX as u64) as u32;
        let pool_cap: u32 = if max_cpu_slots >= 4 { 131_072 } else { 98_304 };
        let min_per_slot = 24_576u32.min(model_max_ctx);
        let target_per_slot = fit_ctx
            .max(32_768u32.min(model_max_ctx))
            .min(49_152u32.min(model_max_ctx));

        let mut chosen = None;
        for slots in (2..=max_cpu_slots).rev() {
            let max_model_pool = model_max_ctx.saturating_mul(slots);
            let slot_pool_cap = pool_cap.min(max_model_pool);
            let min_pool = min_per_slot.saturating_mul(slots);
            let desired_pool = target_per_slot.saturating_mul(slots).min(slot_pool_cap);
            let pool_ctx = max_ram_pool_ctx.min(desired_pool);
            let pool_kv_gb = compute_kv_gb(f16_bpt, pool_ctx, !use_f16_kv);
            if pool_ctx >= min_pool
                && min_pool >= 16_384
                && (weights_gb + pool_kv_gb + 1.5) <= (avail_ram * 0.82)
            {
                let unified_cap = fit_ctx
                    .max(pool_ctx / slots)
                    .min(model_max_ctx)
                    .min(pool_ctx / slots.clamp(1, 3))
                    .max(pool_ctx / slots);
                chosen = Some((slots, pool_ctx, Some(unified_cap)));
                break;
            }
        }
        chosen.unwrap_or((1, fit_ctx, None))
    } else {
        (1, fit_ctx, None)
    };

    LaunchConfig {
        gpu_layers_arg: GpuLayersArg::Zero,
        recorded_gpu_layers: 0,
        threads,
        threads_batch,
        ctx_size,
        parallel_slots,
        kv_unified_per_slot,
        cache_type_k,
        cache_type_v,
        flash_attn: "on",
        batch_size: 2048,
        ubatch_size,
        cache_ram_mib,
        use_numa_distribute: has_multi_numa_nodes(),
        enable_speculative: false,
        accel_label: format!("CPU ({threads} threads, {cache_type_k} KV)"),
    }
}

fn build_gpu_optimal_launch_config(
    spec: &LocalModelSpec,
    model_path: &Path,
    hw: &LocalHardwareProfile,
    est: &ModelHardwareEstimate,
    active_accel: &AcceleratorKind,
    use_f16_retry: bool,
) -> LaunchConfig {
    let weights_gb = total_model_weights_gb(spec, model_path);
    let f16_bpt = estimate_f16_kv_bytes_per_token(spec);
    let is_q8 = !use_f16_retry;
    let bytes_per_tok = f16_bpt * if is_q8 { 34.0 / 64.0 } else { 1.0 };

    let is_unified = !hw.gpus.is_empty() && hw.gpus.iter().all(|g| g.unified_memory);
    let usable_vram = if is_unified {
        hw.total_vram_gb * 0.95
    } else {
        hw.total_vram_gb * 0.90
    };
    let base_vram = (weights_gb * 1.08) + 0.45;
    let avail_kv_vram = (usable_vram - base_vram).max(0.0);
    let max_kv_tokens = ((avail_kv_vram * 1_073_741_824.0) / bytes_per_tok.max(1024.0)) as u64;
    let max_pool_ctx = ((max_kv_tokens / 4096) * 4096).min(u32::MAX as u64) as u32;

    let model_max_ctx = spec.context_length.max(4096);
    let per_slot_ctx = est.recommended_ctx_size.clamp(4096, model_max_ctx);

    // Dynamic KV-headroom-driven slot scaling across all local GPU & Apple Silicon tiers
    // (8 GB -> 2–3 slots, 12 GB / 16–18 GB Mac -> up to 4, 16 GB / 24 GB Mac -> 4,
    // 24 GB / 32–36 GB Mac -> 6, 32 GB RTX 5090 / 48 GB Mac -> 8, 48–96+ GB / 64–128 GB Mac -> 8–10)
    // with unified KV pool caps raised up to 131K–327K tokens so multi-slot personas get
    // generous 32K–64K per-slot windows without starving or OOMing.
    let (max_parallel_slots, pool_cap) = hw.gpu_slot_tier_limits();

    let (parallel_slots, ctx_size, kv_unified_per_slot) = if max_parallel_slots > 1 {
        let min_parallel_per_slot = 24_576u32.min(model_max_ctx);
        let target_per_slot = per_slot_ctx
            .max(32_768u32.min(model_max_ctx))
            .min(65_536u32.min(model_max_ctx));

        let mut chosen = None;
        for slots in (2..=max_parallel_slots).rev() {
            let max_model_pool = model_max_ctx.saturating_mul(slots);
            let effective_max_pool = max_pool_ctx.min(pool_cap).min(max_model_pool);
            let min_pool = min_parallel_per_slot.saturating_mul(slots);
            if effective_max_pool >= min_pool && min_pool >= 16_384 {
                let desired_pool = target_per_slot
                    .saturating_mul(slots)
                    .min(pool_cap)
                    .min(max_model_pool);
                let pool = effective_max_pool.min(desired_pool);
                if pool >= min_pool {
                    let unified_cap = per_slot_ctx
                        .max(pool / slots)
                        .min(model_max_ctx)
                        .min(pool / slots.clamp(1, 3))
                        .max(pool / slots);
                    chosen = Some((slots, pool, Some(unified_cap)));
                    break;
                }
            }
        }
        chosen.unwrap_or_else(|| {
            let single_ctx = per_slot_ctx.min(max_pool_ctx.max(4096));
            (1, single_ctx, None)
        })
    } else {
        let single_ctx = per_slot_ctx.min(max_pool_ctx.max(4096));
        (1, single_ctx, None)
    };

    let threads = hw.physical_cores.clamp(1, 8);
    let threads_batch = hw.recommended_cpu_batch_threads().clamp(threads, 16);
    let (batch_size, ubatch_size) = if hw.ram_total_gb <= 12.0 {
        (2048, 256)
    } else if hw.total_vram_gb >= 30.0 {
        (4096, 1024)
    } else if hw.total_vram_gb >= 21.5 {
        (2048, 1024)
    } else {
        (2048, 512)
    };
    let cache_ram_mib = compute_cache_ram_mib(hw, est, true);
    let (cache_type_k, cache_type_v, flash_attn) = if use_f16_retry {
        ("f16", "f16", "auto")
    } else {
        ("q8_0", "q8_0", "on")
    };

    let recorded_gpu_layers = if spec.num_layers > 0 {
        i32::from(spec.num_layers)
    } else {
        99
    };

    LaunchConfig {
        gpu_layers_arg: GpuLayersArg::All,
        recorded_gpu_layers,
        threads,
        threads_batch,
        ctx_size,
        parallel_slots,
        kv_unified_per_slot,
        cache_type_k,
        cache_type_v,
        flash_attn,
        batch_size,
        ubatch_size,
        cache_ram_mib,
        use_numa_distribute: false,
        enable_speculative: false,
        accel_label: active_accel.label(),
    }
}

fn build_gpu_partial_launch_config(
    spec: &LocalModelSpec,
    model_path: &Path,
    hw: &LocalHardwareProfile,
    est: &ModelHardwareEstimate,
    active_accel: &AcceleratorKind,
) -> LaunchConfig {
    // Decode (`--threads`): physical/perf cores (leaving 2 cores headroom on >=8-core CPUs).
    // Prefill (`--threads-batch`): all available logical/perf threads for fast prompt ingestion.
    let threads = if hw.physical_cores >= 8 {
        (hw.physical_cores - 2).clamp(1, 30)
    } else {
        hw.physical_cores.clamp(1, 32)
    };
    let threads_batch = hw.recommended_cpu_batch_threads().max(threads);

    let weights_gb = total_model_weights_gb(spec, model_path);
    let f16_bpt = estimate_f16_kv_bytes_per_token(spec);
    let q8_bpt = f16_bpt * (34.0 / 64.0);
    let avail_ram = effective_available_ram_gb(hw);
    let usable_vram = hw.total_vram_gb * 0.90;
    let usable_ram = (hw.ram_total_gb * 0.82).min(avail_ram * 0.88);
    let base_mem_gb = (weights_gb * 1.08) + 1.0;
    let avail_kv_gb = (usable_vram + usable_ram - base_mem_gb).max(0.0);
    let max_kv_tokens = ((avail_kv_gb * 1_073_741_824.0) / q8_bpt.max(1024.0)) as u64;
    let max_pool_ctx = ((max_kv_tokens / 4096) * 4096).min(u32::MAX as u64) as u32;

    let model_max_ctx = spec.context_length.max(4096);
    let per_slot_ctx = est.recommended_ctx_size.clamp(4096, model_max_ctx);
    let ubatch_size = if hw.ram_total_gb <= 12.0 { 256 } else { 512 };
    let cache_ram_mib = compute_cache_ram_mib(hw, est, false);
    let total_layers = if spec.num_layers > 0 {
        f64::from(spec.num_layers)
    } else {
        40.0
    };
    let est_layers = ((f64::from(est.gpu_offload_pct) / 100.0) * total_layers)
        .round()
        .max(1.0) as i32;

    // Enable q8_0 KV cache on hybrid GPU+CPU offload and scale the 2-slot unified KV pool
    // cleanly from combined VRAM + effective available RAM headroom so partial offload
    // neither OOMs nor collapses to a single tiny slot.
    let (hybrid_parallel_slots, ctx_size, hybrid_unified_cap) = if hw.physical_cores >= 6
        && avail_ram >= 12.0
        && per_slot_ctx >= 24_576u32.min(model_max_ctx)
    {
        let max_model_pool = model_max_ctx.saturating_mul(2);
        let pool_cap = 131_072u32.min(max_model_pool);
        let effective_max_pool = max_pool_ctx.min(pool_cap);
        let min_per_slot = 24_576u32.min(model_max_ctx);
        let min_pool = min_per_slot.saturating_mul(2);
        let target_per_slot = per_slot_ctx
            .max(32_768u32.min(model_max_ctx))
            .min(49_152u32.min(model_max_ctx));
        let desired_pool = target_per_slot.saturating_mul(2).min(pool_cap);
        if effective_max_pool >= min_pool && min_pool >= 16_384 {
            let pool = effective_max_pool.min(desired_pool);
            let unified_cap = (pool / 2).min(model_max_ctx).max(min_per_slot.min(pool));
            (2, pool, Some(unified_cap))
        } else {
            let single_ctx = per_slot_ctx.min(max_pool_ctx.max(8192)).min(model_max_ctx);
            (1, single_ctx, None)
        }
    } else {
        let single_ctx = per_slot_ctx.min(max_pool_ctx.max(8192)).min(model_max_ctx);
        (1, single_ctx, None)
    };

    LaunchConfig {
        gpu_layers_arg: GpuLayersArg::AutoFit,
        recorded_gpu_layers: est_layers,
        threads,
        threads_batch,
        ctx_size,
        parallel_slots: hybrid_parallel_slots,
        kv_unified_per_slot: hybrid_unified_cap,
        cache_type_k: "q8_0",
        cache_type_v: "q8_0",
        flash_attn: "on",
        batch_size: 2048,
        ubatch_size,
        cache_ram_mib,
        use_numa_distribute: false,
        enable_speculative: false,
        accel_label: format!("Hybrid {} + CPU", active_accel.short_tag()),
    }
}

fn build_launch_attempt_ladder(
    spec: &LocalModelSpec,
    model_path: &Path,
    hw: &LocalHardwareProfile,
    est: &ModelHardwareEstimate,
    runtime_has_gpu: bool,
    active_accel: &AcceleratorKind,
    speculative_supported: bool,
) -> Vec<LaunchAttempt> {
    let mut primary = if runtime_has_gpu {
        match est.fit {
            ExecutionFit::GpuOptimal => build_gpu_optimal_launch_config(
                spec,
                model_path,
                hw,
                est,
                active_accel,
                false,
            ),
            ExecutionFit::GpuPartial => {
                build_gpu_partial_launch_config(spec, model_path, hw, est, active_accel)
            }
            ExecutionFit::CpuOptimal | ExecutionFit::CpuTight | ExecutionFit::TooLarge => {
                build_cpu_launch_config(spec, model_path, hw, est)
            }
        }
    } else {
        build_cpu_launch_config(spec, model_path, hw, est)
    };
    primary.enable_speculative = speculative_supported;

    let mut attempts = vec![LaunchAttempt {
        label: "primary".into(),
        retry_reason: None,
        config: primary.clone(),
    }];

    // Clean fallback without speculative flags so unsupported architectures or custom
    // binaries can never break startup or trigger unnecessary KV/slot/CPU degradation.
    if primary.enable_speculative {
        let mut no_spec = primary.clone();
        no_spec.enable_speculative = false;
        attempts.push(LaunchAttempt {
            label: "primary without speculative decoding".into(),
            retry_reason: Some(format!(
                "{} startup with speculative decoding failed ({{err}}); retrying without speculative flags…",
                if primary.recorded_gpu_layers > 0 {
                    active_accel.short_tag()
                } else {
                    "CPU"
                }
            )),
            config: no_spec,
        });
    }

    let primary_is_gpu = primary.recorded_gpu_layers > 0;
    if !primary_is_gpu {
        // Multi-slot CPU OOM/startup fallback: step down cleanly to 1 CPU slot before failing.
        if primary.parallel_slots > 1 {
            let stepped_ctx = primary
                .kv_unified_per_slot
                .unwrap_or(primary.ctx_size / primary.parallel_slots.max(1))
                .clamp(8192, 32_768)
                .min(spec.context_length.max(4096));
            let mut cpu_1slot = primary.clone();
            cpu_1slot.parallel_slots = 1;
            cpu_1slot.ctx_size = stepped_ctx;
            cpu_1slot.kv_unified_per_slot = None;
            cpu_1slot.ubatch_size = primary.ubatch_size.min(256);
            cpu_1slot.enable_speculative = false;
            attempts.push(LaunchAttempt {
                label: format!("CPU 1-slot ({}K ctx)", cpu_1slot.ctx_size / 1024),
                retry_reason: Some(format!(
                    "CPU {}-slot startup failed ({{err}}); retrying CPU with 1 slot ({}K ctx)…",
                    primary.parallel_slots,
                    cpu_1slot.ctx_size / 1024
                )),
                config: cpu_1slot,
            });
        }
        return attempts;
    }

    // Smart q4_0 KV cache fallback on tight local GPUs: when a GPU model with
    // parallel_slots >= 2 or large context (>= 16K) fails/OOMs with q8_0 KV,
    // retry 100% GPU layers with q4_0 KV + flash-attn on (preserving full per-slot
    // context / up to 2 parallel slots) BEFORE dropping to 1 slot with shrunk context
    // or hybrid/CPU spill.
    if matches!(est.fit, ExecutionFit::GpuOptimal)
        && primary.cache_type_k == "q8_0"
        && (primary.parallel_slots >= 2 || primary.ctx_size >= 16_384)
    {
        let mut q4_cfg = primary.clone();
        q4_cfg.cache_type_k = "q4_0";
        q4_cfg.cache_type_v = "q4_0";
        q4_cfg.flash_attn = "on";
        q4_cfg.enable_speculative = false;
        q4_cfg.batch_size = primary.batch_size.min(2048);
        q4_cfg.ubatch_size = primary.ubatch_size.min(512);
        q4_cfg.accel_label = format!("{} (q4_0 KV)", active_accel.label());

        if primary.parallel_slots > 2 {
            let per_slot = primary
                .kv_unified_per_slot
                .unwrap_or(primary.ctx_size / primary.parallel_slots.max(1))
                .max(primary.ctx_size / primary.parallel_slots.max(1));
            let target_slots = 2u32;
            let q4_pool = per_slot
                .saturating_mul(target_slots)
                .min(primary.ctx_size)
                .max(8192);
            q4_cfg.parallel_slots = target_slots;
            q4_cfg.ctx_size = q4_pool;
            q4_cfg.kv_unified_per_slot = Some(per_slot.min(q4_pool / target_slots));
        }

        let slots_label = if q4_cfg.parallel_slots > 1 {
            format!("{} slots, ", q4_cfg.parallel_slots)
        } else {
            String::new()
        };
        attempts.push(LaunchAttempt {
            label: format!(
                "GPU q4_0 KV ({}{}K ctx)",
                slots_label,
                q4_cfg.ctx_size / 1024
            ),
            retry_reason: Some(format!(
                "{} q8_0 KV startup failed ({{err}}); retrying 100% GPU with q4_0 KV cache ({}{}K ctx)…",
                active_accel.short_tag(),
                slots_label,
                q4_cfg.ctx_size / 1024
            )),
            config: q4_cfg,
        });
    }

    if matches!(est.fit, ExecutionFit::GpuPartial) {
        let hybrid_per_slot_ctx = primary
            .kv_unified_per_slot
            .unwrap_or(primary.ctx_size / primary.parallel_slots.max(1))
            .clamp(8192, 49_152)
            .min(spec.context_length.max(4096));
        if primary.parallel_slots > 1 {
            let mut hybrid_1slot = primary.clone();
            hybrid_1slot.parallel_slots = 1;
            hybrid_1slot.ctx_size = hybrid_per_slot_ctx;
            hybrid_1slot.kv_unified_per_slot = None;
            hybrid_1slot.enable_speculative = false;
            attempts.push(LaunchAttempt {
                label: format!("Hybrid 1-slot ({}K ctx)", hybrid_1slot.ctx_size / 1024),
                retry_reason: Some(format!(
                    "Hybrid {}-slot startup failed ({{err}}); retrying hybrid GPU+CPU with 1 slot ({}K ctx)…",
                    primary.parallel_slots,
                    hybrid_1slot.ctx_size / 1024
                )),
                config: hybrid_1slot,
            });
        }
        if primary.cache_type_k == "q8_0" {
            let mut hybrid_f16 = primary.clone();
            hybrid_f16.parallel_slots = 1;
            hybrid_f16.ctx_size = hybrid_per_slot_ctx.min(32_768);
            hybrid_f16.kv_unified_per_slot = None;
            hybrid_f16.cache_type_k = "f16";
            hybrid_f16.cache_type_v = "f16";
            hybrid_f16.flash_attn = "auto";
            hybrid_f16.ubatch_size = primary.ubatch_size.min(256);
            hybrid_f16.enable_speculative = false;
            attempts.push(LaunchAttempt {
                label: format!("Hybrid 1-slot f16 KV ({}K ctx)", hybrid_f16.ctx_size / 1024),
                retry_reason: Some(format!(
                    "Hybrid q8_0 KV startup failed ({{err}}); retrying hybrid GPU+CPU with f16 KV ({}K ctx)…",
                    hybrid_f16.ctx_size / 1024
                )),
                config: hybrid_f16,
            });
        }
    }

    // If a multi-slot GPU launch still fails (e.g. desktop VRAM contention on a local GPU),
    // step down to 1 GPU slot with q8_0 KV + smaller ubatch before dropping to f16 or CPU.
    if matches!(est.fit, ExecutionFit::GpuOptimal) && primary.parallel_slots > 1 {
        let stepped_ctx = (primary.ctx_size / primary.parallel_slots.max(1))
            .clamp(8192, 32_768)
            .min(spec.context_length.max(4096));
        let mut stepped_cfg = primary.clone();
        stepped_cfg.parallel_slots = 1;
        stepped_cfg.ctx_size = stepped_ctx;
        stepped_cfg.kv_unified_per_slot = None;
        stepped_cfg.batch_size = primary.batch_size.min(2048);
        stepped_cfg.ubatch_size = primary.ubatch_size.min(256);
        stepped_cfg.enable_speculative = false;
        attempts.push(LaunchAttempt {
            label: format!("GPU 1-slot ({}K ctx)", stepped_ctx / 1024),
            retry_reason: Some(format!(
                "{} {}-slot startup failed ({{err}}); retrying GPU with 1 slot ({}K ctx)…",
                active_accel.short_tag(),
                primary.parallel_slots,
                stepped_ctx / 1024
            )),
            config: stepped_cfg,
        });
    } else if matches!(est.fit, ExecutionFit::GpuOptimal) && primary.ctx_size > 16_384 {
        let stepped_ctx = (primary.ctx_size / 2)
            .clamp(8192, 32_768)
            .min(spec.context_length.max(4096));
        if stepped_ctx < primary.ctx_size {
            let mut stepped_cfg = primary.clone();
            stepped_cfg.parallel_slots = 1;
            stepped_cfg.ctx_size = stepped_ctx;
            stepped_cfg.kv_unified_per_slot = None;
            stepped_cfg.cache_type_k = "q4_0";
            stepped_cfg.cache_type_v = "q4_0";
            stepped_cfg.flash_attn = "on";
            stepped_cfg.batch_size = primary.batch_size.min(2048);
            stepped_cfg.ubatch_size = primary.ubatch_size.min(256);
            stepped_cfg.enable_speculative = false;
            stepped_cfg.accel_label = format!("{} (q4_0 KV)", active_accel.label());
            attempts.push(LaunchAttempt {
                label: format!("GPU 1-slot q4_0 ({}K ctx)", stepped_ctx / 1024),
                retry_reason: Some(format!(
                    "{} full-context startup failed ({{err}}); retrying 100% GPU with {}K ctx + q4_0 KV…",
                    active_accel.short_tag(),
                    stepped_ctx / 1024
                )),
                config: stepped_cfg,
            });
        }
    }

    // On Vulkan / ROCm full-GPU launches (determined from actual probed backend), retry once
    // with conservative f16 KV + flash-attn auto before falling all the way back to CPU.
    if matches!(est.fit, ExecutionFit::GpuOptimal)
        && matches!(active_accel, AcceleratorKind::Vulkan | AcceleratorKind::Rocm)
    {
        let mut retry_cfg = build_gpu_optimal_launch_config(
            spec,
            model_path,
            hw,
            est,
            active_accel,
            true,
        );
        retry_cfg.enable_speculative = false;
        attempts.push(LaunchAttempt {
            label: "GPU f16 KV + flash-attn auto".into(),
            retry_reason: Some(format!(
                "{} startup failed ({{err}}); retrying GPU with f16 KV + --flash-attn auto…",
                active_accel.short_tag()
            )),
            config: retry_cfg,
        });
    }

    // Resilient CPU fallback (never uses speculative flags so startup stays rock-solid).
    let mut cpu_cfg = build_cpu_launch_config(spec, model_path, hw, est);
    cpu_cfg.enable_speculative = false;
    let cpu_multi_slots = cpu_cfg.parallel_slots;
    let cpu_1slot_fallback = if cpu_multi_slots > 1 {
        let mut single = cpu_cfg.clone();
        single.parallel_slots = 1;
        single.ctx_size = cpu_cfg
            .kv_unified_per_slot
            .unwrap_or(cpu_cfg.ctx_size / cpu_multi_slots.max(1))
            .clamp(8192, 32_768)
            .min(spec.context_length.max(4096));
        single.kv_unified_per_slot = None;
        single.ubatch_size = cpu_cfg.ubatch_size.min(256);
        Some(single)
    } else {
        None
    };
    attempts.push(LaunchAttempt {
        label: "CPU fallback".into(),
        retry_reason: Some("GPU startup failed ({err}); falling back to CPU mode…".into()),
        config: cpu_cfg,
    });
    if let Some(cpu_1slot) = cpu_1slot_fallback {
        attempts.push(LaunchAttempt {
            label: format!("CPU 1-slot fallback ({}K ctx)", cpu_1slot.ctx_size / 1024),
            retry_reason: Some(format!(
                "CPU {cpu_multi_slots}-slot fallback failed ({{err}}); retrying CPU with 1 slot ({}K ctx)…",
                cpu_1slot.ctx_size / 1024
            )),
            config: cpu_1slot,
        });
    }

    attempts
}

/// Automatically install `llama-server` if needed, pull the GGUF model from Hugging Face if needed,
/// and launch (or reuse) an authenticated `llama-server` on `127.0.0.1:<port>` tuned for the
/// detected GPU or CPU.
pub async fn ensure_model_running(
    spec: &LocalModelSpec,
    hw: &LocalHardwareProfile,
    port: u16,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<ManagedServerState, String> {
    let _in_proc_guard = RUNTIME_OP_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let _cross_proc_guard = CrossProcessLock::acquire(cancel.as_ref()).await?;

    let endpoint_base = default_endpoint_base(port);
    let current = probe_server(&endpoint_base).await;
    if current.healthy
        && current.managed
        && current.active_model.as_deref() == Some(spec.model_id.as_str())
        && current.state.as_ref().is_some_and(|s| s.auth_enabled)
    {
        if let Some(state) = current.state {
            on_progress(PullProgress {
                phase: "ready".into(),
                message: format!(
                    "Local LLM already running {} on port {port}.",
                    spec.display_name
                ),
                downloaded_bytes: 1,
                total_bytes: Some(1),
                speed_bytes_per_sec: 0.0,
            });
            return Ok(state);
        }
    }

    let (bin_path, lib_dir) = ensure_llama_server_locked(hw, on_progress, cancel.clone()).await?;
    let model_path = pull_model_locked(spec, on_progress, cancel.clone()).await?;

    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("Cancelled starting local LLM server.".into());
    }

    if current.managed || load_server_state().is_some() {
        on_progress(PullProgress {
            phase: "server_start".into(),
            message: "Stopping previous local LLM server instance…".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bytes_per_sec: 0.0,
        });
        let _ = tokio::task::spawn_blocking(stop_managed_server_locked).await;
    }

    // Fail fast on port conflicts before probing GPU/--help or running the GPU/CPU fallback ladder.
    wait_for_port_available(port, cancel.as_ref())
        .await
        .map_err(PortWaitError::into_message)?;

    let est = hw.estimate_spec(spec);

    let (runtime_has_gpu, probed_devs) = if hw.has_gpu() {
        let bp = bin_path.clone();
        let ld = lib_dir.clone();
        match tokio::task::spawn_blocking(move || probe_llama_gpu_devices_checked(&bp, ld.as_deref()))
            .await
            .ok()
            .flatten()
        {
            Some(devs) => (!devs.is_empty(), devs),
            None => (true, Vec::new()),
        }
    } else {
        (false, Vec::new())
    };
    let active_accel = detect_runtime_accelerator(hw, &probed_devs);

    // Fetch `--help` once off the async worker thread BEFORE building the launch ladder so
    // b13033/speculative options are verified cleanly across all attempts.
    let help_bin = bin_path.clone();
    let help_lib = lib_dir.clone();
    let help_text = tokio::task::spawn_blocking(move || {
        binary_help_text(&help_bin, help_lib.as_deref())
    })
    .await
    .unwrap_or_default();
    let speculative_supported = !speculative_ngram_args(&help_text).is_empty();

    let attempts = build_launch_attempt_ladder(
        spec,
        &model_path,
        hw,
        &est,
        runtime_has_gpu,
        &active_accel,
        speculative_supported,
    );

    let is_cancelled = || cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire));
    let mut last_err = String::from("No local LLM launch attempts were generated.");
    for (idx, attempt) in attempts.into_iter().enumerate() {
        if idx > 0 {
            if is_cancelled() {
                return Err(last_err);
            }
            if let Some(template) = &attempt.retry_reason {
                on_progress(PullProgress {
                    phase: "server_start".into(),
                    message: template.replace("{err}", &last_err),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed_bytes_per_sec: 0.0,
                });
            }
            let _ = tokio::task::spawn_blocking(stop_managed_server_locked).await;
            if let Err(port_err) = wait_for_port_available(port, cancel.as_ref()).await {
                return Err(port_err.into_message());
            }
        }

        match launch_llama_server(
            &bin_path,
            lib_dir.as_deref(),
            spec,
            &model_path,
            port,
            &attempt.config,
            &help_text,
            idx > 0,
            (idx > 0).then_some(attempt.label.as_str()),
            on_progress,
            cancel.clone(),
        )
        .await
        {
            Ok(state) => return Ok(state),
            Err(err) => {
                if is_cancelled() || is_port_conflict_error(&err) {
                    return Err(err);
                }
                last_err = err;
            }
        }
    }

    Err(last_err)
}

enum PortWaitError {
    Conflict(String),
    Cancelled(String),
}

impl PortWaitError {
    fn into_message(self) -> String {
        match self {
            Self::Conflict(msg) | Self::Cancelled(msg) => msg,
        }
    }
}

fn is_port_conflict_error(err: &str) -> bool {
    err.contains("is already in use by another process")
}

async fn wait_for_port_available(
    port: u16,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), PortWaitError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    for attempt in 0..MAX_PORT_WAIT_ATTEMPTS {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(PortWaitError::Cancelled(
                "Cancelled starting local LLM server.".into(),
            ));
        }
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                drop(listener);
                return Ok(());
            }
            Err(_) if attempt + 1 < MAX_PORT_WAIT_ATTEMPTS && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => {
                return Err(PortWaitError::Conflict(format!(
                    "Port 127.0.0.1:{port} is already in use by another process ({e}). Stop the conflicting process or choose a different Local LLM port."
                )));
            }
        }
    }
    Err(PortWaitError::Conflict(format!(
        "Port 127.0.0.1:{port} is already in use by another process. Stop the conflicting process or choose a different Local LLM port."
    )))
}

fn open_server_log(log_path: &Path, append_log: bool, banner: Option<&str>) -> Result<File, String> {
    if let Some(parent) = log_path.parent() {
        ensure_private_state_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if append_log {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(log_path)
        .map_err(|e| format!("Failed opening server log {}: {e}", log_path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed inspecting server log {}: {e}", log_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Refusing non-regular server log file {}.",
            log_path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    if let Some(line) = banner {
        let _ = writeln!(file, "\n=== {line} ===");
    }
    Ok(file)
}

fn is_valid_mmproj_gguf(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if !lower.contains("mmproj") || !lower.ends_with(".gguf") {
        return false;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() < 1024 {
        return false;
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"GGUF"
}

fn mmproj_preference_rank(name_lower: &str) -> u8 {
    if name_lower.contains("bf16") {
        0
    } else if name_lower.contains("f16") || name_lower.contains("fp16") {
        1
    } else if name_lower.contains("q8_0") {
        2
    } else if name_lower.contains("f32") || name_lower.contains("fp32") {
        3
    } else {
        4
    }
}

fn find_companion_mmproj(spec: &LocalModelSpec, model_path: &Path) -> Option<PathBuf> {
    let parent_dir = model_path.parent()?;
    for extra in &spec.hf_extra_files {
        let lower = extra.to_ascii_lowercase();
        if !lower.contains("mmproj") || !lower.ends_with(".gguf") {
            continue;
        }
        let local_cand = parent_dir.join(spec.local_filename_for(extra));
        if is_valid_mmproj_gguf(&local_cand) {
            return Some(local_cand);
        }
        if let Some(base) = Path::new(extra).file_name() {
            let direct_cand = parent_dir.join(base);
            if is_valid_mmproj_gguf(&direct_cand) {
                return Some(direct_cand);
            }
        }
    }

    let entries = fs::read_dir(parent_dir).ok()?;
    let model_name = model_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let model_name_lower = model_name.to_ascii_lowercase();
    let repo_prefix_lower: Option<String> = model_name
        .split_once("__")
        .map(|(prefix, _)| format!("{}__", prefix.to_ascii_lowercase()))
        .or_else(|| {
            let trimmed_repo = spec.hf_repo.trim();
            if trimmed_repo.is_empty() {
                None
            } else {
                let sanitized: String = trimmed_repo
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                Some(format!("{}__", sanitized.to_ascii_lowercase()))
            }
        });

    let in_shared_models_dir = super::models_dir().is_some_and(|md| md.as_path() == parent_dir);
    let model_no_ext = model_name_lower
        .strip_suffix(".gguf")
        .unwrap_or(&model_name_lower);
    let model_stem_prefix = model_no_ext
        .split_once("__")
        .map(|(_, rest)| rest)
        .unwrap_or(model_no_ext);
    let base_stem = model_stem_prefix
        .rsplit_once('-')
        .map(|(head, _)| head)
        .filter(|head| head.len() >= 6)
        .unwrap_or(model_stem_prefix);

    let mut repo_matches: Vec<(u8, String, PathBuf)> = Vec::new();
    let mut sibling_matches: Vec<(u8, String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let cand_path = entry.path();
        if cand_path.as_path() == model_path || !is_valid_mmproj_gguf(&cand_path) {
            continue;
        }
        let Some(fname) = cand_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let fname_lower = fname.to_ascii_lowercase();
        let rank = mmproj_preference_rank(&fname_lower);
        if let Some(ref prefix) = repo_prefix_lower {
            if fname_lower.starts_with(prefix) {
                repo_matches.push((rank, fname_lower, cand_path));
                continue;
            }
        }
        if !fname_lower.contains("__") {
            let shares_stem = base_stem.len() >= 6 && fname_lower.contains(base_stem);
            if !in_shared_models_dir || shares_stem {
                sibling_matches.push((rank, fname_lower, cand_path));
            }
        }
    }

    if !repo_matches.is_empty() {
        repo_matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        return repo_matches.into_iter().next().map(|(_, _, p)| p);
    }
    if !sibling_matches.is_empty() {
        sibling_matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        return sibling_matches.into_iter().next().map(|(_, _, p)| p);
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn launch_llama_server(
    bin_path: &Path,
    lib_dir: Option<&Path>,
    spec: &LocalModelSpec,
    model_path: &Path,
    port: u16,
    cfg: &LaunchConfig,
    help_text: &str,
    append_log: bool,
    fallback_label: Option<&str>,
    on_progress: &(dyn Fn(PullProgress) + Send + Sync),
    cancel: Option<Arc<AtomicBool>>,
) -> Result<ManagedServerState, String> {
    wait_for_port_available(port, cancel.as_ref())
        .await
        .map_err(PortWaitError::into_message)?;

    let log_path = server_log_path().ok_or("Could not resolve local-llm log path.")?;
    let banner = if append_log {
        Some(format!(
            "Fallback launch ({})",
            fallback_label.unwrap_or(&cfg.accel_label)
        ))
    } else {
        None
    };
    let log_file = open_server_log(&log_path, append_log, banner.as_deref())?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning log handle: {e}"))?;

    let api_key = generate_local_api_key()?;
    let key_path = save_server_key(&api_key)?;

    let slots_note = if cfg.parallel_slots > 1 {
        format!(", {} slots", cfg.parallel_slots)
    } else {
        String::new()
    };
    on_progress(PullProgress {
        phase: "server_start".into(),
        message: format!(
            "Starting {} on 127.0.0.1:{port} ({}, {}K ctx{slots_note})…",
            spec.display_name,
            cfg.accel_label,
            cfg.ctx_size / 1024
        ),
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bytes_per_sec: 0.0,
    });

    let supports_flag = |flag: &str| help_supports_flag(help_text, flag);

    let mut cmd = Command::new(bin_path);
    strip_secret_env_vars(&mut cmd);
    cmd.arg("--model")
        .arg(model_path)
        .arg("--alias")
        .arg(&spec.model_id)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--ctx-size")
        .arg(cfg.ctx_size.to_string())
        .arg("--parallel")
        .arg(cfg.parallel_slots.to_string())
        .arg("--threads")
        .arg(cfg.threads.to_string())
        .arg("--threads-batch")
        .arg(cfg.threads_batch.to_string())
        .arg("--batch-size")
        .arg(cfg.batch_size.to_string())
        .arg("--ubatch-size")
        .arg(cfg.ubatch_size.to_string())
        .arg("--cache-type-k")
        .arg(cfg.cache_type_k)
        .arg("--cache-type-v")
        .arg(cfg.cache_type_v)
        .arg("--flash-attn")
        .arg(cfg.flash_attn)
        .arg("--api-key-file")
        .arg(&key_path);

    if supports_flag("--mmproj") {
        if let Some(mmproj_path) = find_companion_mmproj(spec, model_path) {
            cmd.arg("--mmproj").arg(&mmproj_path);
        }
    }
    if supports_flag("--cont-batching") {
        cmd.arg("--cont-batching");
    }
    if supports_flag("--timeout") {
        cmd.arg("--timeout").arg("900");
    }
    if supports_flag("--metrics") {
        cmd.arg("--metrics");
    }
    if supports_flag("--slots") {
        cmd.arg("--slots");
    }
    if supports_flag("--cache-ram") {
        cmd.arg("--cache-ram").arg(cfg.cache_ram_mib.to_string());
    }
    if supports_flag("--cache-prompt") {
        cmd.arg("--cache-prompt");
    }
    if supports_flag("--cache-reuse") {
        cmd.arg("--cache-reuse").arg("256");
    }
    if supports_flag("--slot-prompt-similarity") {
        cmd.arg("--slot-prompt-similarity").arg("0.15");
    }
    if supports_flag("--checkpoint-min-step") {
        cmd.arg("--checkpoint-min-step").arg("128");
    }
    if supports_flag("--ctx-checkpoints") {
        cmd.arg("--ctx-checkpoints").arg("32");
    }
    if supports_flag("--jinja") {
        cmd.arg("--jinja");
    }
    if supports_flag("--no-webui") {
        cmd.arg("--no-webui");
    }
    if supports_flag("--reasoning-format") {
        cmd.arg("--reasoning-format").arg("auto");
    }
    if cfg.enable_speculative {
        let spec_args = speculative_ngram_args(help_text);
        if !spec_args.is_empty() {
            cmd.args(spec_args);
        }
    }

    if cfg.recorded_gpu_layers == 0 && supports_flag("--poll") {
        cmd.arg("--poll").arg("0");
    }
    match cfg.gpu_layers_arg {
        GpuLayersArg::Zero => {
            cmd.arg("--n-gpu-layers").arg("0");
            if supports_flag("--device") {
                cmd.arg("--device").arg("none");
            }
        }
        GpuLayersArg::All => {
            cmd.arg("--n-gpu-layers").arg("all");
        }
        GpuLayersArg::AutoFit => {
            if supports_flag("--fit") {
                cmd.arg("--n-gpu-layers")
                    .arg("auto")
                    .arg("--fit")
                    .arg("on");
            } else {
                cmd.arg("--n-gpu-layers")
                    .arg(cfg.recorded_gpu_layers.max(1).to_string());
            }
        }
    }

    let kv_unified_enabled = supports_flag("--kv-unified");
    if kv_unified_enabled {
        cmd.arg("--kv-unified");
        if let Some(per_slot) = cfg.kv_unified_per_slot {
            if supports_flag("--kv-unified-per-slot") {
                cmd.arg("--kv-unified-per-slot").arg(per_slot.to_string());
            }
        }
    }

    if cfg.use_numa_distribute && supports_flag("--numa") {
        cmd.arg("--numa").arg("distribute");
    }

    // Always enable `--cache-idle-slots` whenever host-RAM prompt caching is active so idle
    // slots keep warm Decision/Appraisal KV prefixes in RAM across turns instead of thrashing.
    if cfg.cache_ram_mib > 0 && supports_flag("--cache-idle-slots") {
        cmd.arg("--cache-idle-slots");
    } else if cfg.cache_ram_mib == 0 && supports_flag("--no-cache-idle-slots") {
        cmd.arg("--no-cache-idle-slots");
    }
    if supports_flag("--cors-origins") {
        cmd.arg("--cors-origins").arg("localhost");
    }

    // Cap runaway thinking traces on CPU for thinking-capable models so structured persona turns stay fast.
    let reasoning_budget = if spec.supports_thinking
        && cfg.recorded_gpu_layers == 0
        && supports_flag("--reasoning-budget")
    {
        const CPU_THINKING_REASONING_BUDGET: u32 = 512;
        cmd.arg("--reasoning-budget")
            .arg(CPU_THINKING_REASONING_BUDGET.to_string());
        Some(CPU_THINKING_REASONING_BUDGET)
    } else {
        None
    };

    if let Some(dir) = lib_dir {
        apply_library_path(&mut cmd, dir);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            remove_server_key();
            return Err(format!("Failed launching llama-server: {e}"));
        }
    };
    let pid = child.id();
    // RAII guard ensures any error, timeout, or async cancellation kills & reaps `child`
    // and cleans up state files until `status == "running"` is durably persisted.
    let mut child_guard = ChildGuard::new(child);

    let endpoint_base = default_endpoint_base(port);
    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let model_max_ctx = spec.context_length.max(4096);
    let per_slot_context_tokens = if cfg.ctx_size == 0 {
        None
    } else if cfg.parallel_slots <= 1 {
        Some(cfg.ctx_size.min(model_max_ctx) as usize)
    } else if kv_unified_enabled {
        let cap = cfg
            .kv_unified_per_slot
            .unwrap_or_else(|| (cfg.ctx_size / cfg.parallel_slots.clamp(1, 2)).max(1))
            .min(cfg.ctx_size)
            .min(model_max_ctx)
            .max(1);
        Some(cap as usize)
    } else {
        let divided = (cfg.ctx_size / cfg.parallel_slots.max(1))
            .min(model_max_ctx)
            .max(1);
        Some(divided as usize)
    };
    let mut state = ManagedServerState {
        pid,
        host: "127.0.0.1".into(),
        port,
        endpoint_base: endpoint_base.clone(),
        chat_completions_url: chat_completions_url_from_base(&endpoint_base),
        model_id: spec.model_id.clone(),
        hf_repo: spec.hf_repo.clone(),
        hf_file: spec.hf_file.clone(),
        model_path: model_path.to_path_buf(),
        accelerator: cfg.accel_label.clone(),
        gpu_layers: cfg.recorded_gpu_layers,
        threads: cfg.threads,
        ctx_size: cfg.ctx_size,
        parallel_slots: cfg.parallel_slots,
        per_slot_context_tokens,
        reasoning_budget,
        started_unix,
        log_path: log_path.clone(),
        auth_enabled: true,
        status: "starting".into(),
        owner_pid: Some(std::process::id()),
    };

    // Persist `server.json` immediately after spawn so crashes/restarts can always clean up the PID.
    save_server_state(&state)?;

    let health_url = format!("http://127.0.0.1:{port}/health");
    let models_url = format!("http://127.0.0.1:{port}/v1/models");
    let client = probe_http_client()
        .map_err(|e| format!("Failed initializing health check client: {e}"))?;

    // Wait up to 180 seconds for large models to finish loading weights into RAM/VRAM.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled starting local LLM server.".into());
        }
        if let Ok(Some(exit)) = child_guard.child_mut().try_wait() {
            let tail = read_log_tail(&log_path, 25);
            return Err(format!(
                "llama-server exited prematurely ({exit}). Log tail:\n{tail}"
            ));
        }
        if let Ok(resp) = client
            .get(&health_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            if resp.status().is_success() {
                break;
            }
        }
        if Instant::now() >= deadline {
            let tail = read_log_tail(&log_path, 25);
            return Err(format!(
                "Timed out waiting for llama-server to load {}. Log tail:\n{tail}",
                spec.display_name
            ));
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }

    // Verify our spawned child is STILL alive after /health returned 200.
    if let Ok(Some(exit)) = child_guard.child_mut().try_wait() {
        let tail = read_log_tail(&log_path, 25);
        return Err(format!(
            "llama-server exited during readiness check ({exit}); another process may have answered /health. Log tail:\n{tail}"
        ));
    }

    // Verify authenticated `/v1/models` with our generated Bearer key serves `spec.model_id`.
    let mut verified_model = false;
    let mut verify_err = String::new();
    for _ in 0..5 {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled starting local LLM server.".into());
        }
        if let Ok(Some(exit)) = child_guard.child_mut().try_wait() {
            let tail = read_log_tail(&log_path, 25);
            return Err(format!(
                "llama-server exited before /v1/models verification ({exit}). Log tail:\n{tail}"
            ));
        }
        match client
            .get(&models_url)
            .timeout(Duration::from_secs(2))
            .bearer_auth(&api_key)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(bytes) = super::read_bounded_response_bytes(
                    resp,
                    MAX_PROBE_RESPONSE_BYTES,
                    "/v1/models",
                )
                .await
                {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(arr) = val["data"].as_array() {
                            if arr
                                .iter()
                                .any(|item| item["id"].as_str() == Some(spec.model_id.as_str()))
                            {
                                verified_model = true;
                                break;
                            }
                            let ids: Vec<&str> =
                                arr.iter().filter_map(|i| i["id"].as_str()).collect();
                            verify_err = format!(
                                "/v1/models did not list expected model '{}' (got: {:?})",
                                spec.model_id, ids
                            );
                        } else {
                            verify_err = "/v1/models response missing data array".into();
                        }
                    } else {
                        verify_err = "Invalid JSON from /v1/models".into();
                    }
                }
            }
            Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => {
                verify_err = format!(
                    "/v1/models rejected generated API key (HTTP {}); another server may be listening on port {port}",
                    resp.status().as_u16()
                );
                break;
            }
            Ok(resp) => {
                verify_err = format!("/v1/models returned HTTP {}", resp.status().as_u16());
            }
            Err(e) => {
                verify_err = format!("/v1/models request failed: {e}");
            }
        }
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled starting local LLM server.".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    if !verified_model {
        let tail = read_log_tail(&log_path, 25);
        return Err(format!(
            "Failed verifying authenticated llama-server readiness ({verify_err}). Log tail:\n{tail}"
        ));
    }

    state.status = "running".into();
    save_server_state(&state)?;
    cache_detected_engine(&endpoint_base, LocalServingEngine::LlamaServer);
    let child = child_guard.disarm();

    // Reap the detached child when it eventually exits so it never becomes a zombie inside Studio.
    let reaper_child = Arc::new(Mutex::new(Some(child)));
    let thread_child = Arc::clone(&reaper_child);
    if let Err(err) = std::thread::Builder::new()
        .name("llama-server-reaper".into())
        .spawn(move || {
            let child = thread_child
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        })
    {
        eprintln!(
            "Failed spawning llama-server reaper thread ({err}); terminating managed server pid {}",
            state.pid
        );
        if let Some(mut child) = reaper_child
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            kill_and_reap_child(&mut child);
        }
        evict_cached_engine(&endpoint_base);
        remove_server_state();
        remove_server_key();
        return Err(format!(
            "Failed spawning llama-server reaper thread: {err}"
        ));
    }

    on_progress(PullProgress {
        phase: "ready".into(),
        message: format!(
            "Local LLM ready · {} on http://127.0.0.1:{port}/v1",
            spec.display_name
        ),
        downloaded_bytes: 1,
        total_bytes: Some(1),
        speed_bytes_per_sec: 0.0,
    });
    Ok(state)
}

fn read_log_tail(path: &Path, max_lines: usize) -> String {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(mut file) = opts.open(path) else {
        return "(no log output)".into();
    };
    let Ok(meta) = file.metadata() else {
        return "(no log output)".into();
    };
    if !meta.is_file() {
        return "(no log output)".into();
    }
    let seek_pos = meta.len().saturating_sub(MAX_LOG_TAIL_READ_BYTES);
    if seek_pos > 0 && file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return "(no log output)".into();
    }
    let mut buf = Vec::new();
    if file
        .take(MAX_LOG_TAIL_READ_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return "(no log output)".into();
    }
    let lossy = String::from_utf8_lossy(&buf);
    // Drop the leading partial line when we seeked into the middle of a large log.
    let slice = if seek_pos > 0 {
        lossy
            .find('\n')
            .map(|idx| &lossy[idx + 1..])
            .unwrap_or(lossy.as_ref())
    } else {
        lossy.as_ref()
    };
    let lines: Vec<&str> = slice.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let tail = lines[start..].join("\n");
    let managed_key = load_server_key();
    let extra: Vec<&str> = managed_key.as_deref().into_iter().collect();
    let live = crate::secret_hygiene::collect_live_secrets(&extra);
    crate::secret_hygiene::redact_text(&tail, &live).text
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn resolved_local_api_key_debug_redacts_secrets() {
        let managed = ResolvedLocalApiKey::Managed("local-secret-managed-key-123".to_owned());
        let env_key = ResolvedLocalApiKey::EnvOverride("local-secret-env-key-456".to_owned());
        let managed_dbg = format!("{managed:?}");
        let env_dbg = format!("{env_key:?}");

        assert!(!managed_dbg.contains("local-secret-managed-key-123"));
        assert!(managed_dbg.contains("[REDACTED]"));
        assert!(!env_dbg.contains("local-secret-env-key-456"));
        assert!(env_dbg.contains("[REDACTED]"));
        assert_eq!(
            format!("{:?}", ResolvedLocalApiKey::UnauthenticatedDefault),
            "ResolvedLocalApiKey::UnauthenticatedDefault"
        );
    }

    #[tokio::test]
    async fn probe_server_does_not_follow_http_redirects() {
        let redirect_target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind target");
        let target_port = redirect_target.local_addr().expect("target addr").port();
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_clone = Arc::clone(&target_hit);
        let target_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redirect_target.accept().await {
                target_hit_clone.store(true, Ordering::Release);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"data":[{"id":"redirected-model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let server = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind probe mock");
        let port = server.local_addr().expect("mock addr").port();
        let mock_task = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = server.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/v1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let status = probe_server(&format!("http://127.0.0.1:{port}/v1")).await;
        assert!(!status.healthy, "redirecting endpoint must not be treated as healthy");
        assert!(status.served_models.is_empty());
        assert!(
            !target_hit.load(Ordering::Acquire),
            "probe_http_client must not follow 302 redirects"
        );
        mock_task.abort();
        target_task.abort();
    }

    #[test]
    fn replace_directory_safely_replaces_and_restores_backup_on_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let current = dir.path().join("current");
        fs::create_dir_all(&current).expect("create current");
        fs::write(current.join("marker.txt"), b"v1").expect("write v1");

        // Failure case: nonexistent src_dir must restore existing `current`.
        let missing_src = dir.path().join("does-not-exist");
        assert!(replace_directory_safely(&missing_src, &current).is_err());
        assert_eq!(
            fs::read(current.join("marker.txt")).expect("existing restored"),
            b"v1"
        );

        // Success case: swaps atomically and removes backup.
        let next = dir.path().join("next");
        fs::create_dir_all(&next).expect("create next");
        fs::write(next.join("marker.txt"), b"v2").expect("write v2");
        replace_directory_safely(&next, &current).expect("safe replace");
        assert_eq!(fs::read(current.join("marker.txt")).expect("v2 active"), b"v2");
        assert!(!next.exists());
    }

    #[test]
    fn read_log_tail_caps_large_file_and_returns_final_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("llama-server.log");
        let mut content = String::new();
        for i in 0..5000 {
            content.push_str(&format!("line-{i:05}-padding-0123456789abcdef\n"));
        }
        assert!(content.len() as u64 > MAX_LOG_TAIL_READ_BYTES * 2);
        fs::write(&log, &content).expect("write large log");

        let tail = read_log_tail(&log, 5);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].starts_with("line-04995"));
        assert!(lines[4].starts_with("line-04999"));
    }

    #[tokio::test]
    async fn wait_for_port_available_reports_conflict_when_occupied() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("occupy port");
        let port = occupied.local_addr().expect("addr").port();
        let err = wait_for_port_available(port, None)
            .await
            .expect_err("occupied port must fail");
        let msg = err.into_message();
        assert!(is_port_conflict_error(&msg));
        drop(occupied);
    }
}

