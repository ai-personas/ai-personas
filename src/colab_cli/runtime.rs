//! Managed Google Colab CLI runtime lifecycle: authentication & usage checks,
//! isolated session provisioning, remote inference server bootstrapping
//! (`llama-server`, `vLLM`, `SGLang`, `vLLM-TPU`, `SGLang-JAX`, `Ollama`),
//! authenticated loopback bridge management (OpenSSH `-L` tunnel with automatic
//! Jupyter kernel proxy fallback), health probing, cross-process locking, and
//! measured throughput benchmarking.
use super::{
    accelerators::{
        default_preset_for_accelerator, merge_colab_presets, preset_from_hf_safetensors,
        rank_models_for_colab, ColabAccelerator, ColabAuthMode, ColabBridgeKind, ColabPresetModel,
        ColabServingEngine,
    },
    cli_bridge::{self, ColabAuthStatus, ColabSessionEntry},
    remote_server::{self, RemoteServerLaunchSpec},
    COLAB_CLI_API_KEY_ENV, DEFAULT_COLAB_CLI_PORT, DEFAULT_COLAB_REMOTE_PORT,
    DEFAULT_COLAB_SESSION_NAME,
};
use crate::local_llm::{
    catalog::{
        find_curated_model, inspect_huggingface_repo, inspect_huggingface_safetensors_repo,
        parse_hf_selector_quant, select_repo_quant, validate_hf_file, validate_hf_repo,
        LocalModelSpec,
    },
    chat_completions_url_from_base,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    hash::{Hash, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(any(all(unix, not(target_os = "linux")), target_os = "windows"))]
use std::process::Output;

static COLAB_OP_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static COLAB_BENCHMARK_STORE_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
static SESSION_HF_TOKEN: OnceLock<std::sync::Mutex<Option<String>>> = OnceLock::new();
static TPU_CAPACITY_COOLDOWN: OnceLock<std::sync::Mutex<HashMap<ColabAccelerator, Instant>>> =
    OnceLock::new();
static GPU_CAPACITY_COOLDOWN: OnceLock<
    std::sync::Mutex<HashMap<(ColabAccelerator, bool), Instant>>,
> = OnceLock::new();
const TPU_COOLDOWN_SECS: u64 = 180;
const GPU_FALLBACK_COOLDOWN_SECS: u64 = 120;

fn tpu_assign_req_timeout_secs(accel: ColabAccelerator, in_cooldown: bool) -> u64 {
    if in_cooldown {
        90
    } else {
        match accel {
            ColabAccelerator::TpuV6e1 => 150,
            ColabAccelerator::TpuV5e1 => 150,
            _ => 150,
        }
    }
}

/// Returns `true` only when a Colab TPU assign failure reflects an explicit
/// server-side capacity, quota, or HTTP 503/resource-exhausted rejection —
/// never local user cancellation or client read timeout.
fn is_explicit_tpu_capacity_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("cancelled")
        || lower.contains("canceled")
        || lower.contains("timed out")
        || lower.contains("readtimeout")
        || lower.contains("deadline")
    {
        return false;
    }
    lower.contains("503")
        || lower.contains("service unavailable")
        || lower.contains("currently unavailable")
        || lower.contains("[14,")
        || lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("no backends")
        || lower.contains("quota")
        || lower.contains("cannot connect to tpu")
        || lower.contains("http 429")
        || lower.contains("entitlement")
}

fn is_session_limit_412_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("http 412")
        || lower.contains("status 412")
        || lower.contains("412 precondition")
        || lower.contains("precondition failed")
        || lower.contains("toomanyassignments")
        || lower.contains("too many assignments")
        || lower.contains("too many active sessions")
        || lower.contains("session limit")
        || lower.contains("assignment limit")
}

fn is_tpu_in_capacity_cooldown(accel: ColabAccelerator) -> bool {
    if !accel.is_tpu() {
        return false;
    }
    let lock = TPU_CAPACITY_COOLDOWN.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(&failed_at) = map.get(&accel) else {
        return is_tpu_persisted_in_cooldown(accel);
    };
    if failed_at.elapsed() < Duration::from_secs(TPU_COOLDOWN_SECS) {
        true
    } else {
        map.remove(&accel);
        false
    }
}

fn record_tpu_capacity_failure(accel: ColabAccelerator) {
    if !accel.is_tpu() {
        return;
    }
    let lock = TPU_CAPACITY_COOLDOWN.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(accel, Instant::now());
    drop(map);
    persist_tpu_cooldown_entry(accel, Some(now_unix()));
}

fn clear_tpu_capacity_cooldown(accel: ColabAccelerator) {
    if !accel.is_tpu() {
        return;
    }
    if let Some(lock) = TPU_CAPACITY_COOLDOWN.get() {
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&accel);
    }
    persist_tpu_cooldown_entry(accel, None);
}

fn is_gpu_in_fallback_cooldown(accel: ColabAccelerator, high_mem: bool) -> bool {
    if !accel.is_gpu() {
        return false;
    }
    let key = (accel, high_mem && accel.supports_high_mem());
    let lock = GPU_CAPACITY_COOLDOWN.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(&failed_at) = map.get(&key) else {
        return is_gpu_persisted_in_cooldown(accel, key.1);
    };
    if failed_at.elapsed() < Duration::from_secs(GPU_FALLBACK_COOLDOWN_SECS) {
        true
    } else {
        map.remove(&key);
        false
    }
}

fn record_gpu_fallback_capacity_failure(accel: ColabAccelerator, high_mem: bool) {
    if !accel.is_gpu() {
        return;
    }
    let key = (accel, high_mem && accel.supports_high_mem());
    let lock = GPU_CAPACITY_COOLDOWN.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(key, Instant::now());
    drop(map);
    persist_gpu_cooldown_entry(accel, key.1, Some(now_unix()));
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedAccelCooldowns {
    #[serde(default)]
    tpu_unix: HashMap<String, u64>,
    #[serde(default)]
    gpu_unix: HashMap<String, u64>,
}

fn accel_cooldowns_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("accel-cooldowns.json"))
}

fn load_persisted_cooldowns() -> PersistedAccelCooldowns {
    let Some(path) = accel_cooldowns_path() else {
        return PersistedAccelCooldowns::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_persisted_cooldowns(data: &PersistedAccelCooldowns) {
    let Some(path) = accel_cooldowns_path() else {
        return;
    };
    if let Ok(bytes) = serde_json::to_vec(data) {
        let _ = write_file_atomic_private(&path, &bytes);
    }
}

fn persist_tpu_cooldown_entry(accel: ColabAccelerator, unix_ts: Option<u64>) {
    let mut data = load_persisted_cooldowns();
    let k = format!("{accel:?}");
    match unix_ts {
        Some(ts) => { data.tpu_unix.insert(k, ts); }
        None => { data.tpu_unix.remove(&k); }
    }
    save_persisted_cooldowns(&data);
}

fn persist_gpu_cooldown_entry(accel: ColabAccelerator, high_mem: bool, unix_ts: Option<u64>) {
    let mut data = load_persisted_cooldowns();
    let k = format!("{accel:?}:{}", if high_mem { 1 } else { 0 });
    match unix_ts {
        Some(ts) => { data.gpu_unix.insert(k, ts); }
        None => { data.gpu_unix.remove(&k); }
    }
    save_persisted_cooldowns(&data);
}

fn is_tpu_persisted_in_cooldown(accel: ColabAccelerator) -> bool {
    let data = load_persisted_cooldowns();
    let k = format!("{accel:?}");
    data.tpu_unix
        .get(&k)
        .is_some_and(|&ts| now_unix().saturating_sub(ts) < TPU_COOLDOWN_SECS)
}

fn is_gpu_persisted_in_cooldown(accel: ColabAccelerator, high_mem: bool) -> bool {
    let data = load_persisted_cooldowns();
    let k = format!("{accel:?}:{}", if high_mem { 1 } else { 0 });
    data.gpu_unix
        .get(&k)
        .is_some_and(|&ts| now_unix().saturating_sub(ts) < GPU_FALLBACK_COOLDOWN_SECS)
}

fn clear_gpu_fallback_cooldown(accel: ColabAccelerator, high_mem: bool) {
    if !accel.is_gpu() {
        return;
    }
    let key = (accel, high_mem && accel.supports_high_mem());
    if let Some(lock) = GPU_CAPACITY_COOLDOWN.get() {
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key);
    }
    persist_gpu_cooldown_entry(accel, key.1, None);
}

const SSH_BLACKLIST_TTL_SECS: u64 = 5 * 60;
static SSH_FAILED_ENDPOINTS: OnceLock<std::sync::Mutex<HashMap<String, u64>>> = OnceLock::new();

fn ssh_blacklist_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("ssh-blacklist.json"))
}

fn is_ssh_blacklisted_for_endpoint(endpoint_id: Option<&str>) -> bool {
    let Some(ep) = endpoint_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let now = now_unix();
    let lock = SSH_FAILED_ENDPOINTS.get_or_init(|| {
        let loaded: HashMap<String, u64> = ssh_blacklist_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        std::sync::Mutex::new(loaded)
    });
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    match map.get(ep).copied() {
        Some(ts) if now.saturating_sub(ts) < SSH_BLACKLIST_TTL_SECS => true,
        Some(_) => {
            map.remove(ep);
            false
        }
        None => false,
    }
}

fn record_ssh_failure_for_endpoint(endpoint_id: Option<&str>) {
    let Some(ep) = endpoint_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let now = now_unix();
    let lock = SSH_FAILED_ENDPOINTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let snapshot = {
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, ts| now.saturating_sub(*ts) < SSH_BLACKLIST_TTL_SECS);
        map.insert(ep.to_owned(), now);
        map.clone()
    };
    if let Some(path) = ssh_blacklist_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

/// Best-effort remote model weight prefetch notification over the live loopback bridge.
/// Returns `Ok(())` when acknowledged or silently skips if the remote listener doesn't expose `/_ap/prefetch`.
pub fn request_remote_prefetch_blocking(
    endpoint_base: &str,
    model_id: &str,
    hf_repo: Option<&str>,
    hf_file: Option<&str>,
) -> Result<(), String> {
    let norm = normalize_colab_endpoint_base(endpoint_base)?;
    let ResolvedColabApiKey::Managed(api_key) = resolve_colab_api_key(&norm) else {
        return Ok(());
    };
    let base = norm.trim_end_matches('/').trim_end_matches("/v1");
    let url = format!("{base}/_ap/prefetch");
    let mut body = serde_json::json!({
        "model_id": model_id,
        "hf_repo": hf_repo,
        "hf_file": hf_file,
    });
    if let Some(tok) = effective_hf_token() {
        body["hf_token"] = Value::String(tok);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        if let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
        {
            let mut req = client.post(&url).header("content-type", "application/json").body(body.to_string());
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }
            let _ = req.send().await;
        }
    });
    Ok(())
}

/// Store or clear an in-memory Hugging Face token for the current process
/// (never persisted to disk). Whitespace is trimmed and empty values clear it.
pub fn set_session_hf_token(token: Option<String>) {
    let cleaned = token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let lock = SESSION_HF_TOKEN.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    *guard = cleaned;
}

/// Return the effective Hugging Face token from the in-memory session store
/// (set via [`set_session_hf_token`]) or the `HF_TOKEN` / `HUGGING_FACE_HUB_TOKEN`
/// environment variables.
pub fn effective_hf_token() -> Option<String> {
    if let Some(lock) = SESSION_HF_TOKEN.get() {
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = guard.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(tok.to_owned());
        }
    }
    ["HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"]
        .into_iter()
        .find_map(|var| {
            std::env::var(var)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

/// Returns `true` when an in-memory session Hugging Face token or the
/// `HF_TOKEN` / `HUGGING_FACE_HUB_TOKEN` environment variable is non-empty.
pub fn has_effective_hf_token() -> bool {
    effective_hf_token().is_some()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabProgress {
    pub stage: String,
    pub message: String,
    pub pct: Option<f32>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedColabState {
    pub bridge_pid: u32,
    pub bridge_kind: ColabBridgeKind,
    pub colab_session_name: String,
    pub colab_endpoint_id: Option<String>,
    pub colab_config_path: String,
    pub colab_binary: String,
    pub auth_mode: ColabAuthMode,
    pub accelerator: ColabAccelerator,
    pub high_mem: bool,
    pub engine: ColabServingEngine,
    pub host: String,
    pub port: u16,
    pub remote_port: u16,
    pub endpoint_base: String,
    pub chat_completions_url: String,
    pub model_id: String,
    pub hf_repo: String,
    pub hf_file: Option<String>,
    pub ctx_size: u32,
    pub parallel_slots: u32,
    pub started_unix: u64,
    /// When the underlying Colab VM was first assigned. Unlike `started_unix` (which
    /// resets on every local bridge relaunch), this survives restarts on the same endpoint.
    #[serde(default)]
    pub vm_started_unix: Option<u64>,
    #[serde(default)]
    pub auth_enabled: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub owner_pid: Option<u32>,
    #[serde(default)]
    pub auto_stop_on_exit: bool,
    #[serde(default)]
    pub account_email: Option<String>,
    #[serde(default)]
    pub cu_rate_hourly: Option<f64>,
    #[serde(default)]
    pub cu_rate_is_live: bool,
    #[serde(default)]
    pub cu_balance_snapshot: Option<f64>,
    #[serde(default)]
    pub remote_gpu_name: Option<String>,
    #[serde(default)]
    pub remote_vram_gb: Option<f64>,
    #[serde(default)]
    pub requested_accelerator: Option<ColabAccelerator>,
    #[serde(default)]
    pub requested_high_mem: Option<bool>,
    #[serde(default)]
    pub fallback_note: Option<String>,
    #[serde(default)]
    pub prefix_caching: Option<bool>,
    #[serde(default)]
    pub kv_cache_dtype: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabStopOutcome {
    pub stopped: bool,
    pub remote_vm_stopped: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabServerStatus {
    pub endpoint_base: String,
    pub healthy: bool,
    pub managed: bool,
    pub active_model: Option<String>,
    pub served_models: Vec<String>,
    pub managed_state: Option<ManagedColabState>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedColabApiKey {
    Managed(String),
    ManagedKeyUnavailable,
    EnvOverride(String),
    InvalidEnvKey,
    UnauthenticatedDefault,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColabStartRequest {
    pub model_id: String,
    pub hf_repo: Option<String>,
    pub hf_file: Option<String>,
    pub accelerator: ColabAccelerator,
    pub high_mem: bool,
    pub engine: ColabServingEngine,
    pub auth_mode: ColabAuthMode,
    pub session_name: String,
    pub colab_binary: Option<String>,
    pub port: u16,
    pub auto_stop_on_exit: bool,
    #[serde(default = "default_true_bool")]
    pub allow_low_tier_fallback: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ColabBenchmarkStore {
    #[serde(default)]
    pub measured_decode_tok_s: BTreeMap<String, f64>,
}

impl ColabBenchmarkStore {
    pub fn path() -> Option<PathBuf> {
        super::state_dir().map(|d| d.join("benchmarks.json"))
    }

    fn key(accelerator: ColabAccelerator, engine: ColabServingEngine, model_id: &str) -> String {
        format!(
            "{}::{}::{}",
            accelerator.colab_name().to_ascii_lowercase(),
            engine.as_str(),
            model_id.trim()
        )
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let Ok(bytes) = read_private_file_capped(&path, 512 * 1024, false) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn get(
        &self,
        accelerator: ColabAccelerator,
        engine: ColabServingEngine,
        model_id: &str,
    ) -> Option<f64> {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let exact = Self::key(accelerator, engine, trimmed);
        if let Some(&val) = self.measured_decode_tok_s.get(&exact) {
            return Some(val);
        }
        if engine == ColabServingEngine::Auto {
            let prefix = format!("{}::", accelerator.colab_name().to_ascii_lowercase());
            let suffix = format!("::{trimmed}");
            return self
                .measured_decode_tok_s
                .iter()
                .find(|(k, _)| k.starts_with(&prefix) && k.ends_with(&suffix))
                .map(|(_, &v)| v);
        }
        None
    }

    /// Locked cross-process read-modify-write helper to persist a measured decode speed (tok/s).
    pub fn record_measured_speed(
        accelerator: ColabAccelerator,
        engine: ColabServingEngine,
        model_id: &str,
        decode_tok_s: f64,
    ) {
        let trimmed = model_id.trim();
        if trimmed.is_empty()
            || !decode_tok_s.is_finite()
            || decode_tok_s <= 0.0
            || decode_tok_s > 50_000.0
        {
            return;
        }
        let _in_proc = COLAB_BENCHMARK_STORE_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let file_lock = super::state_dir().and_then(|dir| {
            ensure_private_state_dir(&dir).ok()?;
            let lock_path = dir.join("benchmarks.lock");
            if let Ok(link_meta) = fs::symlink_metadata(&lock_path) {
                if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
                    return None;
                }
            }
            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let file = opts.open(&lock_path).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let euid = unsafe { libc::geteuid() };
                if meta.uid() != euid {
                    return None;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match crate::platform::try_lock_exclusive(&file) {
                    Ok(true) => return Some(file),
                    Ok(false) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => return None,
                }
            }
        });

        let mut store = Self::load();
        store.record(accelerator, engine, trimmed, decode_tok_s);

        if let Some(lock_file) = file_lock {
            crate::platform::unlock_file(&lock_file);
        }
    }

    pub fn record(
        &mut self,
        accelerator: ColabAccelerator,
        engine: ColabServingEngine,
        model_id: &str,
        decode_tok_s: f64,
    ) {
        let trimmed = model_id.trim();
        if trimmed.is_empty()
            || !decode_tok_s.is_finite()
            || decode_tok_s <= 0.0
            || decode_tok_s > 50_000.0
        {
            return;
        }
        let rounded = (decode_tok_s * 10.0).round() / 10.0;
        let k = Self::key(accelerator, engine, trimmed);
        let entry = self.measured_decode_tok_s.entry(k).or_insert(rounded);
        // Smooth EMA toward latest observed tok/s.
        *entry = (((*entry * 0.4) + (rounded * 0.6)) * 10.0).round() / 10.0;
        if let Some(path) = Self::path() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = write_file_atomic_private(&path, &bytes);
            }
        }
    }
}

pub fn default_endpoint_base(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

pub fn normalize_colab_endpoint_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default_endpoint_base(DEFAULT_COLAB_CLI_PORT));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        format!(
            "Enter a valid local HTTP URL such as http://127.0.0.1:{DEFAULT_COLAB_CLI_PORT}/v1"
        )
    })?;
    if parsed.scheme() != "http" {
        return Err(
            "Colab loopback endpoint must use http:// on IPv4 loopback (127.0.0.1 or localhost)."
                .into(),
        );
    }
    let host = parsed.host_str().unwrap_or("");
    if !matches!(host, "127.0.0.1" | "localhost") {
        return Err(format!(
            "Colab loopback endpoint must use IPv4 loopback (127.0.0.1 or localhost), got host '{host}'."
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "Colab loopback endpoint must not include credentials, query, or fragment.".into(),
        );
    }
    let port = parsed.port().unwrap_or(DEFAULT_COLAB_CLI_PORT);
    let path = parsed.path().trim_end_matches('/');
    let stripped = path.strip_suffix("/chat/completions").unwrap_or(path);
    let base_path = if stripped.is_empty() { "/v1" } else { stripped };
    Ok(format!("http://{host}:{port}{base_path}"))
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

fn session_state_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("session.json"))
}

fn server_key_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("server.key"))
}

fn bridge_log_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("bridge.log"))
}

fn pending_provision_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("pending_provision.json"))
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingProvisionRecord {
    session_name: String,
    #[serde(default)]
    endpoint: Option<String>,
    auth_mode: ColabAuthMode,
    #[serde(default)]
    colab_binary: String,
    #[serde(default)]
    started_unix: u64,
    #[serde(default)]
    owner_pid: Option<u32>,
}

fn save_pending_provision(record: &PendingProvisionRecord) {
    let Some(path) = pending_provision_path() else {
        return;
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(record) {
        let _ = write_file_atomic_private(&path, &bytes);
    }
}

fn load_pending_provision() -> Option<PendingProvisionRecord> {
    let path = pending_provision_path()?;
    let bytes = read_private_file_capped(&path, 64 * 1024, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn remove_pending_provision() {
    if let Some(path) = pending_provision_path() {
        let _ = fs::remove_file(path);
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn absolutize_path(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path)
        .map_err(|e| format!("Failed resolving absolute path for {}: {e}", path.display()))
}

fn ensure_private_state_dir(dir: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::platform::create_private_dir_all(dir)
                .map_err(|err| format!("Failed creating colab-cli state dir: {err}"))?;
            fs::symlink_metadata(dir)
                .map_err(|err| format!("Failed inspecting colab-cli state dir: {err}"))?
        }
        Err(e) => {
            return Err(format!("Failed inspecting colab-cli state dir: {e}"));
        }
    };
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err(format!(
            "Colab CLI state path {} is not a real directory.",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "Colab CLI state directory {} is not owned by the current user.",
                dir.display()
            ));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed setting permissions on colab-cli state dir: {e}"))?;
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

    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing {}: {e}", path.display()));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp, path) {
        #[cfg(windows)]
        {
            let _ = e;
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
    Ok(())
}

fn read_private_file_capped(
    path: &Path,
    max_bytes: u64,
    require_strict_mode: bool,
) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("Failed opening {}: {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed inspecting {}: {e}", path.display()))?;
        if !meta.is_file() || meta.len() > max_bytes {
            return Err(format!("Refusing unsafe file {}", path.display()));
        }
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "Refusing file {} owned by another user.",
                path.display()
            ));
        }
        if require_strict_mode && (meta.mode() & 0o077) != 0 {
            return Err(format!(
                "Refusing private file {} with permissive mode.",
                path.display()
            ));
        }
        file
    };
    #[cfg(not(unix))]
    let file = {
        let _ = require_strict_mode;
        let link_meta = fs::symlink_metadata(path)
            .map_err(|e| format!("Failed inspecting {}: {e}", path.display()))?;
        if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
            return Err(format!("Refusing unsafe file {}", path.display()));
        }
        let file = File::open(path)
            .map_err(|e| format!("Failed opening {}: {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed inspecting {}: {e}", path.display()))?;
        if !meta.is_file() || meta.len() > max_bytes {
            return Err(format!("Refusing unsafe file {}", path.display()));
        }
        file
    };

    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("File {} exceeds maximum size.", path.display()));
    }
    Ok(buf)
}

fn generate_colab_api_key() -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("Failed generating Colab API key: {e}"))?;
    Ok(format!("colab-{}", hex::encode(raw)))
}

fn is_valid_api_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.starts_with('#')
        && key.bytes().all(|b| b.is_ascii_graphic())
}

fn save_server_key(key: &str) -> Result<PathBuf, String> {
    if !is_valid_api_key(key) {
        return Err("Refusing to write invalid Colab API key.".into());
    }
    let path = server_key_path().ok_or("Could not resolve colab-cli key path.")?;
    let payload = format!("{key}\n");
    write_file_atomic_private(&path, payload.as_bytes())?;
    Ok(path)
}

fn load_server_key() -> Option<String> {
    let path = server_key_path()?;
    let bytes = read_private_file_capped(&path, 4096, true).ok()?;
    let buf = String::from_utf8(bytes).ok()?;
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

fn save_colab_state(state: &ManagedColabState) -> Result<(), String> {
    let path = session_state_path().ok_or("Could not resolve colab-cli state directory.")?;
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    write_file_atomic_private(&path, &bytes)
}

fn remove_colab_state() {
    if let Some(path) = session_state_path() {
        let _ = fs::remove_file(path);
    }
}

pub fn load_colab_state() -> Option<ManagedColabState> {
    let path = session_state_path()?;
    let bytes = read_private_file_capped(&path, 256 * 1024, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Read-only liveness check for managed Colab state (never mutates/unlinks files without lock).
pub fn load_live_colab_state() -> Option<ManagedColabState> {
    let path = session_state_path()?;
    if !path.exists() {
        return None;
    }
    let state = load_colab_state()?;
    bridge_process_alive(state.bridge_pid, state.bridge_kind).then_some(state)
}

pub fn endpoint_matches_managed(state: &ManagedColabState, endpoint_base: &str) -> bool {
    let trimmed = endpoint_base.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(normalized) = normalize_colab_endpoint_base(trimmed) else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(&normalized) else {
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

pub fn resolve_colab_api_key(endpoint_base: &str) -> ResolvedColabApiKey {
    let normalized = normalize_colab_endpoint_base(endpoint_base)
        .unwrap_or_else(|_| endpoint_base.trim().to_owned());

    if let Some(state) = load_live_colab_state() {
        if endpoint_matches_managed(&state, &normalized) && state.auth_enabled {
            return match load_server_key() {
                Some(key) => ResolvedColabApiKey::Managed(key),
                None => ResolvedColabApiKey::ManagedKeyUnavailable,
            };
        }
    }

    match std::env::var(COLAB_CLI_API_KEY_ENV) {
        Ok(raw) if !raw.is_empty() => {
            let trimmed = raw.trim();
            if is_valid_api_key(trimmed) {
                ResolvedColabApiKey::EnvOverride(trimmed.to_owned())
            } else {
                ResolvedColabApiKey::InvalidEnvKey
            }
        }
        Err(std::env::VarError::NotUnicode(_)) => ResolvedColabApiKey::InvalidEnvKey,
        _ => ResolvedColabApiKey::UnauthenticatedDefault,
    }
}

/// Returns `true` ONLY if live managed Colab state matches `endpoint_url` AND
/// `state.engine == ColabServingEngine::LlamaServer`.
pub fn is_llama_cpp_endpoint(endpoint_url: Option<&str>) -> bool {
    let Some(state) = load_live_colab_state() else {
        return false;
    };
    if state.engine != ColabServingEngine::LlamaServer {
        return false;
    }
    let target = endpoint_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_endpoint_base(DEFAULT_COLAB_CLI_PORT));
    endpoint_matches_managed(&state, &target)
}

/// Builds compact, secret-free Google Colab runtime metadata JSON for
/// `AttemptReceipt.colab_runtime` when a live managed Colab bridge matches `endpoint_url`.
pub fn live_receipt_metadata(endpoint_url: Option<&str>) -> Option<Value> {
    let state = load_live_colab_state()?;
    let target = endpoint_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_endpoint_base(DEFAULT_COLAB_CLI_PORT));
    if !endpoint_matches_managed(&state, &target) {
        return None;
    }
    let memory_gb = state
        .remote_vram_gb
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| state.accelerator.accelerator_memory_gb(state.high_mem));
    let system_ram_gb = state.accelerator.system_ram_gb(state.high_mem);
    let cu_rate_is_live = state.cu_rate_is_live
        && state
            .cu_rate_hourly
            .is_some_and(|r| r.is_finite() && r > 0.0);
    let cu_rate_per_hour = state
        .cu_rate_hourly
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or_else(|| state.accelerator.ref_cu_per_hour(state.high_mem));
    let uptime_secs =
        now_unix().saturating_sub(state.vm_started_unix.unwrap_or(state.started_unix));

    Some(json!({
        "session_name": state.colab_session_name,
        "endpoint_id": state.colab_endpoint_id,
        "accelerator": state.accelerator.colab_name(),
        "variant": state.accelerator.variant_str(),
        "high_mem": state.high_mem,
        "memory_gb": memory_gb,
        "system_ram_gb": system_ram_gb,
        "engine": state.engine.as_str(),
        "bridge_kind": state.bridge_kind.as_str(),
        "cu_rate_per_hour": cu_rate_per_hour,
        "cu_rate_is_live": cu_rate_is_live,
        "cu_balance_snapshot": state.cu_balance_snapshot,
        "gpu_name": state.remote_gpu_name,
        "requested_accelerator": state.requested_accelerator.map(|a| a.colab_name()),
        "fallback_note": state.fallback_note,
        "prefix_caching": state.prefix_caching,
        "kv_cache_dtype": state.kv_cache_dtype,
        "started_unix": state.started_unix,
        "uptime_secs": uptime_secs,
    }))
}

#[cfg(any(all(unix, not(target_os = "linux")), target_os = "windows"))]
fn run_cmd_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::configure_process_group(cmd);
    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    crate::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    status.map(|status| Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn validated_unix_pid(pid: u32) -> Option<libc::pid_t> {
    let raw_pid = libc::pid_t::try_from(pid).ok()?;
    if raw_pid <= 1 {
        return None;
    }
    let self_pid = unsafe { libc::getpid() };
    let self_pgrp = unsafe { libc::getpgrp() };
    if raw_pid == self_pid || raw_pid == self_pgrp {
        return None;
    }
    Some(raw_pid)
}

#[cfg(target_os = "linux")]
fn linux_cmdline_matches_bridge(cmdline: &[u8], kind: ColabBridgeKind) -> bool {
    let args: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| String::from_utf8_lossy(seg).into_owned())
        .collect();
    let Some(argv0) = args.first() else {
        return false;
    };
    let argv0_base = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0)
        .to_ascii_lowercase();
    match kind {
        ColabBridgeKind::SshTunnel => {
            if argv0_base != "ssh" && argv0_base != "ssh.exe" {
                return false;
            }
            let has_local_fwd = args.iter().any(|a| a == "-L");
            let has_target = args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("root@colab-runtime"));
            let has_proxy_cmd = args.iter().any(|a| {
                let lower = a.to_ascii_lowercase();
                lower.starts_with("proxycommand=") && lower.contains("--proxy-mode")
            });
            has_local_fwd && has_target && has_proxy_cmd
        }
        ColabBridgeKind::KernelProxy => {
            if !argv0_base.starts_with("python") {
                return false;
            }
            let has_script = args.iter().any(|a| {
                Path::new(a)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("kernel_proxy.py"))
            });
            let has_markers = args.iter().any(|a| a == "--local-key-file")
                && args.iter().any(|a| a == "--remote-port");
            has_script && has_markers
        }
    }
}

#[cfg(any(all(unix, not(target_os = "linux")), target_os = "windows"))]
fn extract_cmdline_argv0(cmdline: &str) -> &str {
    let trimmed = cmdline.trim_start();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return &rest[..end];
        }
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return &rest[..end];
        }
    }
    trimmed.split_whitespace().next().unwrap_or("")
}

#[cfg(any(all(unix, not(target_os = "linux")), target_os = "windows"))]
fn cmdline_argv0_basename(cmdline: &str) -> String {
    let argv0 = extract_cmdline_argv0(cmdline);
    argv0
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(argv0)
        .to_ascii_lowercase()
}

#[cfg(any(all(unix, not(target_os = "linux")), target_os = "windows"))]
fn cmdline_matches_bridge_str(raw: &str, kind: ColabBridgeKind) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let argv0_base = cmdline_argv0_basename(trimmed);
    let lower = trimmed.to_ascii_lowercase();
    match kind {
        ColabBridgeKind::SshTunnel => {
            if argv0_base != "ssh" && argv0_base != "ssh.exe" {
                return false;
            }
            let has_local_fwd =
                trimmed.contains(" -L ") || trimmed.contains(" -L127.0.0.1:");
            let has_target = lower.contains("root@colab-runtime");
            let has_proxy_cmd =
                lower.contains("proxycommand=") && lower.contains("--proxy-mode");
            has_local_fwd && has_target && has_proxy_cmd
        }
        ColabBridgeKind::KernelProxy => {
            argv0_base.starts_with("python")
                && lower.contains("kernel_proxy.py")
                && lower.contains("--local-key-file")
                && lower.contains("--remote-port")
        }
    }
}

fn bridge_process_alive(pid: u32, kind: ColabBridgeKind) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        let Some(raw_pid) = validated_unix_pid(pid) else {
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
        if cmdline.is_empty() {
            return false;
        }
        linux_cmdline_matches_bridge(&cmdline, kind)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Some(raw_pid) = validated_unix_pid(pid) else {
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
                let st_trimmed = st.trim();
                if st_trimmed.is_empty() || st_trimmed.starts_with('Z') {
                    return false;
                }
            }
        }
        let mut args_cmd = Command::new("ps");
        args_cmd.args(["-ww", "-p", &pid_str, "-o", "args="]);
        let args_out = match run_cmd_with_timeout(&mut args_cmd, Duration::from_secs(5)) {
            Some(out) if out.status.success() => out,
            _ => {
                let mut fallback_cmd = Command::new("ps");
                fallback_cmd.args(["-p", &pid_str, "-o", "args="]);
                let Some(out) = run_cmd_with_timeout(&mut fallback_cmd, Duration::from_secs(5))
                else {
                    return false;
                };
                if !out.status.success() {
                    return false;
                }
                out
            }
        };
        let args = String::from_utf8_lossy(&args_out.stdout);
        cmdline_matches_bridge_str(&args, kind)
    }

    #[cfg(target_os = "windows")]
    {
        let ps_script = format!(
            "$p = Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}' -ErrorAction SilentlyContinue; if ($null -ne $p) {{ $p.CommandLine }}"
        );
        let mut ps_cmd = Command::new("powershell");
        ps_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &ps_script,
        ]);
        if let Some(out) = run_cmd_with_timeout(&mut ps_cmd, Duration::from_secs(8)) {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                return cmdline_matches_bridge_str(&stdout, kind);
            }
        }

        // Safe fallback to WMIC CommandLine query if PowerShell CIM is unavailable.
        let mut wmic_cmd = Command::new("wmic");
        wmic_cmd.args([
            "process",
            "where",
            &format!("ProcessId={pid}"),
            "get",
            "CommandLine",
            "/VALUE",
        ]);
        if let Some(out) = run_cmd_with_timeout(&mut wmic_cmd, Duration::from_secs(5)) {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    let trimmed = line.trim();
                    if let Some(val) = trimmed.strip_prefix("CommandLine=") {
                        return cmdline_matches_bridge_str(val, kind);
                    }
                }
            }
        }

        // Fail closed rather than matching an unverified PID by image name alone.
        false
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = kind;
        false
    }
}

fn kill_and_reap_child(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(raw_pid) = validated_unix_pid(child.id()) {
            let signal_pgrp = unsafe { libc::getpgid(raw_pid) } == raw_pid;
            unsafe {
                if signal_pgrp {
                    let _ = libc::kill(-raw_pid, libc::SIGTERM);
                }
                let _ = libc::kill(raw_pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(800);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }
    }
    #[cfg(windows)]
    {
        crate::platform::kill_process_tree(child);
    }
    #[cfg(not(windows))]
    {
        let _ = child.kill();
    }
    #[cfg(unix)]
    {
        if let Some(raw_pid) = validated_unix_pid(child.id()) {
            if unsafe { libc::getpgid(raw_pid) } == raw_pid {
                unsafe {
                    let _ = libc::kill(-raw_pid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = child.wait();
}

fn stop_bridge_pid(pid: u32, kind: ColabBridgeKind) -> bool {
    if !bridge_process_alive(pid, kind) {
        return false;
    }
    #[cfg(unix)]
    {
        let Some(raw_pid) = validated_unix_pid(pid) else {
            return false;
        };
        let signal_pgrp = unsafe { libc::getpgid(raw_pid) } == raw_pid;
        unsafe {
            if signal_pgrp {
                let _ = libc::kill(-raw_pid, libc::SIGTERM);
            }
            let _ = libc::kill(raw_pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && bridge_process_alive(pid, kind) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if bridge_process_alive(pid, kind) {
            let still_pgrp = unsafe { libc::getpgid(raw_pid) } == raw_pid;
            unsafe {
                if still_pgrp {
                    let _ = libc::kill(-raw_pid, libc::SIGKILL);
                }
                let _ = libc::kill(raw_pid, libc::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        true
    }
    #[cfg(target_os = "windows")]
    {
        let pid_str = pid.to_string();
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid_str, "/T", "/F"]);
        let _ = run_cmd_with_timeout(&mut cmd, Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && bridge_process_alive(pid, kind) {
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        false
    }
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
        if let Ok(link_meta) = fs::symlink_metadata(&lock_path) {
            if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
                return Err(format!(
                    "Refusing unsafe colab-cli lock file {}",
                    lock_path.display()
                ));
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts
            .open(&lock_path)
            .map_err(|e| format!("Failed opening colab-cli lock file: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed inspecting colab-cli lock file: {e}"))?;
        if !meta.is_file() {
            return Err(format!(
                "Refusing unsafe colab-cli lock file {}",
                lock_path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(format!(
                    "Refusing unsafe colab-cli lock file {}",
                    lock_path.display()
                ));
            }
        }
        Ok(Some((lock_path, file)))
    }

    async fn acquire(cancel: Option<&Arc<AtomicBool>>) -> Result<Option<Self>, String> {
        let Some((lock_path, file)) = Self::open_lock_file()? else {
            return Ok(None);
        };
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("Cancelled waiting for Colab CLI runtime lock.".into());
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
                            "Timed out waiting for Colab CLI runtime lock ({}).",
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

struct BridgeChildGuard {
    child: Option<Child>,
}

impl BridgeChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_and_reap_child(&mut child);
        }
    }

    fn disarm(mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for BridgeChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

struct StateCleanupGuard {
    armed_degraded: bool,
}

impl StateCleanupGuard {
    fn new() -> Self {
        Self {
            armed_degraded: false,
        }
    }

    fn arm_degraded(&mut self) {
        self.armed_degraded = true;
    }

    fn disarm(&mut self) {
        self.armed_degraded = false;
    }
}

impl Drop for StateCleanupGuard {
    fn drop(&mut self) {
        if self.armed_degraded {
            let _ = stop_local_bridge_process_only();
            if let Some(mut st) = load_colab_state() {
                st.bridge_pid = 0;
                st.status = "degraded".into();
                let _ = save_colab_state(&st);
            }
        }
    }
}

/// Query `/health` and authenticated `/v1/models` on a Colab loopback endpoint,
/// cross-referencing `load_live_colab_state()`.
pub async fn probe_colab_server(endpoint_base: &str) -> ColabServerStatus {
    probe_colab_server_inner(endpoint_base, false).await
}

async fn probe_colab_server_inner(
    endpoint_base: &str,
    force_live_probe: bool,
) -> ColabServerStatus {
    let base = match normalize_colab_endpoint_base(endpoint_base) {
        Ok(b) => b,
        Err(detail) => {
            return ColabServerStatus {
                endpoint_base: endpoint_base.trim().to_owned(),
                healthy: false,
                managed: false,
                active_model: None,
                served_models: Vec::new(),
                managed_state: None,
                detail,
            };
        }
    };

    let health_url = health_url_from_base(&base);
    let models_url = format!("{}/models", base.trim_end_matches('/'));

    let saved = load_live_colab_state();
    let managed = saved
        .as_ref()
        .is_some_and(|s| endpoint_matches_managed(s, &base));

    let resolved_key = resolve_colab_api_key(&base);
    let managed_key_missing = matches!(resolved_key, ResolvedColabApiKey::ManagedKeyUnavailable);
    let invalid_env_key = matches!(resolved_key, ResolvedColabApiKey::InvalidEnvKey);
    let bearer_token = match &resolved_key {
        ResolvedColabApiKey::Managed(k) | ResolvedColabApiKey::EnvOverride(k) => Some(k.as_str()),
        _ => None,
    };

    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return ColabServerStatus {
            endpoint_base: base,
            healthy: false,
            managed,
            active_model: saved
                .as_ref()
                .filter(|_| managed)
                .map(|s| s.model_id.clone()),
            served_models: Vec::new(),
            managed_state: if managed { saved } else { None },
            detail: "HTTP client unavailable".into(),
        };
    };

    let mut health_ok = false;
    let mut health_req = client.get(&health_url);
    if force_live_probe {
        health_req = health_req.header("X-Colab-Force-Live-Probe", "1");
    }
    if let Ok(resp) = health_req.send().await {
        health_ok = resp.status().is_success();
        if resp.status().as_u16() == 503 {
            return ColabServerStatus {
                endpoint_base: base,
                healthy: false,
                managed,
                active_model: saved
                    .as_ref()
                    .filter(|_| managed)
                    .map(|s| s.model_id.clone()),
                served_models: Vec::new(),
                managed_state: if managed { saved } else { None },
                detail: "Colab LLM server is loading model weights…".into(),
            };
        }
    }

    let mut served_models = Vec::new();
    let mut models_unauthorized = false;
    let mut models_req = client.get(&models_url);
    if force_live_probe {
        models_req = models_req.header("X-Colab-Force-Live-Probe", "1");
    }
    if let Some(token) = bearer_token {
        models_req = models_req.bearer_auth(token);
    }
    let mut models_timed_out = false;
    let models_ok = match models_req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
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
            models_unauthorized = true;
            false
        }
        Err(e) if e.is_timeout() => {
            models_timed_out = true;
            false
        }
        _ => false,
    };

    // While both kernel slots stream long completions, `/v1/models` can queue behind
    // them and time out even though the bridge is healthy. A live managed bridge that
    // answers `/health` is still serving: never report it unhealthy (which would make
    // callers tear down and relaunch the remote server mid-inference).
    let busy_but_alive = models_timed_out
        && health_ok
        && managed
        && saved
            .as_ref()
            .is_some_and(|s| bridge_process_alive(s.bridge_pid, s.bridge_kind));
    if busy_but_alive {
        if let Some(s) = saved.as_ref() {
            served_models.push(s.model_id.clone());
        }
    }
    let models_ok = models_ok || busy_but_alive;

    let healthy = !models_unauthorized
        && !managed_key_missing
        && !invalid_env_key
        && models_ok
        && !served_models.is_empty();
    let active_model = saved
        .as_ref()
        .filter(|_| managed)
        .map(|s| s.model_id.clone())
        .or_else(|| served_models.first().cloned());

    let detail = if managed_key_missing {
        "Managed Colab API key is missing or unreadable (restart Colab session to regenerate server.key)."
            .into()
    } else if models_unauthorized {
        "Colab endpoint rejected authentication (HTTP 401/403). Check server.key or PERSONAS_COLAB_CLI_API_KEY."
            .into()
    } else if invalid_env_key {
        "PERSONAS_COLAB_CLI_API_KEY contains invalid characters.".into()
    } else if healthy {
        if busy_but_alive {
            "Running · inference slots busy (model list deferred)".to_owned()
        } else if let Some(state) = saved.as_ref().filter(|_| managed) {
            format!(
                "Running · {} on {} ({}, {})",
                state.model_id,
                state.accelerator.short_label(state.high_mem),
                state.engine.label(),
                state.bridge_kind.label()
            )
        } else if let Some(m) = &active_model {
            format!("Running · serving {m}")
        } else {
            "Running".into()
        }
    } else if models_ok && served_models.is_empty() {
        "Colab server responded to /v1/models with an empty model list.".into()
    } else if managed
        && saved
            .as_ref()
            .is_some_and(|s| s.status.eq_ignore_ascii_case("starting"))
    {
        "Colab runtime bridge is starting…".into()
    } else {
        "Colab runtime bridge is not running".into()
    };

    ColabServerStatus {
        endpoint_base: base,
        healthy,
        managed,
        active_model,
        served_models,
        managed_state: if managed { saved } else { None },
        detail,
    }
}

pub fn probe_colab_server_blocking(endpoint_base: &str) -> ColabServerStatus {
    let base = endpoint_base.to_owned();
    let run = move || match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(probe_colab_server(&base)),
        Err(_) => ColabServerStatus {
            endpoint_base: base,
            healthy: false,
            managed: false,
            active_model: None,
            served_models: Vec::new(),
            managed_state: None,
            detail: "Async runtime unavailable".into(),
        },
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        let fallback_base = endpoint_base.to_owned();
        std::thread::spawn(run)
            .join()
            .unwrap_or_else(|_| ColabServerStatus {
                endpoint_base: fallback_base,
                healthy: false,
                managed: false,
                active_model: None,
                served_models: Vec::new(),
                managed_state: None,
                detail: "Colab server probe thread panicked".into(),
            })
    } else {
        run()
    }
}

/// Kill only the previous local bridge process and remove `session.json`,
/// preserving any newly written `server.key` during bridge restart.
fn stop_local_bridge_process_only() -> bool {
    let Some(state) = load_colab_state() else {
        return false;
    };
    let stopped = stop_bridge_pid(state.bridge_pid, state.bridge_kind);
    remove_colab_state();
    stopped
}

fn is_session_already_gone_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    let quoted_session_not_found = lower.match_indices("session '").any(|(idx, _)| {
        let rest = &lower[idx + "session '".len()..];
        rest.split_once('\'').is_some_and(|(name, after)| {
            !name.is_empty()
                && !name.contains(['\n', '\r'])
                && (after.starts_with(" not found")
                    || after.starts_with(" was not found")
                    || after.starts_with(" is not found"))
        })
    });
    quoted_session_not_found
        || lower.contains("colab session unavailable")
        || lower.contains("appears to be lost")
        || lower.contains("no such session")
        || lower.contains("session not found")
        || lower.contains("already stopped")
        || lower.contains("already terminated")
        || lower.contains("no active session")
        || lower.contains("assignment not found")
        || lower.contains("no longer active")
        || lower.contains("not in store")
}

fn is_entry_status_active(s: &ColabSessionEntry) -> bool {
    if let Some(status) = &s.status {
        let lower = status.trim().to_ascii_lowercase();
        if lower.contains("stop")
            || lower.contains("term")
            || lower.contains("dead")
            || lower.contains("expired")
        {
            return false;
        }
    }
    true
}

fn read_local_colab_session_names(config_path: &Path) -> Vec<String> {
    let Ok(bytes) = read_private_file_capped(config_path, 512 * 1024, false) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(root) = val.as_object() else {
        return Vec::new();
    };
    let entries = root
        .get("sessions")
        .and_then(Value::as_object)
        .unwrap_or(root);
    let mut names = Vec::new();
    for (key, entry) in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if !obj.contains_key("endpoint")
            && !obj.contains_key("url")
            && !obj.contains_key("name")
        {
            continue;
        }
        let raw_name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str());
        if let Ok(valid) = validate_session_name(raw_name) {
            if !names.iter().any(|existing| existing == &valid) {
                names.push(valid);
            }
        }
    }
    names
}

fn stop_colab_session_locked(stop_remote_vm: bool) -> Result<ColabStopOutcome, String> {
    let _critical = crate::process_control::enter_critical_cleanup();
    let Some(mut state) = load_colab_state() else {
        remove_colab_state();
        remove_server_key();
        let pending_provision = load_pending_provision();
        if stop_remote_vm {
            if let Some(config_path) = super::sessions_config_path() {
                let config_exists = config_path.exists();
                let cfg_opt = config_exists.then_some(config_path.as_path());
                let local_names = if config_exists {
                    read_local_colab_session_names(&config_path)
                } else {
                    Vec::new()
                };
                if config_exists || pending_provision.is_some() {
                    fn is_active_managed(s: &ColabSessionEntry) -> bool {
                        !s.is_orphan && !s.name.trim().is_empty() && is_entry_status_active(s)
                    }
                    let preferred_auth = pending_provision
                        .as_ref()
                        .map_or(ColabAuthMode::OAuth2, |p| p.auth_mode);
                    let secondary_auth = match preferred_auth {
                        ColabAuthMode::OAuth2 => ColabAuthMode::Adc,
                        ColabAuthMode::Adc => ColabAuthMode::OAuth2,
                    };
                    let pending_bin_override = pending_provision
                        .as_ref()
                        .map(|p| p.colab_binary.trim())
                        .filter(|b| !b.is_empty() && Path::new(b).exists());
                    let pending_ep = pending_provision
                        .as_ref()
                        .and_then(|p| p.endpoint.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());

                    let mut active_auth = preferred_auth;
                    let sessions_res = match cli_bridge::list_sessions(
                        pending_bin_override,
                        preferred_auth,
                        cfg_opt,
                    ) {
                        Ok(list)
                            if list.iter().any(|s| {
                                is_active_managed(s)
                                    || pending_ep.is_some_and(|ep| {
                                        s.endpoint.trim() == ep && is_entry_status_active(s)
                                    })
                            }) =>
                        {
                            Ok(list)
                        }
                        first_res => match cli_bridge::list_sessions(
                            pending_bin_override,
                            secondary_auth,
                            cfg_opt,
                        ) {
                            Ok(list)
                                if list.iter().any(|s| {
                                    is_active_managed(s)
                                        || pending_ep.is_some_and(|ep| {
                                            s.endpoint.trim() == ep && is_entry_status_active(s)
                                        })
                                }) =>
                            {
                                active_auth = secondary_auth;
                                Ok(list)
                            }
                            Ok(second_list) => match first_res {
                                Ok(first_list) => Ok(first_list),
                                Err(_) => {
                                    active_auth = secondary_auth;
                                    Ok(second_list)
                                }
                            },
                            Err(_) => first_res,
                        },
                    };

                    let mut managed_names: Vec<String> = Vec::new();
                    let mut inactive_names: Vec<String> = Vec::new();
                    let mut tracked_endpoints: Vec<String> = Vec::new();
                    if let Ok(sessions) = &sessions_res {
                        for entry in sessions {
                            if is_active_managed(entry) {
                                if !managed_names.iter().any(|n| n == &entry.name) {
                                    managed_names.push(entry.name.clone());
                                }
                                let ep = entry.endpoint.trim();
                                if !ep.is_empty() {
                                    tracked_endpoints.push(ep.to_owned());
                                }
                            } else if !entry.is_orphan && !entry.name.trim().is_empty() {
                                inactive_names.push(entry.name.clone());
                            }
                        }
                    }
                    if config_exists {
                        for local_name in &local_names {
                            let marked_inactive = inactive_names.iter().any(|n| n == local_name);
                            if !marked_inactive && !managed_names.iter().any(|n| n == local_name) {
                                managed_names.push(local_name.clone());
                            }
                        }
                    }

                    let mut stopped_labels: Vec<String> = Vec::new();
                    let mut failures: Vec<String> = Vec::new();

                    if config_exists && !managed_names.is_empty() {
                        let alt_auth = match active_auth {
                            ColabAuthMode::OAuth2 => ColabAuthMode::Adc,
                            ColabAuthMode::Adc => ColabAuthMode::OAuth2,
                        };
                        for name in &managed_names {
                            let stop_res = match cli_bridge::stop_session(
                                pending_bin_override,
                                active_auth,
                                &config_path,
                                name,
                            ) {
                                Ok(out) => Ok(out),
                                Err(err)
                                    if sessions_res.is_err()
                                        && !is_session_already_gone_error(&err) =>
                                {
                                    match cli_bridge::stop_session(
                                        pending_bin_override,
                                        alt_auth,
                                        &config_path,
                                        name,
                                    ) {
                                        Ok(out) => {
                                            active_auth = alt_auth;
                                            Ok(out)
                                        }
                                        Err(_) => Err(err),
                                    }
                                }
                                Err(err) => Err(err),
                            };
                            match stop_res {
                                Ok(_) => stopped_labels.push(name.clone()),
                                Err(err) if is_session_already_gone_error(&err) => {
                                    stopped_labels.push(name.clone());
                                }
                                Err(err) => failures.push(format!("'{name}': {err}")),
                            }
                        }
                    }

                    // Only adopt-and-stop an endpoint explicitly recorded by ai-personas in
                    // private `pending_provision.json` (never sweep unrelated browser notebooks).
                    if let Some(ep) = pending_ep {
                        let already_covered = tracked_endpoints.iter().any(|t| t == ep);
                        let is_still_active = sessions_res.as_ref().map_or(true, |list| {
                            list.iter()
                                .any(|s| s.endpoint.trim() == ep && is_entry_status_active(s))
                        });
                        if !already_covered && is_still_active {
                            if let Some(parent) = config_path.parent() {
                                let _ = ensure_private_state_dir(parent);
                            }
                            const PENDING_CLEANUP_SESSION: &str = "colab-pending-cleanup";
                            match cli_bridge::adopt_orphan_session(
                                pending_bin_override,
                                active_auth,
                                &config_path,
                                PENDING_CLEANUP_SESSION,
                                ep,
                                None,
                            ) {
                                Ok(_) => match cli_bridge::stop_session(
                                    pending_bin_override,
                                    active_auth,
                                    &config_path,
                                    PENDING_CLEANUP_SESSION,
                                ) {
                                    Ok(_) => stopped_labels.push(ep.to_owned()),
                                    Err(err) if is_session_already_gone_error(&err) => {
                                        stopped_labels.push(ep.to_owned());
                                    }
                                    Err(err) => {
                                        failures.push(format!("'{ep}': {err}"));
                                    }
                                },
                                Err(err) if is_session_already_gone_error(&err) => {
                                    stopped_labels.push(ep.to_owned());
                                }
                                Err(err) => {
                                    failures.push(format!("'{ep}': {err}"));
                                }
                            }
                        }
                    }

                    if !failures.is_empty() {
                        return Err(format!(
                            "Failed terminating orphaned managed Colab session(s): {}",
                            failures.join("; ")
                        ));
                    }
                    remove_pending_provision();
                    if !stopped_labels.is_empty() {
                        return Ok(ColabStopOutcome {
                            stopped: true,
                            remote_vm_stopped: true,
                            message: format!(
                                "Terminated active remote Colab session(s): {}.",
                                stopped_labels.join(", ")
                            ),
                        });
                    }
                }
            }
        }
        return Ok(ColabStopOutcome {
            stopped: false,
            remote_vm_stopped: false,
            message: "No managed Google Colab session is currently active.".into(),
        });
    };

    let stopped_bridge = stop_bridge_pid(state.bridge_pid, state.bridge_kind);
    remove_server_key();

    if stop_remote_vm {
        let bin_override = (!state.colab_binary.trim().is_empty()
            && Path::new(&state.colab_binary).exists())
        .then_some(state.colab_binary.as_str());
        let config_path = if state.colab_config_path.trim().is_empty() {
            super::sessions_config_path()
                .ok_or("Could not resolve Colab CLI sessions config path.")?
        } else {
            PathBuf::from(&state.colab_config_path)
        };
        let cleanup_staging_siblings = |primary_name: &str| {
            if !config_path.exists() {
                return;
            }
            let stem = strip_staging_session_suffix(primary_name);
            let candidates = [
                stem.to_owned(),
                build_staged_session_name(stem, "-next"),
                build_staged_session_name(stem, "-upgrade"),
                build_staged_session_name(stem, "-next2"),
            ];
            for local_name in read_local_colab_session_names(&config_path) {
                if local_name != primary_name && candidates.iter().any(|c| c == &local_name) {
                    let _ = cli_bridge::stop_session(
                        bin_override,
                        state.auth_mode,
                        &config_path,
                        &local_name,
                    );
                }
            }
        };
        match cli_bridge::stop_session(
            bin_override,
            state.auth_mode,
            &config_path,
            &state.colab_session_name,
        ) {
            Ok(_) => {
                cleanup_staging_siblings(&state.colab_session_name);
                remove_pending_provision();
                remove_colab_state();
                Ok(ColabStopOutcome {
                    stopped: true,
                    remote_vm_stopped: true,
                    message: format!(
                        "Stopped local Colab bridge{} and terminated remote Colab session '{}'.",
                        if stopped_bridge { "" } else { " (already exited)" },
                        state.colab_session_name
                    ),
                })
            }
            Err(err) if is_session_already_gone_error(&err) => {
                cleanup_staging_siblings(&state.colab_session_name);
                remove_pending_provision();
                remove_colab_state();
                Ok(ColabStopOutcome {
                    stopped: stopped_bridge,
                    remote_vm_stopped: true,
                    message: format!(
                        "Stopped local Colab bridge{}; remote Colab session '{}' was already stopped or expired.",
                        if stopped_bridge { "" } else { " (already exited)" },
                        state.colab_session_name
                    ),
                })
            }
            Err(err) => {
                state.bridge_pid = 0;
                state.status = "stop_failed".into();
                let _ = save_colab_state(&state);
                Err(format!(
                    "Stopped local Colab bridge, but failed terminating remote Colab session '{}': {err}",
                    state.colab_session_name
                ))
            }
        }
    } else {
        remove_colab_state();
        Ok(ColabStopOutcome {
            stopped: stopped_bridge,
            remote_vm_stopped: false,
            message: format!(
                "Stopped local Colab bridge{} for session '{}' (remote Colab VM kept alive).",
                if stopped_bridge { "" } else { " (already exited)" },
                state.colab_session_name
            ),
        })
    }
}

/// Stop the managed local Colab bridge cleanly (and terminate the remote Colab VM
/// when `stop_remote_vm` is `true`) while holding the cross-process lock, returning
/// structured stop outcome details.
pub fn stop_colab_session_detailed(stop_remote_vm: bool) -> Result<ColabStopOutcome, String> {
    let signalled = cancel_in_flight_colab_boot();
    let timeout = if signalled {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(10)
    };
    let _lock = CrossProcessLock::acquire_blocking(Some(timeout))?;
    stop_colab_session_locked(stop_remote_vm)
}

/// Stop the managed local Colab bridge cleanly (and terminate the remote Colab VM
/// when `stop_remote_vm` is `true`) while holding the cross-process lock.
pub fn stop_colab_session(stop_remote_vm: bool) -> Result<String, String> {
    stop_colab_session_detailed(stop_remote_vm).map(|outcome| outcome.message)
}

/// Update `auto_stop_on_exit` in `session.json` if a managed Colab session
/// owned by the current process exists, while holding the cross-process lock.
pub fn update_live_auto_stop_on_exit(auto_stop_on_exit: bool) {
    let Ok(_lock) = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(5))) else {
        return;
    };
    let Some(mut state) = load_colab_state() else {
        return;
    };
    if state.owner_pid != Some(std::process::id()) {
        return;
    }
    if state.auto_stop_on_exit != auto_stop_on_exit {
        state.auto_stop_on_exit = auto_stop_on_exit;
        let _ = save_colab_state(&state);
    }
}

/// Stop the managed Colab bridge (and remote VM if `auto_stop_on_exit` is `true`)
/// ONLY when `session.json` records `owner_pid == Some(pid)`, preserving CLI
/// background sessions owned by another process.
pub fn stop_if_owned_by_pid(pid: u32) -> Result<bool, String> {
    let signalled = if pid == std::process::id() {
        cancel_in_flight_colab_boot()
    } else {
        false
    };
    if !signalled {
        let Some(state) = load_colab_state() else {
            return Ok(false);
        };
        if state.owner_pid != Some(pid) {
            return Ok(false);
        }
    }
    let timeout = if signalled {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    let _lock = CrossProcessLock::acquire_blocking(Some(timeout))?;
    let Some(current) = load_colab_state() else {
        return Ok(false);
    };
    if current.owner_pid != Some(pid) {
        return Ok(false);
    }
    let stop_remote_vm = current.auto_stop_on_exit;
    let _ = stop_colab_session_locked(stop_remote_vm)?;
    Ok(true)
}

fn check_cancelled(cancel: &AtomicBool, action: &str) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err(format!("Cancelled {action}."))
    } else {
        Ok(())
    }
}

fn emit_progress<F: FnMut(ColabProgress)>(
    on_progress: &mut F,
    stage: &str,
    message: impl Into<String>,
    pct: Option<f32>,
    detail: Option<String>,
) {
    on_progress(ColabProgress {
        stage: stage.to_owned(),
        message: message.into(),
        pct,
        detail,
    });
}

async fn acquire_in_proc_lock(
    cancel: &Arc<AtomicBool>,
) -> Result<tokio::sync::MutexGuard<'static, ()>, String> {
    let lock = COLAB_OP_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled waiting for Colab CLI runtime lock.".into());
        }
        if let Ok(guard) = lock.try_lock() {
            return Ok(guard);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_blocking_cancellable<T, F>(
    cancel: &Arc<AtomicBool>,
    action: &str,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    check_cancelled(cancel, action)?;
    let mut handle = tokio::task::spawn_blocking(f);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            res = &mut handle => {
                check_cancelled(cancel, action)?;
                return res.map_err(|e| format!("Background task failed during {action}: {e}"))?;
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    return Err(format!("Cancelled {action}."));
                }
            }
        }
    }
}

/// Run a cancellable blocking closure (such as `cli_bridge::exec_python_cancellable`)
/// and wait for the subprocess kill/reap to complete before returning and releasing locks.
async fn run_cancellable_blocking_task<T, F>(
    cancel: &Arc<AtomicBool>,
    action: &str,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> Result<T, String> + Send + 'static,
{
    check_cancelled(cancel, action)?;
    let cancel_for_task = Arc::clone(cancel);
    let mut handle = tokio::task::spawn_blocking(move || f(cancel_for_task));
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cancel_seen_at: Option<Instant> = None;
    loop {
        tokio::select! {
            biased;
            res = &mut handle => {
                check_cancelled(cancel, action)?;
                return res.map_err(|e| format!("Background task failed during {action}: {e}"))?;
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    let seen = *cancel_seen_at.get_or_insert_with(Instant::now);
                    if seen.elapsed() >= Duration::from_secs(5) {
                        return Err(format!("Cancelled {action}."));
                    }
                }
            }
        }
    }
}

fn validate_session_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_COLAB_SESSION_NAME.to_owned());
    }
    if trimmed.len() > 64
        || trimmed.starts_with('-')
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.eq_ignore_ascii_case("colab")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "Invalid Colab session name '{trimmed}'. Use 1-64 ASCII alphanumeric characters, '-', '_', or '.' (no leading '-' or '.', no '..', and not 'colab')."
        ));
    }
    Ok(trimmed.to_owned())
}

fn is_entry_live_and_healthy(entry: &ColabSessionEntry) -> bool {
    if !is_entry_status_active(entry) {
        return false;
    }
    if let Some(status) = &entry.status {
        let lower = status.trim().to_ascii_lowercase();
        if lower.contains("error") || lower.contains("disconnect") {
            return false;
        }
    }
    true
}

fn infer_session_entry_accelerator(entry: &ColabSessionEntry) -> Option<(ColabAccelerator, bool)> {
    let entry_high = entry.shape.trim().to_ascii_uppercase().contains("HIGH");
    ColabAccelerator::ALL.into_iter().find_map(|accel| {
        let hm = entry_high && accel.supports_high_mem();
        session_matches_request(entry, accel, hm, true).then_some((accel, hm))
    })
}

fn accelerator_tier_rank(accel: ColabAccelerator, high_mem: bool) -> u8 {
    let hm = high_mem && accel.supports_high_mem();
    match (accel, hm) {
        (ColabAccelerator::Cpu, false) => 0,
        (ColabAccelerator::Cpu, true) => 1,
        (ColabAccelerator::T4, false) => 2,
        (ColabAccelerator::T4, true) => 3,
        (ColabAccelerator::TpuV5e1, _) => 4,
        (ColabAccelerator::L4, _) => 5,
        (ColabAccelerator::TpuV6e1, _) => 6,
        (ColabAccelerator::A100, false) => 7,
        (ColabAccelerator::A100, true) => 8,
        (ColabAccelerator::G4, _) => 9,
        (ColabAccelerator::H100, _) => 10,
    }
}

fn strip_staging_session_suffix(name: &str) -> &str {
    for suffix in ["-upgrade", "-next2", "-next"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            if !stem.is_empty() {
                return stem;
            }
        }
    }
    name
}

fn build_staged_session_name(stem: &str, suffix: &str) -> String {
    let max_stem = 48usize.saturating_sub(suffix.len());
    let clipped_owned: String = stem.chars().take(max_stem).collect();
    let trimmed = clipped_owned.trim_end_matches(['-', '.']);
    let safe_stem = if trimmed.is_empty() { "ai" } else { trimmed };
    let candidate = format!("{safe_stem}{suffix}");
    if candidate.len() <= 48 && validate_session_name(&candidate).is_ok() {
        candidate
    } else {
        format!("ai-personas{suffix}")
    }
}

fn session_name_matches(state_name: &str, req_name: &str) -> bool {
    if state_name == req_name {
        return true;
    }
    let stem = strip_staging_session_suffix(req_name);
    state_name == stem
        || state_name == build_staged_session_name(stem, "-next")
        || state_name == build_staged_session_name(stem, "-upgrade")
        || state_name == build_staged_session_name(stem, "-next2")
}

fn choose_staging_session_name(
    req_session_name: &str,
    existing_sessions: &[ColabSessionEntry],
    keep_alive_name: &str,
) -> String {
    let stem = strip_staging_session_suffix(req_session_name);
    let mut candidates = vec![
        build_staged_session_name(stem, "-next"),
        build_staged_session_name(stem, "-upgrade"),
    ];
    if stem.len() <= 48 && validate_session_name(stem).is_ok() {
        candidates.push(stem.to_owned());
    }
    candidates.push(build_staged_session_name(stem, "-next2"));

    for cand in candidates {
        if cand != keep_alive_name && !existing_sessions.iter().any(|s| s.name == cand) {
            return cand;
        }
    }
    let fallback = build_staged_session_name(stem, "-upgrade");
    if fallback == keep_alive_name {
        build_staged_session_name(stem, "-next2")
    } else {
        fallback
    }
}

fn session_matches_request(
    entry: &ColabSessionEntry,
    accelerator: ColabAccelerator,
    high_mem: bool,
    allow_orphan: bool,
) -> bool {
    if entry.is_orphan && !allow_orphan {
        return false;
    }
    if let Some(status) = &entry.status {
        let lower = status.trim().to_ascii_lowercase();
        if lower.contains("stop")
            || lower.contains("term")
            || lower.contains("dead")
            || lower.contains("error")
            || lower.contains("disconnect")
            || lower.contains("expired")
        {
            return false;
        }
    }

    let entry_var = entry.variant.trim().to_ascii_uppercase();
    if !entry_var.is_empty() {
        let var_ok = match accelerator {
            ColabAccelerator::Cpu => entry_var == "DEFAULT" || entry_var == "CPU",
            a if a.is_tpu() => entry_var == "TPU",
            _ => entry_var == "GPU",
        };
        if !var_ok {
            return false;
        }
    }

    let norm_hw = |s: &str| -> String {
        s.trim()
            .to_ascii_uppercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect()
    };
    let entry_hw = norm_hw(&entry.hardware);
    let req_hw = norm_hw(accelerator.colab_name());
    let hw_ok = if accelerator.is_cpu() {
        entry_hw.is_empty() || entry_hw == "CPU" || entry_hw == "NONE" || entry_hw == "DEFAULT"
    } else if entry_hw.is_empty() {
        false
    } else if entry_hw == req_hw {
        true
    } else {
        let upper_raw = entry.hardware.trim().to_ascii_uppercase();
        let tokens: Vec<&str> = upper_raw
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        let token_exact = tokens.iter().any(|&tok| tok == req_hw.as_str())
            || tokens
                .windows(2)
                .any(|pair| format!("{}{}", pair[0], pair[1]) == req_hw);
        let suffix_ok = entry_hw.strip_suffix(&req_hw).is_some_and(|prefix| {
            prefix
                .as_bytes()
                .last()
                .is_none_or(|b| !b.is_ascii_digit())
        });
        let prefix_ok = entry_hw.strip_prefix(&req_hw).is_some_and(|suffix| {
            suffix
                .as_bytes()
                .first()
                .is_none_or(|b| !b.is_ascii_digit())
        });
        token_exact || suffix_ok || prefix_ok
    };
    if !hw_ok {
        return false;
    }

    if accelerator.supports_high_mem() {
        let entry_shape = entry.shape.trim().to_ascii_uppercase();
        let entry_high = entry_shape.contains("HIGH");
        if entry_high != high_mem {
            return false;
        }
    }

    true
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_bytes = prefix.as_bytes();
    let s_bytes = s.as_bytes();
    if s_bytes.len() >= prefix_bytes.len()
        && s_bytes[..prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes)
    {
        Some(&s[prefix_bytes.len()..])
    } else {
        None
    }
}

fn looks_like_hf_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    [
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
    ]
    .iter()
    .any(|prefix| strip_ascii_prefix_ci(trimmed, prefix).is_some())
}

fn normalize_hf_repo_input(raw: &str) -> (String, Option<String>) {
    let mut s = raw.trim();
    let mut had_hf_prefix = false;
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
        if let Some(rest) = strip_ascii_prefix_ci(s, prefix) {
            s = rest.trim_start_matches('/');
            had_hf_prefix = true;
            break;
        }
    }
    if !had_hf_prefix && !s.contains('/') {
        return (s.to_owned(), None);
    }
    let (repo, quant) = parse_hf_selector_quant(s);
    (repo.to_owned(), quant.map(ToOwned::to_owned))
}

fn quant_matches(requested: &str, actual: &str) -> bool {
    let norm = |s: &str| s.trim().to_ascii_uppercase().replace('-', "_");
    let r = norm(requested);
    let a = norm(actual);
    !r.is_empty() && r == a
}

fn quant_token_in_filename(filename: &str, req_q: &str) -> bool {
    let norm_q = req_q.trim().to_ascii_uppercase().replace('-', "_");
    if norm_q.is_empty() {
        return false;
    }
    let norm_f = filename.to_ascii_uppercase().replace('-', "_");
    let q_len = norm_q.len();

    norm_f.match_indices(&norm_q).any(|(start, _)| {
        let end = start + q_len;

        if let Some(prev) = filename.get(..start).and_then(|s| s.chars().next_back()) {
            if prev.is_alphanumeric() {
                return false;
            }
            if !norm_q.starts_with("UD_") && norm_f[..start].ends_with("UD_") {
                let ud_prefix = &norm_f[..start - 3];
                if ud_prefix
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric())
                {
                    return false;
                }
            }
        }

        if let Some(next) = filename.get(end..).and_then(|s| s.chars().next()) {
            if next.is_alphanumeric() || next == '_' {
                return false;
            }
            if next == '-' {
                let tail = &norm_f[end + 1..];
                let next_seg = tail
                    .split(|c: char| !c.is_alphanumeric())
                    .next()
                    .unwrap_or("");
                if matches!(
                    next_seg,
                    "S" | "M" | "L" | "XS" | "XL" | "XXS" | "NL" | "K" | "MOE" | "0" | "1" | "4"
                        | "8"
                ) {
                    return false;
                }
            }
        }

        true
    })
}

fn state_matches_requested_quant(state: &ManagedColabState, req_q: &str) -> bool {
    if let Some(state_q) = normalize_hf_repo_input(&state.model_id).1 {
        return quant_matches(req_q, &state_q);
    }
    state
        .hf_file
        .as_deref()
        .is_some_and(|sf| quant_token_in_filename(sf, req_q))
}

fn find_matching_preset(
    model_id: &str,
    hf_repo: Option<&str>,
) -> Option<ColabPresetModel> {
    let presets = merge_colab_presets(&[]);
    let trimmed_id = model_id.trim();
    let (norm_id, _) = normalize_hf_repo_input(trimmed_id);
    let norm_repo = hf_repo
        .map(normalize_hf_repo_input)
        .map(|(r, _)| r)
        .filter(|s| !s.is_empty());
    presets.into_iter().find(|p| {
        if let Some(ref repo) = norm_repo {
            p.hf_repo.eq_ignore_ascii_case(repo)
        } else {
            !trimmed_id.is_empty()
                && (p.model_id.eq_ignore_ascii_case(trimmed_id)
                    || p.hf_repo.eq_ignore_ascii_case(trimmed_id)
                    || p.hf_repo.eq_ignore_ascii_case(&norm_id)
                    || p.display_name.eq_ignore_ascii_case(trimmed_id))
        }
    })
}

fn strip_ollama_prefix(raw: &str) -> (&str, bool) {
    let trimmed = raw.trim();
    if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ollama:"))
    {
        (trimmed[7..].trim(), true)
    } else {
        (trimmed, false)
    }
}

fn is_non_ollama_hf_repo(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || strip_ollama_prefix(trimmed).1 {
        return false;
    }
    let (norm_repo, _) = normalize_hf_repo_input(trimmed);
    validate_hf_repo(&norm_repo).is_ok()
}

fn request_has_ollama_hint(
    model_id: &str,
    explicit_repo: Option<&str>,
    explicit_file: Option<&str>,
) -> bool {
    if strip_ollama_prefix(model_id).1 || explicit_repo.is_some_and(|r| strip_ollama_prefix(r).1) {
        return true;
    }
    if explicit_file.is_some() || explicit_repo.is_some_and(is_non_ollama_hf_repo) {
        return false;
    }
    super::accelerators::looks_like_ollama_tag(model_id)
        || explicit_repo.is_some_and(super::accelerators::looks_like_ollama_tag)
}

fn ollama_model_id_matches(served: &str, expected: &str) -> bool {
    if served.eq_ignore_ascii_case(expected) {
        return true;
    }
    if !expected.contains(':') && served.eq_ignore_ascii_case(&format!("{expected}:latest")) {
        return true;
    }
    if expected.len() >= 7
        && expected.as_bytes()[expected.len() - 7..].eq_ignore_ascii_case(b":latest")
    {
        let base = &expected[..expected.len() - 7];
        if served.eq_ignore_ascii_case(base) {
            return true;
        }
    }
    false
}

fn served_models_match(
    served_models: &[String],
    expected_model_id: &str,
    engine: ColabServingEngine,
) -> bool {
    let expected = expected_model_id.trim();
    if served_models.is_empty() || expected.is_empty() {
        return false;
    }
    served_models.iter().any(|id| {
        if id == expected {
            true
        } else if engine == ColabServingEngine::Ollama {
            ollama_model_id_matches(id, expected)
        } else {
            false
        }
    })
}

struct ResolvedColabLaunch {
    engine: ColabServingEngine,
    model_id: String,
    hf_repo: String,
    hf_file: Option<String>,
    hf_extra_files: Vec<String>,
    sha256: Option<String>,
    ctx_size: u32,
    parallel_slots: u32,
    resolved_preset: Option<ColabPresetModel>,
    resolved_local_spec: Option<LocalModelSpec>,
}

fn compute_colab_ctx_and_slots(
    accelerator: ColabAccelerator,
    high_mem: bool,
    engine: ColabServingEngine,
    local_spec: Option<&LocalModelSpec>,
    preset: Option<&ColabPresetModel>,
) -> (u32, u32) {
    let synthetic_hw = accelerator.synthetic_hardware_profile(high_mem);
    let uses_host_ram = accelerator.is_cpu()
        || (matches!(
            engine,
            ColabServingEngine::LlamaServer | ColabServingEngine::Ollama
        ) && accelerator.is_tpu());
    let effective_mem_gb = if uses_host_ram {
        accelerator.system_ram_gb(high_mem)
    } else {
        accelerator.usable_accelerator_memory_gb(high_mem)
    };

    // Enable parallel slots scaled to available VRAM/RAM while preserving at least
    // 24K-32K context per slot so multi-persona 30K-token prompts never truncate.
    // Remote llama-server runs with `--cont-batching --kv-unified` (one shared q8_0 KV pool
    // across all slots), so extra GPU slots add negligible KV VRAM overhead.
    let parallel_slots: u32 = if engine == ColabServingEngine::LlamaServer {
        if !uses_host_ram {
            if effective_mem_gb >= 64.0 {
                6
            } else if effective_mem_gb >= 36.0 {
                5
            } else if effective_mem_gb >= 22.0 {
                4
            } else if effective_mem_gb >= 14.5 {
                // Colab T4 reports 15.0 GiB post-ECC usable VRAM; unlock 2 unified-KV slots.
                2
            } else {
                1
            }
        } else if effective_mem_gb >= 48.0 {
            2
        } else {
            1
        }
    } else if (matches!(engine, ColabServingEngine::Vllm | ColabServingEngine::Sglang)
        || (engine == ColabServingEngine::Auto && accelerator.is_gpu()))
        && !uses_host_ram
    {
        // vLLM PagedAttention and SGLang RadixAttention batch high concurrency
        // across shared system prompts cleanly on Colab GPUs.
        if effective_mem_gb >= 64.0 {
            12
        } else if effective_mem_gb >= 38.0 {
            8
        } else if effective_mem_gb >= 20.0 {
            6
        } else {
            4
        }
    } else if matches!(
        engine,
        ColabServingEngine::VllmTpu | ColabServingEngine::SglangJax
    ) || (engine == ColabServingEngine::Auto && accelerator.is_tpu())
    {
        match accelerator {
            ColabAccelerator::TpuV6e1 => 4,
            ColabAccelerator::TpuV5e1 => 2,
            _ => 2,
        }
    } else if effective_mem_gb >= 64.0 && !uses_host_ram {
        4
    } else if effective_mem_gb >= 36.0 && !uses_host_ram {
        3
    } else if effective_mem_gb >= 14.5 {
        2
    } else {
        1
    };

    if let Some(spec) = local_spec {
        let est = synthetic_hw.estimate_spec(spec);
        let max_model_ctx = spec.context_length.clamp(2_048, 131_072);
        let min_desired = 16_384u32.min(max_model_ctx);
        let desired_per_slot = est
            .recommended_ctx_size
            .max(32_768u32.min(max_model_ctx))
            .clamp(min_desired, max_model_ctx.min(65_536));

        if engine == ColabServingEngine::LlamaServer {
            let raw_weights_gb = spec.size_gb();
            let weights_gb = if raw_weights_gb > 0.1 {
                raw_weights_gb
            } else {
                (spec.total_params_b * 0.65).max(4.5)
            };
            let headroom_ratio = if uses_host_ram { 0.72 } else { 0.88 };
            let usable_gb = (effective_mem_gb * headroom_ratio - weights_gb * 1.10 - 0.6).max(0.5);
            let f16_bpt = if spec.kv_bytes_per_token_f16 > 0 {
                f64::from(spec.kv_bytes_per_token_f16)
            } else {
                crate::local_llm::hardware::estimate_fallback_kv_bytes_per_token_f16(
                    spec.total_params_b,
                    spec.active_params_b,
                )
            };
            // Remote llama-server runs q8_0 KV cache (on GPU and CPU) with
            // `--cont-batching --kv-unified`, sharing one unified KV pool across all
            // `--parallel` slots.
            let q8_bpt = f16_bpt * (34.0 / 64.0);
            let max_tokens = ((usable_gb * 1_073_741_824.0) / q8_bpt.max(1024.0)) as u64;
            let pool_cap: u64 = if uses_host_ram {
                65_536
            } else if effective_mem_gb >= 64.0 {
                196_608
            } else if effective_mem_gb >= 36.0 {
                163_840
            } else if effective_mem_gb >= 22.0 {
                131_072
            } else {
                65_536
            };
            let max_rounded = (((max_tokens / 4096) * 4096).min(pool_cap)) as u32;
            let min_slot_ctx = 8_192u32.min(max_model_ctx);
            // Even with `--kv-unified`, concurrent active sequences share the pool.
            // Require >=24K tokens per concurrent slot (or >=96K unified pool for up to 4
            // slots on >=22 GB GPUs) so multi-persona prompts batch cleanly without eviction.
            let min_parallel_per_slot = 24_576u32.min(max_model_ctx);

            for slots in (2..=parallel_slots).rev() {
                let min_pool_needed = min_parallel_per_slot.saturating_mul(slots);
                let unified_min = 96_000u32.min(max_model_ctx.saturating_mul(slots));
                let t4_unified_min = 40_960u32.min(max_model_ctx.saturating_mul(2));
                let t4_unified_ok = !uses_host_ram
                    && effective_mem_gb >= 14.5
                    && slots == 2
                    && max_rounded >= t4_unified_min;
                let unified_gpu_ok = (!uses_host_ram
                    && effective_mem_gb >= 22.0
                    && slots <= 4
                    && max_rounded >= unified_min)
                    || t4_unified_ok;
                if max_rounded >= min_pool_needed || unified_gpu_ok {
                    let desired_pool = desired_per_slot
                        .saturating_mul(slots)
                        .min(pool_cap as u32);
                    let pool = max_rounded.min(desired_pool);
                    let required_unified = if t4_unified_ok {
                        t4_unified_min
                    } else {
                        unified_min
                    };
                    if pool >= min_pool_needed || (unified_gpu_ok && pool >= required_unified) {
                        return (pool, slots);
                    }
                }
            }
            let mut single_ctx = desired_per_slot
                .min(max_rounded.max(min_slot_ctx))
                .clamp(2_048, max_model_ctx);
            // When a large GGUF (e.g., 18.6 GB Qwen3-30B-A3B MoE) barely fits inside pure GPU VRAM
            // (e.g., L4 24GB) leaving <48K KV headroom, allow hybrid GPU+host-RAM (`--fit on`)
            // on VMs with >=32 GB RAM (Colab L4 = 53 GB, A100 = 83.5 GB) so llama-server spills
            // just a few layers to host RAM while serving a full 48K-64K context window instead
            // of starving below ~32K and tripping HTTP 400 context-limit errors.
            if !uses_host_ram && single_ctx < 49_152 && max_model_ctx >= 49_152 {
                let sys_ram_gb = accelerator.system_ram_gb(high_mem);
                if sys_ram_gb >= 32.0 {
                    let hybrid_usable_gb =
                        (effective_mem_gb * 0.90 + sys_ram_gb * 0.60 - weights_gb * 1.08 - 1.5)
                            .max(0.5);
                    let hybrid_tokens =
                        ((hybrid_usable_gb * 1_073_741_824.0) / q8_bpt.max(1024.0)) as u64;
                    let hybrid_rounded = (((hybrid_tokens / 4096) * 4096).min(65_536)) as u32;
                    if hybrid_rounded >= 49_152 {
                        single_ctx = hybrid_rounded.min(max_model_ctx);
                        return (single_ctx, parallel_slots.clamp(1, 2));
                    }
                }
            }
            return (single_ctx, 1);
        }

        let mut ctx_size = desired_per_slot.clamp(min_desired, 32_768u32.min(max_model_ctx));
        if engine == ColabServingEngine::Ollama && parallel_slots > 1 {
            let per_slot = (ctx_size / parallel_slots).max(2_048);
            let rounded = (per_slot / 4_096) * 4_096;
            ctx_size = rounded
                .max(8_192u32.min(max_model_ctx))
                .min(32_768u32.min(max_model_ctx));
        }
        return (ctx_size, parallel_slots);
    }

    // Non-GGUF / vLLM / SGLang / vLLM-TPU / SGLang-JAX / Ollama defaults scaled to
    // usable accelerator memory and real KV cache headroom.
    let model_size = preset.map_or(8.0, |p| p.size_gb).max(1.0);
    let params_b = preset.map_or(7.0, |p| p.params_b);
    let active_params_b = preset.map_or(0.0, |p| p.active_params_b);
    let kv_bpt = crate::local_llm::hardware::estimate_fallback_kv_bytes_per_token_f16(
        params_b,
        active_params_b,
    );
    let runtime_overhead_gb = if accelerator.is_tpu() { 2.0 } else { 1.5 };
    let kv_headroom_gb =
        (effective_mem_gb * 0.90 - model_size * 1.08 - runtime_overhead_gb).max(0.25);
    let max_kv_tokens = ((kv_headroom_gb * 1_073_741_824.0) / kv_bpt.max(1024.0)) as u64;
    let kv_fit_ctx = (((max_kv_tokens / 4_096) * 4_096).clamp(4_096, 65_536)) as u32;

    let mut ctx_size: u32 = if matches!(
        engine,
        ColabServingEngine::VllmTpu | ColabServingEngine::SglangJax
    ) {
        let tpu_cap: u32 = if accelerator == ColabAccelerator::TpuV6e1 {
            32_768
        } else if preset
            .is_some_and(|p| p.min_memory_gb > effective_mem_gb * 0.85 || p.size_gb > 12.0)
        {
            24_576
        } else {
            32_768
        };
        kv_fit_ctx.min(tpu_cap)
    } else if engine.is_vllm_or_sglang() {
        let tier_cap: u32 = if effective_mem_gb >= 64.0 {
            if model_size <= 25.0 {
                65_536
            } else {
                32_768
            }
        } else if effective_mem_gb >= 36.0 {
            32_768
        } else if effective_mem_gb >= 20.0 {
            24_576
        } else if effective_mem_gb >= 13.0 {
            16_384
        } else {
            8_192
        };
        kv_fit_ctx.min(tier_cap)
    } else if effective_mem_gb >= 64.0 {
        if model_size <= 25.0 {
            65_536
        } else {
            32_768
        }
    } else if effective_mem_gb >= 36.0 {
        32_768
    } else if effective_mem_gb >= 20.0 {
        24_576
    } else if effective_mem_gb >= 13.0 {
        16_384
    } else {
        8_192
    };

    if engine.is_vllm_or_sglang() {
        if let Some(p) = preset {
            if p.context_length >= 2_048 {
                ctx_size = ctx_size.min(p.context_length);
            }
        }
    }

    // Ollama multiplies OLLAMA_NUM_PARALLEL * OLLAMA_CONTEXT_LENGTH for KV allocation;
    // scale and cap per-slot context conservatively so parallel slots never explode KV RAM.
    if engine == ColabServingEngine::Ollama {
        if parallel_slots > 1 {
            let per_slot = (ctx_size / parallel_slots).max(8_192);
            let rounded = (per_slot / 4_096) * 4_096;
            ctx_size = rounded.max(8_192).min(32_768);
        } else {
            ctx_size = ctx_size.min(32_768);
        }
    }

    (ctx_size, parallel_slots)
}

async fn resolve_colab_launch<F: FnMut(ColabProgress)>(
    req: &ColabStartRequest,
    high_mem: bool,
    on_progress: &mut F,
    cancel: &Arc<AtomicBool>,
) -> Result<ResolvedColabLaunch, String> {
    check_cancelled(cancel, "resolving Colab model configuration")?;

    let trimmed_model_id = req.model_id.trim();
    let explicit_repo = req
        .hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_file = req
        .hf_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let is_ollama_hint = request_has_ollama_hint(trimmed_model_id, explicit_repo, explicit_file);

    let (norm_model_repo, model_requested_quant) = normalize_hf_repo_input(trimmed_model_id);
    let norm_explicit = explicit_repo.map(normalize_hf_repo_input);
    let norm_explicit_repo = norm_explicit
        .as_ref()
        .map(|(r, _)| r.as_str())
        .filter(|s| !s.is_empty());
    let explicit_requested_quant = norm_explicit.as_ref().and_then(|(_, q)| q.as_deref());
    let requested_quant = explicit_requested_quant.or(model_requested_quant.as_deref());

    let curated_gguf = if is_ollama_hint {
        None
    } else {
        let candidate = if let Some(exp_repo) = norm_explicit_repo {
            find_curated_model(exp_repo)
                .or_else(|| find_curated_model(trimmed_model_id))
                .filter(|c| c.hf_repo.eq_ignore_ascii_case(exp_repo))
        } else {
            find_curated_model(trimmed_model_id).or_else(|| {
                (!norm_model_repo.is_empty() && norm_model_repo != trimmed_model_id)
                    .then(|| find_curated_model(&norm_model_repo))
                    .flatten()
            })
        };
        candidate.filter(|c| {
            requested_quant.is_none_or(|q| quant_matches(q, &c.quant))
                && explicit_file.is_none_or(|f| c.hf_file.eq_ignore_ascii_case(f))
        })
    };
    let preset_match = if is_ollama_hint {
        None
    } else {
        find_matching_preset(trimmed_model_id, norm_explicit_repo)
    };

    let has_gguf_hint = explicit_file.is_some_and(|f| f.to_ascii_lowercase().ends_with(".gguf"))
        || curated_gguf.is_some()
        || super::accelerators::looks_like_gguf_selector(trimmed_model_id)
        || explicit_repo.is_some_and(super::accelerators::looks_like_gguf_selector);

    let engine_probe_id = if is_ollama_hint {
        if super::accelerators::looks_like_ollama_tag(trimmed_model_id) {
            trimmed_model_id
        } else {
            explicit_repo.unwrap_or(trimmed_model_id)
        }
    } else if super::accelerators::looks_like_ollama_tag(trimmed_model_id) {
        explicit_repo.unwrap_or("")
    } else {
        trimmed_model_id
    };

    let resolved_engine = if req.engine == ColabServingEngine::Auto {
        if is_ollama_hint {
            ColabServingEngine::Ollama
        } else if req.accelerator.is_tpu() {
            ColabServingEngine::Auto.resolve(req.accelerator, has_gguf_hint, engine_probe_id)
        } else if let Some(preset) = preset_match.as_ref().filter(|_| {
            explicit_file.is_none() && curated_gguf.is_none() && !has_gguf_hint
        }) {
            preset
                .recommended_engine
                .resolve(req.accelerator, preset.hf_file.is_some(), &preset.model_id)
        } else {
            ColabServingEngine::Auto.resolve(req.accelerator, has_gguf_hint, engine_probe_id)
        }
    } else {
        if !req.engine.supports_accelerator(req.accelerator) {
            return Err(format!(
                "Serving engine {} does not support Google Colab {}.",
                req.engine.label(),
                req.accelerator.display_label(high_mem)
            ));
        }
        req.engine
            .resolve(req.accelerator, has_gguf_hint, engine_probe_id)
    };

    match resolved_engine {
        ColabServingEngine::LlamaServer => {
            let mut matched_curated_via_model_id = false;
            let resolved_spec: LocalModelSpec = if let Some(file) = explicit_file {
                validate_hf_file(file)?;
                let repo_owned = if let Some(repo) = norm_explicit_repo {
                    validate_hf_repo(repo)?;
                    repo.to_owned()
                } else if !norm_model_repo.is_empty() {
                    if let Err(err) = validate_hf_repo(&norm_model_repo) {
                        if let Some(cur) = find_curated_model(trimmed_model_id) {
                            cur.hf_repo
                        } else {
                            return Err(err);
                        }
                    } else {
                        norm_model_repo.clone()
                    }
                } else {
                    return Err(format!(
                        "Explicit GGUF file '{file}' requires a Hugging Face repository (--hf-repo or owner/repo in --model)."
                    ));
                };
                if let Some(cur) = curated_gguf.filter(|c| {
                    c.hf_repo.eq_ignore_ascii_case(&repo_owned)
                        && c.hf_file.eq_ignore_ascii_case(file)
                }) {
                    matched_curated_via_model_id = !trimmed_model_id.is_empty()
                        && find_curated_model(trimmed_model_id).is_some();
                    cur
                } else {
                    let custom_id = (!trimmed_model_id.is_empty()
                        && !looks_like_hf_url(trimmed_model_id))
                    .then_some(trimmed_model_id);
                    LocalModelSpec::custom_hf(
                        custom_id,
                        &repo_owned,
                        file,
                        "Google Colab custom GGUF model",
                    )
                }
            } else if let Some(cur) = curated_gguf {
                matched_curated_via_model_id =
                    !trimmed_model_id.is_empty() && find_curated_model(trimmed_model_id).is_some();
                cur
            } else if trimmed_model_id.is_empty() && norm_explicit_repo.is_none() {
                let ranked = rank_models_for_colab(req.accelerator, high_mem, &[]);
                ranked
                    .into_iter()
                    .find(|m| m.estimate.fit.runnable())
                    .map(|m| m.spec)
                    .ok_or_else(|| {
                        format!(
                            "No curated GGUF model fits on {}. Specify --model or --hf-repo explicitly.",
                            req.accelerator.display_label(high_mem)
                        )
                    })?
            } else {
                let raw_selector = explicit_repo.unwrap_or(trimmed_model_id);
                let repo_candidate = norm_explicit_repo.unwrap_or(norm_model_repo.as_str());
                validate_hf_repo(repo_candidate).map_err(|e| {
                    format!(
                        "Could not resolve GGUF model '{raw_selector}' in curated catalog or Hugging Face ({e})."
                    )
                })?;
                emit_progress(
                    on_progress,
                    "model_resolve",
                    format!("Inspecting Hugging Face GGUF files in {repo_candidate}…"),
                    Some(0.14),
                    None,
                );
                let specs = inspect_huggingface_repo(repo_candidate).await?;
                check_cancelled(cancel, "resolving Hugging Face GGUF model")?;
                select_repo_quant(&specs, requested_quant).ok_or_else(|| {
                    if let Some(q) = requested_quant {
                        format!(
                            "No matching GGUF file for quantization '{q}' found in Hugging Face repository '{repo_candidate}'. Pass --hf-file or omit :{q} to use the recommended quantization."
                        )
                    } else {
                        format!(
                            "No matching GGUF file found in Hugging Face repository '{repo_candidate}'. Pass --hf-file or choose --engine vllm for safetensors repositories."
                        )
                    }
                })?
            };

            let model_id = if trimmed_model_id.is_empty()
                || matched_curated_via_model_id
                || looks_like_hf_url(trimmed_model_id)
            {
                resolved_spec.model_id.clone()
            } else {
                trimmed_model_id.to_owned()
            };
            let (ctx_size, parallel_slots) = compute_colab_ctx_and_slots(
                req.accelerator,
                high_mem,
                resolved_engine,
                Some(&resolved_spec),
                None,
            );

            Ok(ResolvedColabLaunch {
                engine: resolved_engine,
                model_id,
                hf_repo: resolved_spec.hf_repo.clone(),
                hf_file: Some(resolved_spec.hf_file.clone()),
                hf_extra_files: resolved_spec.hf_extra_files.clone(),
                sha256: resolved_spec.sha256.clone(),
                ctx_size,
                parallel_slots,
                resolved_preset: None,
                resolved_local_spec: Some(resolved_spec),
            })
        }

        ColabServingEngine::Vllm
        | ColabServingEngine::Sglang
        | ColabServingEngine::VllmTpu
        | ColabServingEngine::SglangJax => {
            if let Some(f) = explicit_file {
                validate_hf_file(f)?;
            }
            let (model_id, hf_repo, hf_file, mut chosen_preset) = if let Some(preset) = preset_match {
                if let Some(exp_repo) = norm_explicit_repo {
                    if !preset.hf_repo.eq_ignore_ascii_case(exp_repo) {
                        validate_hf_repo(exp_repo)?;
                        let id =
                            if trimmed_model_id.is_empty() || looks_like_hf_url(trimmed_model_id) {
                                exp_repo.to_owned()
                            } else {
                                trimmed_model_id.to_owned()
                            };
                        (
                            id,
                            exp_repo.to_owned(),
                            explicit_file.map(ToOwned::to_owned),
                            None,
                        )
                    } else {
                        let id =
                            if trimmed_model_id.is_empty() || looks_like_hf_url(trimmed_model_id) {
                                preset.model_id.clone()
                            } else {
                                trimmed_model_id.to_owned()
                            };
                        let file = explicit_file
                            .map(ToOwned::to_owned)
                            .or_else(|| preset.hf_file.clone());
                        (id, preset.hf_repo.clone(), file, Some(preset))
                    }
                } else {
                    let id = if trimmed_model_id.is_empty() || looks_like_hf_url(trimmed_model_id) {
                        preset.model_id.clone()
                    } else {
                        trimmed_model_id.to_owned()
                    };
                    let file = explicit_file
                        .map(ToOwned::to_owned)
                        .or_else(|| preset.hf_file.clone());
                    (id, preset.hf_repo.clone(), file, Some(preset))
                }
            } else if let Some(repo) = norm_explicit_repo {
                validate_hf_repo(repo)?;
                let id = if trimmed_model_id.is_empty() || looks_like_hf_url(trimmed_model_id) {
                    repo.to_owned()
                } else {
                    trimmed_model_id.to_owned()
                };
                (
                    id,
                    repo.to_owned(),
                    explicit_file.map(ToOwned::to_owned),
                    None,
                )
            } else if !trimmed_model_id.is_empty() {
                validate_hf_repo(&norm_model_repo).map_err(|_| {
                    format!(
                        "{} requires a Hugging Face model repository (owner/repo) or a curated Colab preset; got '{trimmed_model_id}'.",
                        resolved_engine.label()
                    )
                })?;
                let id = if looks_like_hf_url(trimmed_model_id) {
                    norm_model_repo.clone()
                } else {
                    trimmed_model_id.to_owned()
                };
                (
                    id,
                    norm_model_repo,
                    explicit_file.map(ToOwned::to_owned),
                    None,
                )
            } else {
                let preset =
                    default_preset_for_accelerator(req.accelerator, high_mem, resolved_engine)
                        .ok_or_else(|| {
                            format!(
                                "No default {} preset available for {}. Specify --model / --hf-repo.",
                                resolved_engine.label(),
                                req.accelerator.display_label(high_mem)
                            )
                        })?;
                (
                    preset.model_id.clone(),
                    preset.hf_repo.clone(),
                    preset.hf_file.clone(),
                    Some(preset),
                )
            };

            let mut inspected_fp8 = false;
            if chosen_preset.is_none() && hf_file.is_none() {
                emit_progress(
                    on_progress,
                    "model_resolve",
                    format!("Inspecting Hugging Face safetensors metadata for {hf_repo}…"),
                    Some(0.14),
                    None,
                );
                match inspect_huggingface_safetensors_repo(&hf_repo).await {
                    Ok(spec) => {
                        check_cancelled(cancel, "resolving Hugging Face safetensors model")?;
                        inspected_fp8 = spec.supports_fp8;
                        let dynamic_preset = preset_from_hf_safetensors(&spec);
                        if spec.gated && !has_effective_hf_token() {
                            emit_progress(
                                on_progress,
                                "model_resolve",
                                format!(
                                    "Detected gated Hugging Face model {hf_repo} ({}, ~{:.1} GB); ensure HF_TOKEN is configured if download requires auth.",
                                    spec.quant, spec.size_gb
                                ),
                                Some(0.15),
                                None,
                            );
                        }
                        chosen_preset = Some(dynamic_preset);
                    }
                    Err(inspect_err) => {
                        check_cancelled(cancel, "resolving Hugging Face safetensors model")?;
                        emit_progress(
                            on_progress,
                            "model_resolve",
                            format!(
                                "Could not inspect Hugging Face safetensors metadata for {hf_repo}; continuing with default sizing…"
                            ),
                            Some(0.15),
                            Some(inspect_err),
                        );
                    }
                }
            }

            if (inspected_fp8
                || super::accelerators::model_looks_fp8(
                    &hf_repo,
                    chosen_preset.as_ref().map(|p| p.quant.as_str()),
                ))
                && !req.accelerator.supports_fp8()
            {
                return Err(format!(
                    "Model '{hf_repo}' uses FP8 quantization, which is not supported on Google Colab {}. Choose a BF16 or GGUF model (via llama-server), or switch to an FP8-capable accelerator (L4, G4, A100, H100, or Cloud TPU v6e-1).",
                    req.accelerator.display_label(high_mem)
                ));
            }

            let (ctx_size, parallel_slots) = compute_colab_ctx_and_slots(
                req.accelerator,
                high_mem,
                resolved_engine,
                None,
                chosen_preset.as_ref(),
            );

            Ok(ResolvedColabLaunch {
                engine: resolved_engine,
                model_id,
                hf_repo,
                hf_file,
                hf_extra_files: Vec::new(),
                sha256: None,
                ctx_size,
                parallel_slots,
                resolved_preset: chosen_preset,
                resolved_local_spec: None,
            })
        }

        ColabServingEngine::Ollama => {
            let (stripped_model, _) = strip_ollama_prefix(trimmed_model_id);
            let stripped_repo = explicit_repo
                .map(|r| strip_ollama_prefix(r).0)
                .filter(|s| !s.is_empty());
            let model_id = if !stripped_model.is_empty() {
                stripped_model.to_owned()
            } else if let Some(repo) = stripped_repo {
                repo.to_owned()
            } else {
                "qwen2.5:7b".to_owned()
            };
            let hf_repo = stripped_repo
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| model_id.clone());
            let (ctx_size, parallel_slots) = compute_colab_ctx_and_slots(
                req.accelerator,
                high_mem,
                resolved_engine,
                None,
                None,
            );
            Ok(ResolvedColabLaunch {
                engine: resolved_engine,
                model_id,
                hf_repo,
                hf_file: explicit_file.map(ToOwned::to_owned),
                hf_extra_files: Vec::new(),
                sha256: None,
                ctx_size,
                parallel_slots,
                resolved_preset: None,
                resolved_local_spec: None,
            })
        }

        ColabServingEngine::Auto => Err("Internal error: ColabServingEngine::resolve returned Auto.".into()),
    }
}

async fn wait_for_port_available(
    port: u16,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled starting Colab loopback bridge.".into());
        }
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                drop(listener);
                return Ok(());
            }
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => {
                return Err(format!(
                    "Port 127.0.0.1:{port} is already in use by another process ({e}). Stop the conflicting process or choose a different Colab bridge port."
                ));
            }
        }
    }
}

fn open_bridge_log(
    log_path: &Path,
    append_log: bool,
    banner: Option<&str>,
) -> Result<File, String> {
    if let Some(parent) = log_path.parent() {
        ensure_private_state_dir(parent)?;
    }
    if let Ok(link_meta) = fs::symlink_metadata(log_path) {
        if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
            return Err(format!(
                "Refusing unsafe bridge log path {}",
                log_path.display()
            ));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if append_log {
        opts.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(log_path)
        .map_err(|e| format!("Failed opening bridge log {}: {e}", log_path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed inspecting bridge log {}: {e}", log_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Refusing non-regular bridge log {}",
            log_path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "Refusing bridge log {} owned by another user.",
                log_path.display()
            ));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed setting 0600 permissions on bridge log: {e}"))?;
    }
    if !append_log {
        file.set_len(0)
            .map_err(|e| format!("Failed truncating bridge log {}: {e}", log_path.display()))?;
    }
    if let Some(line) = banner {
        let _ = writeln!(file, "\n=== {line} ===");
    }
    Ok(file)
}

fn read_log_tail_scrubbed(path: &Path, max_lines: usize, secret: &str) -> String {
    const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;
    if let Ok(link_meta) = fs::symlink_metadata(path) {
        if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
            return "(bridge log unavailable)".into();
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(mut file) = opts.open(path) else {
        return "(no bridge log output)".into();
    };
    let Ok(meta) = file.metadata() else {
        return "(no bridge log output)".into();
    };
    if !meta.is_file() {
        return "(bridge log unavailable)".into();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return "(bridge log unavailable)".into();
        }
    }
    let len = meta.len();
    if len > MAX_LOG_TAIL_BYTES {
        let _ = file.seek(SeekFrom::Start(len - MAX_LOG_TAIL_BYTES));
    }
    let mut buf = Vec::new();
    if file
        .take(MAX_LOG_TAIL_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return "(no bridge log output)".into();
    }
    let raw = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let tail = lines[start..].join("\n");
    let tail = if secret.is_empty() {
        tail
    } else {
        tail.replace(secret, "[REDACTED]")
    };
    // Strip Python Rich traceback frames / box-drawing so user-facing errors stay readable.
    let clean = super::cli_bridge::sanitize_colab_error_text(&tail);
    if clean.trim().is_empty() {
        "(no readable bridge log output)".into()
    } else {
        clean
    }
}

fn quote_proxy_command_arg(arg: &str) -> Result<String, String> {
    if arg.is_empty() {
        return Err("Refusing empty OpenSSH ProxyCommand argument.".into());
    }
    if arg.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(
            "Refusing OpenSSH ProxyCommand argument containing control characters.".into(),
        );
    }
    #[cfg(windows)]
    {
        if arg
            .bytes()
            .any(|b| matches!(b, b'"' | b'%' | b'!' | b'&' | b'|' | b'<' | b'>' | b'^'))
        {
            return Err(
                "OpenSSH ProxyCommand argument contains characters unsafe for Windows cmd.exe."
                    .into(),
            );
        }
        let is_safe_bare = arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'\\')
        });
        if is_safe_bare {
            return Ok(arg.to_owned());
        }
        let trailing_bs = arg.bytes().rev().take_while(|&b| b == b'\\').count();
        let mut quoted = String::with_capacity(arg.len() + trailing_bs + 2);
        quoted.push('"');
        quoted.push_str(arg);
        for _ in 0..trailing_bs {
            quoted.push('\\');
        }
        quoted.push('"');
        Ok(quoted)
    }
    #[cfg(not(windows))]
    {
        let is_safe_bare = arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@')
        });
        if is_safe_bare {
            return Ok(arg.to_owned());
        }
        Ok(format!("'{}'", arg.replace('\'', "'\\''")))
    }
}

fn configure_detached_process(cmd: &mut Command) {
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
}

#[allow(clippy::too_many_arguments)]
fn spawn_ssh_tunnel(
    colab_bin: &Path,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    ssh_key: &Path,
    local_port: u16,
    remote_port: u16,
    log_path: &Path,
) -> Result<Child, String> {
    let colab_bin_abs = absolutize_path(colab_bin)?;
    let config_path_abs = absolutize_path(config_path)?;
    let ssh_key_abs = absolutize_path(ssh_key)?;

    let colab_bin_str = colab_bin_abs
        .to_str()
        .ok_or("Colab CLI binary path is not valid UTF-8 for OpenSSH ProxyCommand.")?;
    let config_path_str = config_path_abs
        .to_str()
        .ok_or("Colab sessions config path is not valid UTF-8 for OpenSSH ProxyCommand.")?;
    let ssh_key_str = ssh_key_abs
        .to_str()
        .ok_or("Colab SSH key path is not valid UTF-8 for OpenSSH ProxyCommand.")?;

    let env_prefix = super::cli_bridge::proxy_command_env_prefix();
    let proxy_cmd = format!(
        "{env_prefix}{} --auth {} --config {} ssh --proxy-mode -s {} -i {}",
        quote_proxy_command_arg(colab_bin_str)?,
        quote_proxy_command_arg(auth_mode.cli_value())?,
        quote_proxy_command_arg(config_path_str)?,
        quote_proxy_command_arg(session_name)?,
        quote_proxy_command_arg(ssh_key_str)?,
    );
    // OpenSSH runs percent_expand() on ProxyCommand before executing via the shell.
    let escaped_proxy_cmd = proxy_cmd.replace('%', "%%");

    let log_file = open_bridge_log(log_path, false, Some("OpenSSH tunnel launch"))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning bridge log handle: {e}"))?;

    let null_path = if cfg!(windows) { "NUL" } else { "/dev/null" };

    let ssh_bin = super::cli_bridge::find_openssh_binary("ssh")
        .ok_or_else(|| "OpenSSH client (`ssh`) binary not found.".to_owned())?;
    let mut cmd = Command::new(ssh_bin);
    #[cfg(unix)]
    {
        cmd.env("SHELL", "/bin/sh");
    }
    cmd.arg("-F")
        .arg(null_path)
        .arg("-N")
        .arg("-L")
        .arg(format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}"))
        .arg("-i")
        .arg(&ssh_key_abs)
        .arg("-o")
        .arg(format!("ProxyCommand={escaped_proxy_cmd}"))
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .arg("-o")
        .arg("StrictHostKeyChecking=no")
        .arg("-o")
        .arg(format!("UserKnownHostsFile={null_path}"))
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ControlPath=none")
        .arg("-o")
        .arg("IdentitiesOnly=yes")
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=30")
        .arg("-o")
        .arg("ServerAliveInterval=20")
        .arg("-o")
        .arg("ServerAliveCountMax=3")
        .arg("-o")
        .arg("TCPKeepAlive=yes")
        .arg("-o")
        .arg("LogLevel=ERROR")
        .arg("root@colab-runtime")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    super::cli_bridge::apply_bridge_subprocess_env(&mut cmd);
    configure_detached_process(&mut cmd);

    cmd.spawn()
        .map_err(|e| format!("Failed launching OpenSSH tunnel: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn spawn_kernel_proxy(
    colab_python: &Path,
    colab_bin: &Path,
    proxy_script: &Path,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    local_key_path: &Path,
    local_port: u16,
    remote_port: u16,
    max_kernels: u32,
    default_model: &str,
    log_path: &Path,
    append_log: bool,
    fresh_kernel: bool,
    parent_pid: Option<u32>,
) -> Result<Child, String> {
    let banner = if append_log {
        Some("Jupyter kernel proxy fallback launch")
    } else {
        Some("Jupyter kernel proxy launch")
    };
    let log_file = open_bridge_log(log_path, append_log, banner)?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning bridge log handle: {e}"))?;

    let mut cmd = Command::new(colab_python);
    cmd.arg(proxy_script)
        .arg("--listen-host")
        .arg("127.0.0.1")
        .arg("--listen-port")
        .arg(local_port.to_string())
        .arg("--remote-port")
        .arg(remote_port.to_string())
        .arg("--session")
        .arg(session_name)
        .arg("--config")
        .arg(config_path)
        .arg("--auth")
        .arg(auth_mode.cli_value())
        .arg("--local-key-file")
        .arg(local_key_path)
        .arg("--remote-key-file")
        .arg(remote_server::REMOTE_KEY_FILE)
        .arg("--max-kernels")
        .arg(max_kernels.clamp(2, 12).to_string())
        .arg("--max-streams-per-kernel")
        .arg("16")
        .arg("--idle-timeout")
        .arg("900")
        .arg("--exec-timeout")
        .arg("1860")
        .arg("--colab-bin")
        .arg(colab_bin);
    if let Some(ppid) = parent_pid {
        cmd.arg("--parent-pid").arg(ppid.to_string());
    }
    if !default_model.trim().is_empty() {
        cmd.arg("--default-model").arg(default_model.trim());
    }
    if fresh_kernel {
        cmd.arg("--fresh-kernel");
    }
    super::cli_bridge::apply_bridge_subprocess_env(&mut cmd);
    cmd.env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    configure_detached_process(&mut cmd);

    cmd.spawn()
        .map_err(|e| format!("Failed launching Colab kernel proxy: {e}"))
}

enum ModelsCheckOutcome {
    Ready(Vec<String>),
    Unauthorized(u16),
    NotReady(String),
}

async fn check_authenticated_models(
    client: &reqwest::Client,
    models_url: &str,
    api_key: &str,
) -> ModelsCheckOutcome {
    match client.get(models_url).bearer_auth(api_key).send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(arr) = val["data"].as_array() {
                        let ids: Vec<String> = arr
                            .iter()
                            .filter_map(|item| {
                                item["id"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .collect();
                        if ids.is_empty() {
                            return ModelsCheckOutcome::NotReady(
                                "/v1/models returned empty model list".into(),
                            );
                        }
                        return ModelsCheckOutcome::Ready(ids);
                    }
                    return ModelsCheckOutcome::NotReady(
                        "/v1/models response missing data array".into(),
                    );
                }
                return ModelsCheckOutcome::NotReady("Invalid JSON from /v1/models".into());
            }
            ModelsCheckOutcome::NotReady("Failed reading /v1/models response body".into())
        }
        Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => {
            ModelsCheckOutcome::Unauthorized(resp.status().as_u16())
        }
        Ok(resp) => {
            ModelsCheckOutcome::NotReady(format!("/v1/models returned HTTP {}", resp.status().as_u16()))
        }
        Err(e) => ModelsCheckOutcome::NotReady(format!("/v1/models request failed: {e}")),
    }
}

fn engine_fallback_compatible(
    requested: ColabServingEngine,
    actual: ColabServingEngine,
    fallback_note: Option<&str>,
) -> bool {
    matches!(
        (requested, actual),
        (ColabServingEngine::Sglang, ColabServingEngine::Vllm)
            | (ColabServingEngine::SglangJax, ColabServingEngine::VllmTpu)
    ) && fallback_note.is_some_and(|n| {
        let low = n.to_ascii_lowercase();
        low.contains("sglang") && low.contains("fell back")
    })
}

pub fn managed_state_matches_request(state: &ManagedColabState, req: &ColabStartRequest) -> bool {
    let Ok(session_name) = validate_session_name(&req.session_name) else {
        return false;
    };
    let high_mem = req.high_mem && req.accelerator.supports_high_mem();
    let port = if req.port == 0 {
        DEFAULT_COLAB_CLI_PORT
    } else {
        req.port
    };
    let accel_matches = state.accelerator == req.accelerator && state.high_mem == high_mem;
    if !state.auth_enabled
        || state.port != port
        || !accel_matches
        || !session_name_matches(&state.colab_session_name, &session_name)
        || state.auth_mode != req.auth_mode
    {
        return false;
    }
    let engine_matches = req.engine == ColabServingEngine::Auto
        || state.engine == req.engine
        || engine_fallback_compatible(req.engine, state.engine, state.fallback_note.as_deref());
    if !engine_matches {
        return false;
    }

    let req_model = req.model_id.trim();
    let raw_repo = req
        .hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_file = req
        .hf_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let is_ollama_hint = request_has_ollama_hint(req_model, raw_repo, raw_file);
    if is_ollama_hint
        && req.engine == ColabServingEngine::Auto
        && ColabServingEngine::Ollama.supports_accelerator(req.accelerator)
        && state.engine != ColabServingEngine::Ollama
    {
        return false;
    }

    let (stripped_model, _) = strip_ollama_prefix(req_model);
    let (norm_model_repo, model_requested_quant) =
        if state.engine == ColabServingEngine::Ollama || is_ollama_hint {
            (stripped_model.to_owned(), None)
        } else {
            normalize_hf_repo_input(req_model)
        };
    let norm_req_repo = raw_repo.map(|r| {
        if state.engine == ColabServingEngine::Ollama || is_ollama_hint {
            (strip_ollama_prefix(r).0.to_owned(), None)
        } else {
            normalize_hf_repo_input(r)
        }
    });
    let cmp_repo = norm_req_repo
        .as_ref()
        .map(|(r, _)| r.as_str())
        .filter(|s| !s.is_empty());
    let requested_quant = norm_req_repo
        .as_ref()
        .and_then(|(_, q)| q.as_deref())
        .or(model_requested_quant.as_deref());

    if !is_ollama_hint && req.engine == ColabServingEngine::Auto {
        if state.engine == ColabServingEngine::Ollama {
            return false;
        }
        let has_gguf_hint = raw_file.is_some_and(|f| f.to_ascii_lowercase().ends_with(".gguf"))
            || super::accelerators::looks_like_gguf_selector(req_model)
            || raw_repo.is_some_and(super::accelerators::looks_like_gguf_selector);
        if has_gguf_hint && state.engine != ColabServingEngine::LlamaServer {
            return false;
        }
    }

    if let Some(repo) = cmp_repo {
        if !state.hf_repo.eq_ignore_ascii_case(repo) {
            return false;
        }
    }
    if let Some(file) = raw_file {
        if !state
            .hf_file
            .as_deref()
            .is_some_and(|sf| sf.eq_ignore_ascii_case(file))
        {
            return false;
        }
    }
    if state.engine == ColabServingEngine::LlamaServer {
        if let Some(req_q) = requested_quant {
            if !state_matches_requested_quant(state, req_q) {
                return false;
            }
        }
    }

    if req_model.is_empty() {
        let Some(repo) = cmp_repo else {
            return false;
        };
        if state.engine == ColabServingEngine::LlamaServer
            && requested_quant.is_none()
            && raw_file.is_none()
        {
            if let Some(cur) =
                find_curated_model(repo).filter(|c| c.hf_repo.eq_ignore_ascii_case(repo))
            {
                let file_matches = state
                    .hf_file
                    .as_deref()
                    .is_some_and(|sf| sf.eq_ignore_ascii_case(&cur.hf_file));
                return (state.model_id.eq_ignore_ascii_case(&cur.model_id)
                    && (state.hf_file.is_none() || file_matches))
                    || file_matches;
            }
        }
        return true;
    }

    if state.engine == ColabServingEngine::Ollama {
        let cmp_model = if stripped_model.is_empty() {
            "qwen2.5:7b"
        } else {
            stripped_model
        };
        return state.model_id.eq_ignore_ascii_case(cmp_model)
            || ollama_model_id_matches(&state.model_id, cmp_model);
    }

    if state.engine == ColabServingEngine::LlamaServer {
        let cur_from_model = find_curated_model(req_model).or_else(|| {
            (!norm_model_repo.is_empty() && norm_model_repo != req_model)
                .then(|| find_curated_model(&norm_model_repo))
                .flatten()
        });
        let cur_match = if let Some(exp_repo) = cmp_repo {
            find_curated_model(exp_repo)
                .or_else(|| cur_from_model.clone())
                .filter(|c| c.hf_repo.eq_ignore_ascii_case(exp_repo))
        } else {
            cur_from_model.clone()
        };
        if let Some(cur) = cur_match {
            let repo_ok = cmp_repo.is_none_or(|r| cur.hf_repo.eq_ignore_ascii_case(r));
            let quant_ok = requested_quant.is_none_or(|q| quant_matches(q, &cur.quant));
            let file_ok = raw_file.is_none_or(|f| cur.hf_file.eq_ignore_ascii_case(f));
            if repo_ok && quant_ok && file_ok {
                let state_repo_matches = state.hf_repo.eq_ignore_ascii_case(&cur.hf_repo);
                let file_matches = state_repo_matches
                    && state
                        .hf_file
                        .as_deref()
                        .is_some_and(|sf| sf.eq_ignore_ascii_case(&cur.hf_file));
                let id_matches_cur = state.model_id.eq_ignore_ascii_case(&cur.model_id)
                    && (state.hf_repo.is_empty() || state_repo_matches);
                let model_identifies_cur = cur_from_model
                    .as_ref()
                    .is_some_and(|cm| cm.model_id.eq_ignore_ascii_case(&cur.model_id));
                if model_identifies_cur {
                    return (id_matches_cur && (state.hf_file.is_none() || file_matches))
                        || file_matches;
                }
                return state.model_id.eq_ignore_ascii_case(req_model)
                    && state_repo_matches
                    && (state.hf_file.is_none() || file_matches);
            }
        }
    }

    if state.model_id.eq_ignore_ascii_case(req_model) {
        return true;
    }
    if !norm_model_repo.is_empty()
        && model_requested_quant.is_none()
        && state.model_id.eq_ignore_ascii_case(&norm_model_repo)
    {
        return true;
    }
    if state.engine == ColabServingEngine::LlamaServer {
        if cmp_repo.is_some() && raw_file.is_some() {
            return true;
        }
        if !norm_model_repo.is_empty() && state.hf_repo.eq_ignore_ascii_case(&norm_model_repo) {
            return true;
        }
    }
    if state.engine.is_vllm_or_sglang()
        && !norm_model_repo.is_empty()
        && state.hf_repo.eq_ignore_ascii_case(&norm_model_repo)
    {
        return true;
    }
    if let Some(preset) = find_matching_preset(req_model, cmp_repo) {
        if state.model_id.eq_ignore_ascii_case(&preset.model_id)
            && state.hf_repo.eq_ignore_ascii_case(&preset.hf_repo)
        {
            return true;
        }
    }
    false
}

fn parse_params_b_from_name(raw: &str) -> Option<f64> {
    let lower = raw.to_ascii_lowercase();
    let mut best: Option<f64> = None;
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        let Some(num_str) = tok.strip_suffix('b') else {
            continue;
        };
        if num_str.is_empty() || !num_str.chars().all(|c| c.is_ascii_digit() || c == '.') {
            continue;
        }
        if let Ok(val) = num_str.parse::<f64>() {
            if (0.4..=2000.0).contains(&val) {
                best = Some(best.map_or(val, |prev| prev.max(val)));
            }
        }
    }
    best
}

fn estimate_min_memory_gb_from_model_name(
    model_id: &str,
    hf_repo: &str,
    is_gguf: bool,
) -> f64 {
    let combined = format!("{model_id} {hf_repo}").to_ascii_lowercase();
    let Some(params_b) =
        parse_params_b_from_name(model_id).or_else(|| parse_params_b_from_name(hf_repo))
    else {
        return if is_gguf { 12.0 } else { 14.0 };
    };
    let gb_per_b = if combined.contains("nvfp4")
        || combined.contains("mxfp4")
        || combined.contains("fp4")
        || combined.contains("awq")
        || combined.contains("gptq")
        || combined.contains("int4")
        || combined.contains("4bit")
        || combined.contains("q4")
        || combined.contains("iq4")
    {
        0.65
    } else if combined.contains("fp8")
        || combined.contains("int8")
        || combined.contains("w8a8")
        || combined.contains("q8")
    {
        1.15
    } else if is_gguf {
        0.68
    } else {
        2.15
    };
    (params_b * gb_per_b + 2.0).max(6.0)
}

fn candidate_fits_launch(
    cand_accel: ColabAccelerator,
    cand_hm: bool,
    launch: &ResolvedColabLaunch,
) -> bool {
    match launch.engine {
        ColabServingEngine::Ollama | ColabServingEngine::Auto => {
            let est_gb =
                estimate_min_memory_gb_from_model_name(&launch.model_id, &launch.hf_repo, true);
            if cand_accel.is_cpu() {
                cand_accel.system_ram_gb(cand_hm) >= est_gb
            } else if cand_accel.is_gpu() {
                cand_accel.usable_accelerator_memory_gb(cand_hm)
                    + cand_accel.system_ram_gb(cand_hm) * 0.5
                    >= est_gb
            } else {
                cand_accel.usable_accelerator_memory_gb(cand_hm) >= est_gb
            }
        }
        ColabServingEngine::LlamaServer => {
            if let Some(spec) = launch
                .resolved_local_spec
                .as_ref()
                .cloned()
                .or_else(|| find_curated_model(&launch.model_id))
                .or_else(|| find_curated_model(&launch.hf_repo))
            {
                let mut hw = cand_accel.synthetic_hardware_profile(cand_hm);
                if cand_accel.is_tpu() {
                    hw.gpus.clear();
                    hw.total_vram_gb = 0.0;
                    hw.gpu_bandwidth_gb_s = 0.0;
                    hw.accelerator = crate::local_llm::AcceleratorKind::Cpu;
                }
                hw.estimate_spec(&spec).fit.runnable()
            } else {
                let est_gb =
                    estimate_min_memory_gb_from_model_name(&launch.model_id, &launch.hf_repo, true);
                if cand_accel.is_gpu() {
                    cand_accel.usable_accelerator_memory_gb(cand_hm) >= est_gb
                } else {
                    cand_accel.system_ram_gb(cand_hm) >= est_gb
                }
            }
        }
        ColabServingEngine::Vllm
        | ColabServingEngine::Sglang
        | ColabServingEngine::VllmTpu
        | ColabServingEngine::SglangJax => {
            if cand_accel.is_cpu() {
                return false;
            }
            let preset = launch
                .resolved_preset
                .as_ref()
                .cloned()
                .or_else(|| find_matching_preset(&launch.model_id, Some(&launch.hf_repo)));
            let quant_hint = preset.as_ref().map(|p| p.quant.as_str());
            if (super::accelerators::model_looks_fp8(&launch.hf_repo, quant_hint)
                || super::accelerators::model_looks_fp8(&launch.model_id, quant_hint))
                && !cand_accel.supports_fp8()
            {
                return false;
            }
            if (super::accelerators::model_looks_nvfp4(&launch.hf_repo)
                || super::accelerators::model_looks_nvfp4(&launch.model_id)
                || quant_hint.is_some_and(super::accelerators::model_looks_nvfp4))
                && !cand_accel.supports_nvfp4()
            {
                return false;
            }
            if (super::accelerators::model_looks_mxfp4(&launch.hf_repo)
                || super::accelerators::model_looks_mxfp4(&launch.model_id)
                || quant_hint.is_some_and(super::accelerators::model_looks_mxfp4))
                && !cand_accel.supports_mxfp4()
            {
                return false;
            }
            if let Some(preset) = preset {
                super::accelerators::preset_compatible_with_accelerator(&preset, cand_accel)
                    && cand_accel.accelerator_memory_gb(cand_hm) >= preset.min_memory_gb
            } else {
                let est_gb = estimate_min_memory_gb_from_model_name(
                    &launch.model_id,
                    &launch.hf_repo,
                    false,
                );
                cand_accel.usable_accelerator_memory_gb(cand_hm) >= est_gb
            }
        }
    }
}

fn request_for_fallback(
    req: &ColabStartRequest,
    accel: ColabAccelerator,
    high_mem: bool,
) -> ColabStartRequest {
    let mut adapted = req.clone();
    adapted.accelerator = accel;
    adapted.high_mem = high_mem && accel.supports_high_mem();
    adapted.allow_low_tier_fallback = req.allow_low_tier_fallback;
    if !adapted.engine.supports_accelerator(accel) {
        adapted.engine = match adapted.engine {
            ColabServingEngine::Sglang if accel.is_tpu() => ColabServingEngine::SglangJax,
            ColabServingEngine::SglangJax if accel.is_gpu() => ColabServingEngine::Sglang,
            ColabServingEngine::Vllm if accel.is_tpu() => ColabServingEngine::VllmTpu,
            ColabServingEngine::VllmTpu if accel.is_gpu() => ColabServingEngine::Vllm,
            _ => ColabServingEngine::Auto,
        };
    }
    adapted
}

fn format_strict_high_end_capacity_error(
    requested: ColabAccelerator,
    high_mem: bool,
    tried_labels: &[String],
    primary_err: &str,
    preserved_existing_vm: Option<&str>,
) -> String {
    let mut tried = vec![requested.short_label(high_mem).to_owned()];
    for label in tried_labels {
        if !tried.iter().any(|existing| existing == label) {
            tried.push(label.clone());
        }
    }
    let preserved_note = preserved_existing_vm
        .map(|info| format!(" Your existing {info} runtime was kept running untouched."))
        .unwrap_or_default();
    format!(
        "High-end Google Colab accelerators ({}) returned Colab CLI 503/capacity errors ({primary_err}).{preserved_note} \
        Strict High-End mode is enabled (T4/CPU downgrade blocked). You can: \
        (a) allocate the runtime in the Colab Web UI (https://colab.research.google.com/) — ai-personas will adopt it automatically in <2s; \
        (b) configure a GCP quota project for the Colab Public API (`colaboratory.googleapis.com`) to bypass legacy `/tun/m/assign` 503s; or \
        (c) disable Strict High-End mode (`allow_low_tier_fallback = true`) to allow T4/CPU fallback.",
        tried.join(", ")
    )
}

fn fallback_accel_display_name(accel: ColabAccelerator, high_mem: bool) -> &'static str {
    match accel {
        ColabAccelerator::TpuV6e1 => "TPU v6e-1",
        ColabAccelerator::TpuV5e1 => "TPU v5e-1",
        _ => accel.short_label(high_mem),
    }
}

fn format_accel_fallback_note(
    requested: ColabAccelerator,
    req_hm: bool,
    actual: ColabAccelerator,
    actual_hm: bool,
    primary_timed_out: bool,
    attached_existing: bool,
) -> String {
    let req_label = fallback_accel_display_name(requested, req_hm);
    let actual_label = actual.short_label(actual_hm);
    let reason = if primary_timed_out {
        if requested.is_tpu() {
            "timed out on Google Colab (capacity/cold-boot)"
        } else {
            "timed out on Google Colab (capacity)"
        }
    } else if requested.is_tpu() {
        "unavailable on Google Colab (capacity/cold-boot)"
    } else {
        "unavailable on Google Colab (capacity)"
    };
    let action = if attached_existing {
        "attached to active"
    } else {
        "fell back to"
    };
    format!("{req_label} {reason} · {action} {actual_label}")
}

async fn sleep_cancellable(
    duration: Duration,
    cancel: &AtomicBool,
    action: &str,
) -> Result<(), String> {
    check_cancelled(cancel, action)?;
    let sleep_fut = tokio::time::sleep(duration);
    tokio::pin!(sleep_fut);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            () = &mut sleep_fut => {
                check_cancelled(cancel, action)?;
                return Ok(());
            }
            _ = tick.tick() => {
                check_cancelled(cancel, action)?;
            }
        }
    }
}

async fn find_or_adopt_timed_out_assignment(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    target: (ColabAccelerator, bool),
    cancel: &Arc<AtomicBool>,
) -> Result<Option<String>, String> {
    let (accelerator, high_mem) = target;
    let bin_chk = bin_str.to_owned();
    let cfg_chk = config_path.to_path_buf();
    let post_sessions = run_blocking_cancellable(
        cancel,
        "checking for completed Colab assignment after timeout",
        move || {
            Ok(cli_bridge::list_sessions(
                Some(bin_chk.as_str()),
                auth_mode,
                Some(&cfg_chk),
            )
            .unwrap_or_default())
        },
    )
    .await?;

    if let Some(entry) = post_sessions
        .iter()
        .find(|s| s.name == session_name && session_matches_request(s, accelerator, high_mem, false))
    {
        return Ok(Some(entry.endpoint.clone()));
    }
    if let Some(orphan) = post_sessions.iter().find(|s| {
        s.is_orphan
            && !s.endpoint.trim().is_empty()
            && session_matches_request(s, accelerator, high_mem, true)
    }) {
        let bin_ad = bin_str.to_owned();
        let cfg_ad = config_path.to_path_buf();
        let sess_ad = session_name.to_owned();
        let ep_ad = orphan.endpoint.clone();
        match run_cancellable_blocking_task(
            cancel,
            "adopting timed-out Colab assignment",
            move |cancel_flag| {
                Ok(cli_bridge::adopt_orphan_session(
                    Some(bin_ad.as_str()),
                    auth_mode,
                    &cfg_ad,
                    &sess_ad,
                    &ep_ad,
                    Some(&cancel_flag),
                ))
            },
        )
        .await
        {
            Ok(Ok(ep)) => return Ok(Some(ep)),
            Ok(Err(_)) => check_cancelled(cancel, "adopting timed-out Colab assignment")?,
            Err(cancel_err) => return Err(cancel_err),
        }
    }
    Ok(None)
}

fn parse_remote_probe_alive(stdout: &str) -> Option<u32> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let alive = val["alive"].as_bool().unwrap_or(false);
            let model_match = val["model_match"].as_bool().unwrap_or(false);
            let key_match = val["key_match"].as_bool().unwrap_or(false);
            if alive && model_match && key_match {
                let pid = val["remote_pid"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&p| p > 0)
                    .unwrap_or(1);
                return Some(pid);
            }
            return None;
        }
    }
    None
}

fn primary_assign_budget(
    accel: ColabAccelerator,
    high_mem: bool,
    tpu_in_cooldown: bool,
    allow_low_tier_fallback: bool,
) -> cli_bridge::ColabAssignBudget {
    if accel.is_tpu() {
        cli_bridge::ColabAssignBudget {
            accelerator: accel,
            high_mem,
            req_timeout_secs: Some(tpu_assign_req_timeout_secs(accel, tpu_in_cooldown)),
            // Single-shot 150s POST paired with parallel GET /tun/m/assignments polling
            // avoids 8-minute double-240s Google GFE 502 waits while adopting allocated
            // TPUs within ~12s of boot even if the POST socket hangs.
            assign_retries: Some(0),
        }
    } else {
        cli_bridge::ColabAssignBudget {
            accelerator: accel,
            high_mem,
            req_timeout_secs: None,
            assign_retries: Some(if allow_low_tier_fallback { 1 } else { 2 }),
        }
    }
}

fn fallback_assign_budget(
    cand_accel: ColabAccelerator,
    cand_hm: bool,
    allow_low_tier_fallback: bool,
) -> cli_bridge::ColabAssignBudget {
    if cand_accel.is_tpu() {
        let in_cd = is_tpu_in_capacity_cooldown(cand_accel);
        cli_bridge::ColabAssignBudget {
            accelerator: cand_accel,
            high_mem: cand_hm,
            req_timeout_secs: Some(tpu_assign_req_timeout_secs(cand_accel, in_cd)),
            assign_retries: Some(0),
        }
    } else if cand_accel.is_high_end() {
        cli_bridge::ColabAssignBudget {
            accelerator: cand_accel,
            high_mem: cand_hm,
            req_timeout_secs: None,
            // When falling back across multiple high-end tiers (e.g. H100 -> G4 -> A100 -> L4),
            // each legacy Colab 503 already waits ~30s server-side. Keep 1 shot per fallback tier
            // in normal mode so L4 is reached in ~2m instead of ~7m; retry once in strict mode.
            assign_retries: Some(if allow_low_tier_fallback { 0 } else { 1 }),
        }
    } else {
        cli_bridge::ColabAssignBudget {
            accelerator: cand_accel,
            high_mem: cand_hm,
            req_timeout_secs: Some(60),
            assign_retries: Some(0),
        }
    }
}

/// Provisions a Colab session, adding parallel `GET /tun/m/assignments` polling for TPU
/// targets. Google's legacy `POST /tun/m/assign?variant=TPU` frequently keeps the HTTP
/// socket open (until GFE's 240s 502) even after the TPU slice has already been assigned.
/// Polling `list_sessions()` every 12s while `colab new --tpu` is in flight detects and
/// adopts the TPU immediately while keeping live elapsed progress visible in Studio.
#[allow(clippy::too_many_arguments)]
async fn create_session_with_tpu_parallel_poll<F>(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    budget: cli_bridge::ColabAssignBudget,
    existing_endpoints: &std::collections::HashSet<String>,
    stage_label: &str,
    progress_pct: f32,
    action_desc: &str,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut F,
) -> Result<Result<String, String>, String>
where
    F: FnMut(ColabProgress),
{
    if !budget.accelerator.is_tpu() && !budget.accelerator.is_gpu() {
        let bin_for_create = bin_str.to_owned();
        let cfg_for_create = config_path.to_path_buf();
        let sess_for_create = session_name.to_owned();
        return run_cancellable_blocking_task(cancel, action_desc, move |cancel_flag| {
            Ok(cli_bridge::create_session_with_budget(
                Some(bin_for_create.as_str()),
                auth_mode,
                &cfg_for_create,
                &sess_for_create,
                budget,
                Some(&cancel_flag),
            ))
        })
        .await;
    }

    struct ChildCancelOnDrop {
        child_cancel: Arc<AtomicBool>,
        poll_handle: Option<tokio::task::JoinHandle<Vec<ColabSessionEntry>>>,
    }
    impl Drop for ChildCancelOnDrop {
        fn drop(&mut self) {
            self.child_cancel.store(true, Ordering::Release);
            if let Some(ph) = self.poll_handle.take() {
                ph.abort();
            }
        }
    }

    check_cancelled(cancel, action_desc)?;
    let child_cancel = Arc::new(AtomicBool::new(false));
    let mut drop_guard = ChildCancelOnDrop {
        child_cancel: Arc::clone(&child_cancel),
        poll_handle: None,
    };
    let child_cancel_for_create = Arc::clone(&child_cancel);
    let bin_for_create = bin_str.to_owned();
    let cfg_for_create = config_path.to_path_buf();
    let sess_for_create = session_name.to_owned();
    let mut create_handle = tokio::task::spawn_blocking(move || {
        cli_bridge::create_session_with_budget(
            Some(bin_for_create.as_str()),
            auth_mode,
            &cfg_for_create,
            &sess_for_create,
            budget,
            Some(&child_cancel_for_create),
        )
    });

    let started = Instant::now();
    let mut last_poll_at: Option<Instant> = None;
    let mut last_progress_secs: u64 = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut user_cancel_seen_at: Option<Instant> = None;

    loop {
        let maybe_poll_done = if let Some(ref mut ph) = drop_guard.poll_handle {
            if ph.is_finished() {
                let finished = drop_guard.poll_handle.take().unwrap();
                Some(finished.await.unwrap_or_default())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(polled_sessions) = maybe_poll_done {
            if let Some(found) = polled_sessions.iter().find(|s| {
                let ep = s.endpoint.trim();
                !ep.is_empty()
                    && !existing_endpoints.contains(ep)
                    && session_matches_request(s, budget.accelerator, budget.high_mem, true)
            }) {
                let found_ep = found.endpoint.trim().to_owned();
                save_pending_provision(&PendingProvisionRecord {
                    session_name: session_name.to_owned(),
                    endpoint: Some(found_ep.clone()),
                    auth_mode,
                    colab_binary: bin_str.to_owned(),
                    started_unix: now_unix(),
                    owner_pid: Some(std::process::id()),
                });
                let elapsed_s = started.elapsed().as_secs();
                emit_progress(
                    on_progress,
                    stage_label,
                    format!(
                        "Colab {} runtime '{}' assigned after {elapsed_s}s; attaching…",
                        budget.accelerator.short_label(budget.high_mem),
                        found_ep
                    ),
                    Some((progress_pct + 0.04).min(0.33)),
                    None,
                );
                if found.name == session_name && !found.is_orphan {
                    child_cancel.store(true, Ordering::Release);
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut create_handle).await;
                    return Ok(Ok(found_ep));
                }
                let bin_ad = bin_str.to_owned();
                let cfg_ad = config_path.to_path_buf();
                let sess_ad = session_name.to_owned();
                let ep_ad = found_ep.clone();
                if let Ok(Ok(adopted_ep)) = run_cancellable_blocking_task(
                    cancel,
                    "adopting assigned Colab TPU session",
                    move |cancel_flag| {
                        Ok(cli_bridge::adopt_orphan_session(
                            Some(bin_ad.as_str()),
                            auth_mode,
                            &cfg_ad,
                            &sess_ad,
                            &ep_ad,
                            Some(&cancel_flag),
                        ))
                    },
                )
                .await
                {
                    child_cancel.store(true, Ordering::Release);
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut create_handle).await;
                    return Ok(Ok(adopted_ep));
                }
            }
        }

        tokio::select! {
            biased;
            res = &mut create_handle => {
                if let Some(ph) = drop_guard.poll_handle.take() {
                    ph.abort();
                }
                check_cancelled(cancel, action_desc)?;
                return res.map_err(|e| format!("Background task failed during {action_desc}: {e}"));
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    child_cancel.store(true, Ordering::Release);
                    if let Some(ph) = drop_guard.poll_handle.take() {
                        ph.abort();
                    }
                    let seen = *user_cancel_seen_at.get_or_insert_with(Instant::now);
                    if seen.elapsed() >= Duration::from_secs(5) {
                        return Err(format!("Cancelled {action_desc}."));
                    }
                    continue;
                }
                let elapsed_s = started.elapsed().as_secs();
                if elapsed_s >= last_progress_secs + 10 {
                    last_progress_secs = elapsed_s;
                    let timeout_s = budget.req_timeout_secs.unwrap_or(150);
                    emit_progress(
                        on_progress,
                        stage_label,
                        format!(
                            "Provisioning Google Colab {} runtime '{}'… ({elapsed_s}s / {timeout_s}s — polling Colab assignments)",
                            budget.accelerator.short_label(budget.high_mem),
                            session_name
                        ),
                        Some(progress_pct),
                        None,
                    );
                }
                if elapsed_s >= 4
                    && drop_guard.poll_handle.is_none()
                    && last_poll_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(6))
                {
                    last_poll_at = Some(Instant::now());
                    let bin_poll = bin_str.to_owned();
                    let cfg_poll = config_path.to_path_buf();
                    drop_guard.poll_handle = Some(tokio::task::spawn_blocking(move || {
                        cli_bridge::list_sessions(
                            Some(bin_poll.as_str()),
                            auth_mode,
                            Some(&cfg_poll),
                        )
                        .unwrap_or_default()
                    }));
                }
            }
        }
    }
}

async fn stop_colab_session_by_name_cancellable(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    target_session_name: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<Result<String, String>, String> {
    let bin_for_stop = bin_str.to_owned();
    let cfg_for_stop = config_path.to_path_buf();
    let sess_for_stop = target_session_name.to_owned();
    run_cancellable_blocking_task(
        cancel,
        "stopping Colab session",
        move |cancel_flag| {
            check_cancelled(&cancel_flag, "stopping Colab session")?;
            Ok(cli_bridge::stop_session(
                Some(bin_for_stop.as_str()),
                auth_mode,
                &cfg_for_stop,
                &sess_for_stop,
            ))
        },
    )
    .await
}

async fn cleanup_partial_staging_session(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    staging_name: &str,
    keep_alive_name: Option<&str>,
) {
    if keep_alive_name == Some(staging_name) {
        return;
    }
    let local_names = read_local_colab_session_names(config_path);
    if !local_names.iter().any(|n| n == staging_name) {
        return;
    }
    let bin_clean = bin_str.to_owned();
    let cfg_clean = config_path.to_path_buf();
    let sess_clean = staging_name.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = cli_bridge::stop_session(
            Some(bin_clean.as_str()),
            auth_mode,
            &cfg_clean,
            &sess_clean,
        );
    })
    .await;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct InFlightBootKey {
    accelerator: ColabAccelerator,
    high_mem: bool,
    engine: ColabServingEngine,
    model_id_lower: String,
    hf_repo_lower: String,
    hf_file_lower: String,
    session_stem: String,
    auth_mode: ColabAuthMode,
    colab_binary: String,
    allow_low_tier_fallback: bool,
    hf_token_hash: u64,
    port: u16,
}

struct InFlightBootEntry {
    id: u64,
    key: InFlightBootKey,
    cancel: Arc<AtomicBool>,
    active_waiters: Arc<AtomicUsize>,
    progress_rx: tokio::sync::watch::Receiver<Option<ColabProgress>>,
    result_rx: tokio::sync::watch::Receiver<Option<Result<ManagedColabState, String>>>,
}

static IN_FLIGHT_BOOT: OnceLock<std::sync::Mutex<HashMap<InFlightBootKey, InFlightBootEntry>>> =
    OnceLock::new();
static IN_FLIGHT_BOOT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static ACTIVE_BOOT_CANCEL: OnceLock<std::sync::Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

fn hash_optional_hf_token(token: Option<&str>) -> u64 {
    let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let mut hasher = DefaultHasher::new();
    0xA1_B2_C3_D4_u64.hash(&mut hasher);
    tok.hash(&mut hasher);
    hasher.finish()
}

/// Signal cancellation to any in-flight in-process Colab boot so teardown paths
/// (`stop_colab_session_detailed`, `stop_if_owned_by_pid`, exit handlers) do not
/// block waiting for a long provisioning/bootstrap loop to finish.
pub fn cancel_in_flight_colab_boot() -> bool {
    let mut signalled = false;
    if let Some(lock) = ACTIVE_BOOT_CANCEL.get() {
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = guard.as_ref() {
            flag.store(true, Ordering::Release);
            signalled = true;
        }
    }
    if let Some(lock) = IN_FLIGHT_BOOT.get() {
        let map = lock.lock().unwrap_or_else(|e| e.into_inner());
        for entry in map.values() {
            entry.cancel.store(true, Ordering::Release);
            signalled = true;
        }
    }
    signalled
}

/// Return the accelerator, high-mem flag, and latest progress snapshot of the
/// most recent active (non-cancelling) in-flight Colab boot in this process.
pub fn in_flight_colab_boot_status() -> Option<(ColabAccelerator, bool, Option<ColabProgress>)> {
    let lock = IN_FLIGHT_BOOT.get()?;
    let map = lock.lock().unwrap_or_else(|e| e.into_inner());
    map.values()
        .filter(|e| !e.cancel.load(Ordering::Acquire))
        .max_by_key(|e| e.id)
        .map(|e| (e.key.accelerator, e.key.high_mem, e.progress_rx.borrow().clone()))
}

struct ActiveBootCancelGuard {
    cancel: Arc<AtomicBool>,
}

impl ActiveBootCancelGuard {
    fn install(cancel: Arc<AtomicBool>) -> Self {
        let lock = ACTIVE_BOOT_CANCEL.get_or_init(|| std::sync::Mutex::new(None));
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Arc::clone(&cancel));
        Self { cancel }
    }
}

impl Drop for ActiveBootCancelGuard {
    fn drop(&mut self) {
        if let Some(lock) = ACTIVE_BOOT_CANCEL.get() {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .as_ref()
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.cancel))
            {
                *guard = None;
            }
        }
    }
}

struct InFlightBootGuard {
    id: u64,
    key: InFlightBootKey,
}
impl Drop for InFlightBootGuard {
    fn drop(&mut self) {
        if let Some(lock) = IN_FLIGHT_BOOT.get() {
            let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key).is_some_and(|e| e.id == self.id) {
                map.remove(&self.key);
            }
        }
    }
}

struct BootWaiterGuard {
    active_waiters: Arc<AtomicUsize>,
    shared_cancel: Arc<AtomicBool>,
    decremented: bool,
    cancel_if_last: bool,
}
impl BootWaiterGuard {
    fn new(active_waiters: Arc<AtomicUsize>, shared_cancel: Arc<AtomicBool>) -> Self {
        Self {
            active_waiters,
            shared_cancel,
            decremented: false,
            cancel_if_last: false,
        }
    }
    fn mark_cancelled(&mut self) {
        self.cancel_if_last = true;
    }
    fn release(&mut self) {
        if !self.decremented {
            self.decremented = true;
            let prev = self.active_waiters.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 && self.cancel_if_last {
                self.shared_cancel.store(true, Ordering::Release);
            }
        }
    }
}
impl Drop for BootWaiterGuard {
    fn drop(&mut self) {
        self.release();
    }
}

struct AbortTaskOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Ensure a Google Colab runtime, remote OpenAI-compatible inference server, and
/// authenticated local loopback bridge (`127.0.0.1:<port>/v1`) are running and ready.
/// Concurrent in-process callers targeting the exact same normalized runtime coalesce onto
/// the active boot and receive live progress updates instead of queuing a duplicate boot.
pub async fn ensure_colab_running<F>(
    req: &ColabStartRequest,
    mut on_progress: F,
    cancel: Arc<AtomicBool>,
) -> Result<ManagedColabState, String>
where
    F: FnMut(ColabProgress) + Send + 'static,
{
    let coalesce_port = if req.port == 0 {
        DEFAULT_COLAB_CLI_PORT
    } else {
        req.port
    };
    let boot_key = InFlightBootKey {
        accelerator: req.accelerator,
        high_mem: req.high_mem && req.accelerator.supports_high_mem(),
        engine: req.engine,
        model_id_lower: req.model_id.trim().to_ascii_lowercase(),
        hf_repo_lower: req
            .hf_repo
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default(),
        hf_file_lower: req
            .hf_file
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default(),
        session_stem: strip_staging_session_suffix(req.session_name.trim()).to_owned(),
        auth_mode: req.auth_mode,
        colab_binary: req
            .colab_binary
            .as_deref()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
        allow_low_tier_fallback: req.allow_low_tier_fallback,
        hf_token_hash: hash_optional_hf_token(effective_hf_token().as_deref()),
        port: coalesce_port,
    };

    let boot_slot = {
        let lock = IN_FLIGHT_BOOT.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map
            .get(&boot_key)
            .filter(|e| !e.cancel.load(Ordering::Acquire))
        {
            existing.active_waiters.fetch_add(1, Ordering::AcqRel);
            Err((
                existing.progress_rx.clone(),
                existing.result_rx.clone(),
                Arc::clone(&existing.cancel),
                Arc::clone(&existing.active_waiters),
            ))
        } else {
            let (prog_tx, prog_rx) = tokio::sync::watch::channel::<Option<ColabProgress>>(None);
            let (res_tx, res_rx) =
                tokio::sync::watch::channel::<Option<Result<ManagedColabState, String>>>(None);
            let id = IN_FLIGHT_BOOT_SEQ.fetch_add(1, Ordering::Relaxed);
            let shared_cancel = Arc::new(AtomicBool::new(false));
            let active_waiters = Arc::new(AtomicUsize::new(1));
            map.insert(
                boot_key.clone(),
                InFlightBootEntry {
                    id,
                    key: boot_key.clone(),
                    cancel: Arc::clone(&shared_cancel),
                    active_waiters: Arc::clone(&active_waiters),
                    progress_rx: prog_rx,
                    result_rx: res_rx,
                },
            );
            Ok((prog_tx, res_tx, id, shared_cancel, active_waiters))
        }
    };
    let (prog_tx, res_tx, boot_id, shared_cancel, active_waiters) = match boot_slot {
        Ok(leader) => leader,
        Err((mut prog_rx, mut res_rx, shared_cancel, active_waiters)) => {
            let mut waiter_guard = BootWaiterGuard::new(active_waiters, shared_cancel);
            if let Some(latest) = prog_rx.borrow().clone() {
                on_progress(latest);
            }
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                if let Some(final_res) = res_rx.borrow().clone() {
                    return final_res;
                }
                if cancel.load(Ordering::Acquire) {
                    waiter_guard.mark_cancelled();
                    return Err("Cancelled waiting for Google Colab runtime.".into());
                }
                tokio::select! {
                    changed = prog_rx.changed() => {
                        match changed {
                            Ok(()) => {
                                if let Some(p) = prog_rx.borrow().clone() {
                                    on_progress(p);
                                }
                            }
                            Err(_) => {
                                if let Some(final_res) = res_rx.borrow().clone() {
                                    return final_res;
                                }
                                return Err(
                                    "Active Google Colab boot terminated unexpectedly.".into(),
                                );
                            }
                        }
                    }
                    changed = res_rx.changed() => {
                        match changed {
                            Ok(()) => {
                                if let Some(final_res) = res_rx.borrow().clone() {
                                    return final_res;
                                }
                            }
                            Err(_) => {
                                if let Some(final_res) = res_rx.borrow().clone() {
                                    return final_res;
                                }
                                return Err(
                                    "Active Google Colab boot terminated unexpectedly.".into(),
                                );
                            }
                        }
                    }
                    _ = tick.tick() => {}
                }
            }
        }
    };
    let _in_flight_guard = InFlightBootGuard {
        id: boot_id,
        key: boot_key,
    };
    let leader_released = Arc::new(AtomicBool::new(false));
    let leader_cancel_monitor = {
        let caller_cancel = Arc::clone(&cancel);
        let shared_cancel_mon = Arc::clone(&shared_cancel);
        let waiters_mon = Arc::clone(&active_waiters);
        let released_mon = Arc::clone(&leader_released);
        AbortTaskOnDrop(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if caller_cancel.load(Ordering::Acquire) {
                    if !released_mon.swap(true, Ordering::AcqRel)
                        && waiters_mon.fetch_sub(1, Ordering::AcqRel) == 1
                    {
                        shared_cancel_mon.store(true, Ordering::Release);
                    }
                    break;
                }
                if shared_cancel_mon.load(Ordering::Acquire) {
                    break;
                }
            }
        }))
    };
    let prog_tx_clone = prog_tx.clone();
    let res = ensure_colab_running_inner(
        req,
        move |p| {
            let _ = prog_tx_clone.send(Some(p.clone()));
            on_progress(p);
        },
        Arc::clone(&shared_cancel),
    )
    .await;
    drop(leader_cancel_monitor);
    if !leader_released.swap(true, Ordering::AcqRel) {
        let prev = active_waiters.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && cancel.load(Ordering::Acquire) {
            shared_cancel.store(true, Ordering::Release);
        }
    }
    let _ = res_tx.send(Some(res.clone()));
    res
}

async fn ensure_colab_running_inner<F>(
    req: &ColabStartRequest,
    mut on_progress: F,
    cancel: Arc<AtomicBool>,
) -> Result<ManagedColabState, String>
where
    F: FnMut(ColabProgress) + Send + 'static,
{
    let port = if req.port == 0 {
        DEFAULT_COLAB_CLI_PORT
    } else {
        req.port
    };
    let session_name = validate_session_name(&req.session_name)?;
    let high_mem = req.high_mem && req.accelerator.supports_high_mem();

    // 1. Acquire in-process mutex (cancellable) and cross-process flock on state_dir()/server.lock.
    let _in_proc_guard = acquire_in_proc_lock(&cancel).await?;
    let _cross_proc_guard = CrossProcessLock::acquire(Some(&cancel)).await?;
    let _active_boot_cancel = ActiveBootCancelGuard::install(Arc::clone(&cancel));
    check_cancelled(&cancel, "starting Google Colab runtime")?;

    // 2. Fast-path reuse if already healthy, managed, and matching requested config.
    let endpoint_base = default_endpoint_base(port);
    let current = probe_colab_server(&endpoint_base).await;
    if current.healthy && current.managed {
        if let Some(mut state) = current.managed_state {
            if managed_state_matches_request(&state, req) {
                if state.owner_pid == Some(std::process::id())
                    && state.auto_stop_on_exit != req.auto_stop_on_exit
                {
                    state.auto_stop_on_exit = req.auto_stop_on_exit;
                    let _ = save_colab_state(&state);
                }
                emit_progress(
                    &mut on_progress,
                    "ready",
                    format!(
                        "Google Colab already serving {} on {} at {}.",
                        state.model_id,
                        state.accelerator.short_label(state.high_mem),
                        state.endpoint_base
                    ),
                    Some(1.0),
                    None,
                );
                return Ok(state);
            }
        }
    }

    // 3. Fail-closed CLI binary & authentication verification.
    emit_progress(
        &mut on_progress,
        "auth",
        "Checking Google Colab CLI binary and authentication…",
        Some(0.05),
        None,
    );
    let bin_override = req.colab_binary.clone();
    let auth_mode = req.auth_mode;
    let (colab_bin, account_email) =
        run_blocking_cancellable(&cancel, "checking Google Colab authentication", move || {
            let raw_bin = cli_bridge::ensure_colab_binary(bin_override.as_deref())?;
            let bin = absolutize_path(&raw_bin)?;
            let bin_probe_override = bin.to_str().or(bin_override.as_deref());
            match cli_bridge::probe_auth(bin_probe_override, auth_mode) {
                ColabAuthStatus::SignedIn { email, .. } => Ok((bin, email)),
                ColabAuthStatus::CliMissing { install_hint } => {
                    Err(format!("Google Colab CLI is missing. {install_hint}"))
                }
                ColabAuthStatus::SignedOut { hint, .. } => {
                    cli_bridge::invalidate_auth_cache();
                    Err(format!(
                        "Not signed in to Google Colab ({}). {hint}",
                        auth_mode.label()
                    ))
                }
                ColabAuthStatus::ScopeIncomplete {
                    missing_scopes,
                    hint,
                    ..
                } => {
                    cli_bridge::invalidate_auth_cache();
                    Err(format!(
                        "Google Colab credentials are missing required scopes ({}). {hint}",
                        missing_scopes.join(", ")
                    ))
                }
                ColabAuthStatus::Error { detail, .. } => {
                    cli_bridge::invalidate_auth_cache();
                    Err(format!("Google Colab authentication check failed: {detail}"))
                }
            }
        })
        .await?;

    // 4. Best-effort Colab compute unit usage snapshot.
    emit_progress(
        &mut on_progress,
        "usage",
        "Checking Colab compute unit balance…",
        Some(0.10),
        account_email
            .as_ref()
            .map(|email| format!("Signed in as {email}")),
    );
    let bin_for_usage = Some(colab_bin.to_string_lossy().into_owned());
    let usage_info = run_blocking_cancellable(&cancel, "checking Colab usage", move || {
        Ok(cli_bridge::probe_usage(bin_for_usage.as_deref(), auth_mode).ok())
    })
    .await?;
    let cu_balance_snapshot = usage_info.as_ref().map(|u| u.balance_compute_units);
    let live_cu_rate = usage_info
        .as_ref()
        .map(|u| u.consumption_rate_hourly)
        .filter(|r| r.is_finite() && *r > 0.0);
    let cu_rate_is_live = live_cu_rate.is_some();
    let mut cu_rate_hourly =
        live_cu_rate.or_else(|| Some(req.accelerator.ref_cu_per_hour(high_mem)));
    // Remember the prior managed bridge (if any) before teardown/re-provisioning so a
    // restart on the same Colab VM keeps the VM's true start time and can re-attach
    // cleanly if the remote inference server is still warm.
    let prior_state = load_colab_state();

    // 5. Resolve serving engine, model spec, context window, and parallel slots BEFORE
    //    stopping or provisioning any billable remote Colab VM.
    let mut launch = resolve_colab_launch(req, high_mem, &mut on_progress, &cancel).await?;
    let mut actual_accel = req.accelerator;
    let mut actual_high_mem = high_mem;
    let mut accel_fallback_note: Option<String> = None;

    // 6. Session discovery, reuse, or provisioning on isolated sessions_config_path().
    let raw_state_dir =
        super::state_dir().ok_or("Could not resolve colab-cli state directory.")?;
    let state_dir = absolutize_path(&raw_state_dir)?;
    ensure_private_state_dir(&state_dir)?;
    let raw_config_path = super::sessions_config_path()
        .ok_or("Could not resolve colab-cli isolated sessions config path.")?;
    let config_path = absolutize_path(&raw_config_path)?;
    if let Some(parent) = config_path.parent() {
        ensure_private_state_dir(parent)?;
    }

    emit_progress(
        &mut on_progress,
        "session",
        format!("Checking Google Colab sessions for '{session_name}'…"),
        Some(0.18),
        None,
    );
    let bin_str = colab_bin.to_string_lossy().into_owned();
    let cfg_clone = config_path.clone();
    let bin_for_list = bin_str.clone();
    let existing_sessions = run_blocking_cancellable(&cancel, "listing Colab sessions", move || {
        Ok(cli_bridge::list_sessions(
            Some(bin_for_list.as_str()),
            auth_mode,
            Some(&cfg_clone),
        )
        .unwrap_or_default())
    })
    .await?;

    let matching_existing = existing_sessions
        .iter()
        .find(|s| {
            session_name_matches(&s.name, &session_name)
                && session_matches_request(s, req.accelerator, high_mem, false)
        })
        .cloned();
    let adoptable_orphan = if matching_existing.is_none() {
        existing_sessions
            .iter()
            .find(|s| {
                s.is_orphan
                    && !s.endpoint.trim().is_empty()
                    && session_matches_request(s, req.accelerator, high_mem, true)
            })
            .cloned()
    } else {
        None
    };
    let same_name_mismatched_entry = if matching_existing.is_none() {
        existing_sessions
            .iter()
            .find(|s| session_name_matches(&s.name, &session_name))
            .cloned()
    } else {
        None
    };

    let active_session_name: String;
    let mut reused_existing_session = false;
    let colab_endpoint_id = if let Some(entry) = matching_existing {
        reused_existing_session = true;
        active_session_name = entry.name.clone();
        emit_progress(
            &mut on_progress,
            "session",
            format!(
                "Reusing active Colab {} session '{}'.",
                req.accelerator.short_label(high_mem),
                active_session_name
            ),
            Some(0.32),
            None,
        );
        let ep = entry.endpoint.trim();
        (!ep.is_empty()).then(|| ep.to_owned())
    } else {
        // Provision-Before-Stop: when an existing session under `session_name` is
        // healthy/running on a different accelerator, keep it alive while we
        // allocate the new target under a staging session name (`*-next` / `*-upgrade`).
        // Only stop the old VM AFTER the new target succeeds (or immediately if
        // Google returns HTTP 412 / active-session cap).
        let preserved_old_vm: Option<(String, Option<(ColabAccelerator, bool)>, String)> =
            if let Some(mismatched) = same_name_mismatched_entry {
                if is_entry_live_and_healthy(&mismatched) {
                    let old_accel_hm = infer_session_entry_accelerator(&mismatched);
                    let old_label = old_accel_hm
                        .map(|(a, hm)| a.short_label(hm).to_owned())
                        .unwrap_or_else(|| mismatched.hardware.clone());
                    Some((mismatched.name, old_accel_hm, old_label))
                } else {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!(
                            "Stopping inactive mismatched Colab session '{}'…",
                            mismatched.name
                        ),
                        Some(0.22),
                        None,
                    );
                    let stop_res = stop_colab_session_by_name_cancellable(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        &mismatched.name,
                        &cancel,
                    )
                    .await?;
                    if let Err(err) = stop_res {
                        if !is_session_already_gone_error(&err) {
                            return Err(format!(
                                "Failed stopping inactive mismatched Colab session '{}' before provisioning a new runtime: {err}",
                                mismatched.name
                            ));
                        }
                    }
                    None
                }
            } else {
                None
            };

        let mut provision_session_name = if let Some((ref old_name, _, _)) = preserved_old_vm {
            choose_staging_session_name(&session_name, &existing_sessions, old_name)
        } else {
            session_name.clone()
        };
        let staging_name_if_any = preserved_old_vm
            .as_ref()
            .map(|_| provision_session_name.clone());
        let mut old_vm_stopped = preserved_old_vm.is_none();

        let mut adopted_endpoint: Option<String> = None;
        if let Some(orphan) = adoptable_orphan {
            emit_progress(
                &mut on_progress,
                "session",
                format!(
                    "Attaching to active Google Colab {} runtime '{}'…",
                    req.accelerator.short_label(high_mem),
                    orphan.endpoint
                ),
                Some(0.28),
                None,
            );
            let bin_for_adopt = bin_str.clone();
            let cfg_for_adopt = config_path.clone();
            let sess_for_adopt = provision_session_name.clone();
            let ep_for_adopt = orphan.endpoint.clone();
            let adopt_res = run_cancellable_blocking_task(
                &cancel,
                "attaching to active Google Colab session",
                move |cancel_flag| {
                    Ok(cli_bridge::adopt_orphan_session(
                        Some(bin_for_adopt.as_str()),
                        auth_mode,
                        &cfg_for_adopt,
                        &sess_for_adopt,
                        &ep_for_adopt,
                        Some(&cancel_flag),
                    ))
                },
            )
            .await?;
            match adopt_res {
                Ok(adopted_ep) => {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!(
                            "Attached to active Colab {} runtime '{}' as '{}'.",
                            req.accelerator.short_label(high_mem),
                            adopted_ep,
                            provision_session_name
                        ),
                        Some(0.34),
                        None,
                    );
                    adopted_endpoint = Some(adopted_ep);
                }
                Err(adopt_err) => {
                    check_cancelled(&cancel, "attaching to active Google Colab session")?;
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!(
                            "Could not attach to active Colab runtime '{}'; provisioning a fresh {} runtime instead…",
                            orphan.endpoint,
                            req.accelerator.short_label(high_mem)
                        ),
                        Some(0.24),
                        Some(adopt_err),
                    );
                }
            }
        }

        if let Some(adopted_ep) = adopted_endpoint {
            if !old_vm_stopped {
                if let Some((ref old_name, _, ref old_label)) = preserved_old_vm {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!("Stopping previous Colab {old_label} session '{old_name}'…"),
                        Some(0.35),
                        None,
                    );
                    if let Ok(Err(stop_err)) = stop_colab_session_by_name_cancellable(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        old_name,
                        &cancel,
                    )
                    .await
                    {
                        if !is_session_already_gone_error(&stop_err) {
                            emit_progress(
                                &mut on_progress,
                                "session",
                                format!(
                                    "Adopted new runtime, but could not stop previous session '{old_name}'; continuing…"
                                ),
                                Some(0.35),
                                Some(stop_err),
                            );
                        }
                    }
                }
            }
            active_session_name = provision_session_name;
            clear_tpu_capacity_cooldown(actual_accel);
            Some(adopted_ep)
        } else {
            let tpu_in_cooldown =
                req.accelerator.is_tpu() && is_tpu_in_capacity_cooldown(req.accelerator);
            if tpu_in_cooldown {
                let tpu_label = req
                    .accelerator
                    .short_label(high_mem)
                    .trim_start_matches("TPU ")
                    .trim();
                let cooldown_secs = tpu_assign_req_timeout_secs(req.accelerator, true);
                emit_progress(
                    &mut on_progress,
                    "session",
                    format!(
                        "TPU {tpu_label} recently hit Google Colab capacity limits; probing ({cooldown_secs}s) before fallback…"
                    ),
                    Some(0.25),
                    None,
                );
            } else if let Some((_, _, ref old_label)) = preserved_old_vm {
                emit_progress(
                    &mut on_progress,
                    "session",
                    format!(
                        "Provisioning Google Colab {} runtime '{}' (keeping active {old_label} alive during upgrade)…",
                        req.accelerator.display_label(high_mem),
                        provision_session_name
                    ),
                    Some(0.25),
                    None,
                );
            } else {
                emit_progress(
                    &mut on_progress,
                    "session",
                    format!(
                        "Provisioning Google Colab {} runtime '{}'…",
                        req.accelerator.display_label(high_mem),
                        provision_session_name
                    ),
                    Some(0.25),
                    None,
                );
            }

            let launch_is_gguf = launch
                .hf_file
                .as_deref()
                .is_some_and(|f| f.to_ascii_lowercase().ends_with(".gguf"))
                || launch.model_id.to_ascii_lowercase().contains("gguf");
            let all_viable_fallbacks: Vec<(ColabAccelerator, bool)> = req
                .accelerator
                .fallback_candidates_for_model_with_policy(
                    high_mem,
                    launch_is_gguf,
                    req.allow_low_tier_fallback,
                )
                .into_iter()
                .filter(|&(cand_accel, cand_hm)| candidate_fits_launch(cand_accel, cand_hm, &launch))
                .take(6)
                .collect();

            let existing_endpoints: std::collections::HashSet<String> = existing_sessions
                .iter()
                .map(|s| s.endpoint.trim().to_owned())
                .filter(|ep| !ep.is_empty())
                .collect();

            let primary_budget = primary_assign_budget(
                req.accelerator,
                high_mem,
                tpu_in_cooldown,
                req.allow_low_tier_fallback,
            );
            save_pending_provision(&PendingProvisionRecord {
                session_name: provision_session_name.clone(),
                endpoint: None,
                auth_mode,
                colab_binary: bin_str.clone(),
                started_unix: now_unix(),
                owner_pid: Some(std::process::id()),
            });
            let mut primary_res = match create_session_with_tpu_parallel_poll(
                &bin_str,
                auth_mode,
                &config_path,
                &provision_session_name,
                primary_budget,
                &existing_endpoints,
                "session",
                0.25,
                "provisioning Google Colab session",
                &cancel,
                &mut on_progress,
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    let keep_alive = (!old_vm_stopped)
                        .then(|| preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()))
                        .flatten();
                    if let Some(ref stg) = staging_name_if_any {
                        cleanup_partial_staging_session(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            stg,
                            keep_alive,
                        )
                        .await;
                    }
                    cleanup_partial_staging_session(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        &provision_session_name,
                        keep_alive,
                    )
                    .await;
                    remove_pending_provision();
                    return Err(err);
                }
            };

            // If we kept the previous VM alive and Google rejected the staging
            // allocation with HTTP 412 (active session limit), stop the old VM
            // to free the slot and retry allocating the target immediately.
            let primary_412_err = match &primary_res {
                Err(err) if !old_vm_stopped && is_session_limit_412_error(err) => {
                    Some(err.clone())
                }
                _ => None,
            };
            if let Some(first_err) = primary_412_err {
                if let Some(ref stg) = staging_name_if_any {
                    cleanup_partial_staging_session(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        stg,
                        preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()),
                    )
                    .await;
                }
                if let Some((ref old_name, _, ref old_label)) = preserved_old_vm {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!(
                            "Colab session cap (HTTP 412) reached; stopping previous {old_label} session '{old_name}' and retrying {}…",
                            req.accelerator.short_label(high_mem)
                        ),
                        Some(0.24),
                        Some(first_err),
                    );
                    let stop_res = stop_colab_session_by_name_cancellable(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        old_name,
                        &cancel,
                    )
                    .await?;
                    if let Err(stop_err) = stop_res {
                        if !is_session_already_gone_error(&stop_err) {
                            return Err(format!(
                                "Colab active session limit reached (HTTP 412) and failed stopping previous session '{old_name}': {stop_err}"
                            ));
                        }
                    }
                    old_vm_stopped = true;
                    provision_session_name = session_name.clone();
                    save_pending_provision(&PendingProvisionRecord {
                        session_name: provision_session_name.clone(),
                        endpoint: None,
                        auth_mode,
                        colab_binary: bin_str.clone(),
                        started_unix: now_unix(),
                        owner_pid: Some(std::process::id()),
                    });
                    primary_res = match create_session_with_tpu_parallel_poll(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        &provision_session_name,
                        primary_budget,
                        &existing_endpoints,
                        "session",
                        0.26,
                        "provisioning Google Colab session",
                        &cancel,
                        &mut on_progress,
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(err) => {
                            cleanup_partial_staging_session(
                                &bin_str,
                                auth_mode,
                                &config_path,
                                &provision_session_name,
                                None,
                            )
                            .await;
                            remove_pending_provision();
                            return Err(err);
                        }
                    };
                }
            }

            let mut provisioned_out: Option<String> = None;
            match primary_res {
                Ok(out) => {
                    clear_tpu_capacity_cooldown(req.accelerator);
                    clear_gpu_fallback_cooldown(req.accelerator, high_mem);
                    provisioned_out = Some(out);
                }
                Err(primary_err) => {
                    if check_cancelled(&cancel, "provisioning Google Colab session").is_err() {
                        if let Some(ref stg) = staging_name_if_any {
                            cleanup_partial_staging_session(
                                &bin_str,
                                auth_mode,
                                &config_path,
                                stg,
                                preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()),
                            )
                            .await;
                        }
                        return Err("Cancelled provisioning Google Colab session.".into());
                    }
                    // After a timeout, Google may have still completed the assignment
                    // server-side right after our HTTP client timed out. Check before
                    // falling back so we never orphan a billable runtime.
                    let err_low = primary_err.to_ascii_lowercase();
                    let primary_timed_out =
                        err_low.contains("timed out") || err_low.contains("readtimeout");
                    let primary_capacity_or_timeout =
                        cli_bridge::is_assign_capacity_or_timeout_error(&primary_err);
                    if primary_timed_out {
                        provisioned_out = find_or_adopt_timed_out_assignment(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            &provision_session_name,
                            (req.accelerator, high_mem),
                            &cancel,
                        )
                        .await?;
                    }

                    // On TPU assign failure, ONLY enter cooldown on explicit capacity/503/quota
                    // rejections (NEVER on local cancellation or timeout). Still perform a brief
                    // 3s cancellable grace re-check on `list_sessions` to catch late TPU boots.
                    if provisioned_out.is_none()
                        && req.accelerator.is_gpu()
                        && req.accelerator.is_high_end()
                        && primary_capacity_or_timeout
                    {
                        record_gpu_fallback_capacity_failure(req.accelerator, high_mem);
                    }
                    if provisioned_out.is_none()
                        && req.accelerator.is_tpu()
                        && (primary_timed_out || primary_capacity_or_timeout)
                    {
                        if is_explicit_tpu_capacity_error(&primary_err) {
                            record_tpu_capacity_failure(req.accelerator);
                        }
                        emit_progress(
                            &mut on_progress,
                            "session",
                            format!(
                                "Checking Google Colab for late {} assignment before fallback…",
                                fallback_accel_display_name(req.accelerator, high_mem)
                            ),
                            Some(0.255),
                            None,
                        );
                        sleep_cancellable(
                            Duration::from_secs(3),
                            &cancel,
                            "waiting for late Colab TPU assignment",
                        )
                        .await?;
                        provisioned_out = find_or_adopt_timed_out_assignment(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            &provision_session_name,
                            (req.accelerator, high_mem),
                            &cancel,
                        )
                        .await?;
                        if let Some(ref late_ep) = provisioned_out {
                            clear_tpu_capacity_cooldown(req.accelerator);
                            emit_progress(
                                &mut on_progress,
                                "session",
                                format!(
                                    "Adopted late Google Colab {} assignment '{late_ep}'.",
                                    fallback_accel_display_name(req.accelerator, high_mem)
                                ),
                                Some(0.32),
                                None,
                            );
                        }
                    } else if provisioned_out.is_some() && req.accelerator.is_tpu() {
                        clear_tpu_capacity_cooldown(req.accelerator);
                    }

                    if provisioned_out.is_none() {
                        // When a healthy previous VM is still alive, never downgrade to a
                        // lower tier than the existing VM (e.g. L4 -> T4) or replace it with
                        // the exact same accelerator tier it is already running.
                        let effective_fallbacks: Vec<(ColabAccelerator, bool)> = if !old_vm_stopped
                        {
                            if let Some((_, Some((old_accel, old_hm)), _)) = &preserved_old_vm {
                                let (old_accel, old_hm) = (*old_accel, *old_hm);
                                let old_rank = accelerator_tier_rank(old_accel, old_hm);
                                all_viable_fallbacks
                                    .iter()
                                    .copied()
                                    .filter(|&(cand_accel, cand_hm)| {
                                        (cand_accel, cand_hm) != (old_accel, old_hm)
                                            && accelerator_tier_rank(cand_accel, cand_hm)
                                                >= old_rank
                                    })
                                    .collect()
                            } else {
                                all_viable_fallbacks.clone()
                            }
                        } else {
                            all_viable_fallbacks.clone()
                        };

                        let mut tried_labels: Vec<String> = Vec::new();
                        if !effective_fallbacks.is_empty() && primary_capacity_or_timeout {
                            emit_progress(
                                &mut on_progress,
                                "session_fallback",
                                format!(
                                    "Colab {} allocation unavailable/timed out; trying fallback accelerators…",
                                    req.accelerator.short_label(high_mem)
                                ),
                                Some(0.26),
                                Some(primary_err.clone()),
                            );

                            // Prefer adopting an already-running orphan on any viable fallback tier.
                            for &(cand_accel, cand_hm) in &effective_fallbacks {
                                if let Some(orphan) = existing_sessions.iter().find(|s| {
                                    s.is_orphan
                                        && !s.endpoint.trim().is_empty()
                                        && session_matches_request(s, cand_accel, cand_hm, true)
                                }) {
                                    let bin_ad = bin_str.clone();
                                    let cfg_ad = config_path.clone();
                                    let sess_ad = provision_session_name.clone();
                                    let ep_ad = orphan.endpoint.clone();
                                    if let Ok(Ok(ep)) = run_cancellable_blocking_task(
                                        &cancel,
                                        "adopting fallback Colab orphan session",
                                        move |cancel_flag| {
                                            Ok(cli_bridge::adopt_orphan_session(
                                                Some(bin_ad.as_str()),
                                                auth_mode,
                                                &cfg_ad,
                                                &sess_ad,
                                                &ep_ad,
                                                Some(&cancel_flag),
                                            ))
                                        },
                                    )
                                    .await
                                    {
                                        actual_accel = cand_accel;
                                        actual_high_mem = cand_hm;
                                        accel_fallback_note = Some(format_accel_fallback_note(
                                            req.accelerator,
                                            high_mem,
                                            cand_accel,
                                            cand_hm,
                                            primary_timed_out,
                                            true,
                                        ));
                                        provisioned_out = Some(ep);
                                        break;
                                    }
                                }
                            }

                            if provisioned_out.is_none() {
                                // Skip recently 503-rejected high-end GPU fallback tiers for 120s
                                // so automatic switches reach an available tier in seconds rather
                                // than re-waiting 30s on each known-congested tier.
                                let non_cooled: Vec<(ColabAccelerator, bool)> = effective_fallbacks
                                    .iter()
                                    .copied()
                                    .filter(|&(a, hm)| {
                                        !is_gpu_in_fallback_cooldown(a, hm)
                                            && !is_tpu_in_capacity_cooldown(a)
                                    })
                                    .collect();
                                let fallback_order = if non_cooled.is_empty() {
                                    effective_fallbacks.clone()
                                } else {
                                    non_cooled
                                };
                                for &(cand_accel, cand_hm) in &fallback_order {
                                    if check_cancelled(
                                        &cancel,
                                        "falling back to alternative Colab accelerator",
                                    )
                                    .is_err()
                                    {
                                        if let Some(ref stg) = staging_name_if_any {
                                            cleanup_partial_staging_session(
                                                &bin_str,
                                                auth_mode,
                                                &config_path,
                                                stg,
                                                preserved_old_vm
                                                    .as_ref()
                                                    .map(|(n, _, _)| n.as_str()),
                                            )
                                            .await;
                                        }
                                        return Err(
                                            "Cancelled falling back to alternative Colab accelerator."
                                                .into(),
                                        );
                                    }
                                    tried_labels.push(cand_accel.short_label(cand_hm).to_owned());
                                    emit_progress(
                                        &mut on_progress,
                                        "session_fallback",
                                        format!(
                                            "Trying fallback Google Colab {} runtime '{}'…",
                                            cand_accel.display_label(cand_hm),
                                            provision_session_name
                                        ),
                                        Some(0.28),
                                        None,
                                    );
                                    let fb_budget = fallback_assign_budget(
                                        cand_accel,
                                        cand_hm,
                                        req.allow_low_tier_fallback,
                                    );
                                    save_pending_provision(&PendingProvisionRecord {
                                        session_name: provision_session_name.clone(),
                                        endpoint: None,
                                        auth_mode,
                                        colab_binary: bin_str.clone(),
                                        started_unix: now_unix(),
                                        owner_pid: Some(std::process::id()),
                                    });
                                    let mut fb_res = match create_session_with_tpu_parallel_poll(
                                        &bin_str,
                                        auth_mode,
                                        &config_path,
                                        &provision_session_name,
                                        fb_budget,
                                        &existing_endpoints,
                                        "session_fallback",
                                        0.28,
                                        "provisioning fallback Colab session",
                                        &cancel,
                                        &mut on_progress,
                                    )
                                    .await
                                    {
                                        Ok(res) => res,
                                        Err(err) => {
                                            let keep_alive = (!old_vm_stopped)
                                                .then(|| {
                                                    preserved_old_vm
                                                        .as_ref()
                                                        .map(|(n, _, _)| n.as_str())
                                                })
                                                .flatten();
                                            if let Some(ref stg) = staging_name_if_any {
                                                cleanup_partial_staging_session(
                                                    &bin_str,
                                                    auth_mode,
                                                    &config_path,
                                                    stg,
                                                    keep_alive,
                                                )
                                                .await;
                                            }
                                            cleanup_partial_staging_session(
                                                &bin_str,
                                                auth_mode,
                                                &config_path,
                                                &provision_session_name,
                                                keep_alive,
                                            )
                                            .await;
                                            remove_pending_provision();
                                            return Err(err);
                                        }
                                    };

                                    let fb_412_err = match &fb_res {
                                        Err(err)
                                            if !old_vm_stopped
                                                && is_session_limit_412_error(err) =>
                                        {
                                            Some(err.clone())
                                        }
                                        _ => None,
                                    };
                                    if let Some(fb_first_err) = fb_412_err {
                                        if let Some(ref stg) = staging_name_if_any {
                                            cleanup_partial_staging_session(
                                                &bin_str,
                                                auth_mode,
                                                &config_path,
                                                stg,
                                                preserved_old_vm
                                                    .as_ref()
                                                    .map(|(n, _, _)| n.as_str()),
                                            )
                                            .await;
                                        }
                                        if let Some((ref old_name, _, ref old_label)) =
                                            preserved_old_vm
                                        {
                                            emit_progress(
                                                &mut on_progress,
                                                "session_fallback",
                                                format!(
                                                    "Colab session cap (HTTP 412) reached; stopping previous {old_label} session '{old_name}' and retrying {}…",
                                                    cand_accel.short_label(cand_hm)
                                                ),
                                                Some(0.285),
                                                Some(fb_first_err),
                                            );
                                            let stop_res =
                                                stop_colab_session_by_name_cancellable(
                                                    &bin_str,
                                                    auth_mode,
                                                    &config_path,
                                                    old_name,
                                                    &cancel,
                                                )
                                                .await?;
                                            if let Err(stop_err) = stop_res {
                                                if !is_session_already_gone_error(&stop_err) {
                                                    return Err(format!(
                                                        "Colab active session limit reached (HTTP 412) and failed stopping previous session '{old_name}': {stop_err}"
                                                    ));
                                                }
                                            }
                                            old_vm_stopped = true;
                                            provision_session_name = session_name.clone();
                                            save_pending_provision(&PendingProvisionRecord {
                                                session_name: provision_session_name.clone(),
                                                endpoint: None,
                                                auth_mode,
                                                colab_binary: bin_str.clone(),
                                                started_unix: now_unix(),
                                                owner_pid: Some(std::process::id()),
                                            });
                                            fb_res = match create_session_with_tpu_parallel_poll(
                                                &bin_str,
                                                auth_mode,
                                                &config_path,
                                                &provision_session_name,
                                                fb_budget,
                                                &existing_endpoints,
                                                "session_fallback",
                                                0.29,
                                                "provisioning fallback Colab session",
                                                &cancel,
                                                &mut on_progress,
                                            )
                                            .await
                                            {
                                                Ok(res) => res,
                                                Err(err) => {
                                                    cleanup_partial_staging_session(
                                                        &bin_str,
                                                        auth_mode,
                                                        &config_path,
                                                        &provision_session_name,
                                                        None,
                                                    )
                                                    .await;
                                                    remove_pending_provision();
                                                    return Err(err);
                                                }
                                            };
                                        }
                                    }

                                    match fb_res {
                                        Ok(out) => {
                                            clear_tpu_capacity_cooldown(cand_accel);
                                            clear_gpu_fallback_cooldown(cand_accel, cand_hm);
                                            actual_accel = cand_accel;
                                            actual_high_mem = cand_hm;
                                            accel_fallback_note = Some(format_accel_fallback_note(
                                                req.accelerator,
                                                high_mem,
                                                cand_accel,
                                                cand_hm,
                                                primary_timed_out,
                                                false,
                                            ));
                                            provisioned_out = Some(out);
                                            break;
                                        }
                                        Err(fb_err) => {
                                            if check_cancelled(
                                                &cancel,
                                                "provisioning fallback Colab session",
                                            )
                                            .is_err()
                                            {
                                                if let Some(ref stg) = staging_name_if_any {
                                                    cleanup_partial_staging_session(
                                                        &bin_str,
                                                        auth_mode,
                                                        &config_path,
                                                        stg,
                                                        preserved_old_vm
                                                            .as_ref()
                                                            .map(|(n, _, _)| n.as_str()),
                                                    )
                                                    .await;
                                                }
                                                return Err(
                                                    "Cancelled provisioning fallback Colab session."
                                                        .into(),
                                                );
                                            }
                                            let fb_err_low = fb_err.to_ascii_lowercase();
                                            let fb_timed_out = fb_err_low.contains("timed out")
                                                || fb_err_low.contains("readtimeout");
                                            if fb_timed_out {
                                                if let Some(late_ep) =
                                                    find_or_adopt_timed_out_assignment(
                                                        &bin_str,
                                                        auth_mode,
                                                        &config_path,
                                                        &provision_session_name,
                                                        (cand_accel, cand_hm),
                                                        &cancel,
                                                    )
                                                    .await?
                                                {
                                                    clear_tpu_capacity_cooldown(cand_accel);
                                                    clear_gpu_fallback_cooldown(
                                                        cand_accel, cand_hm,
                                                    );
                                                    actual_accel = cand_accel;
                                                    actual_high_mem = cand_hm;
                                                    accel_fallback_note =
                                                        Some(format_accel_fallback_note(
                                                            req.accelerator,
                                                            high_mem,
                                                            cand_accel,
                                                            cand_hm,
                                                            primary_timed_out,
                                                            false,
                                                        ));
                                                    provisioned_out = Some(late_ep);
                                                    break;
                                                }
                                            }
                                            if !cli_bridge::is_assign_capacity_or_timeout_error(
                                                &fb_err,
                                            ) {
                                                if let Some(ref stg) = staging_name_if_any {
                                                    cleanup_partial_staging_session(
                                                        &bin_str,
                                                        auth_mode,
                                                        &config_path,
                                                        stg,
                                                        preserved_old_vm
                                                            .as_ref()
                                                            .map(|(n, _, _)| n.as_str()),
                                                    )
                                                    .await;
                                                }
                                                remove_pending_provision();
                                                return Err(fb_err);
                                            }
                                            if cand_accel.is_tpu()
                                                && is_explicit_tpu_capacity_error(&fb_err)
                                            {
                                                record_tpu_capacity_failure(cand_accel);
                                            } else if cand_accel.is_gpu()
                                                && cand_accel.is_high_end()
                                                && cli_bridge::is_assign_capacity_or_timeout_error(
                                                    &fb_err,
                                                )
                                            {
                                                record_gpu_fallback_capacity_failure(
                                                    cand_accel,
                                                    cand_hm,
                                                );
                                            }
                                            emit_progress(
                                                &mut on_progress,
                                                "session_fallback",
                                                format!(
                                                    "Fallback {} unavailable; continuing…",
                                                    cand_accel.short_label(cand_hm)
                                                ),
                                                Some(0.29),
                                                Some(fb_err),
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        if provisioned_out.is_none() {
                            if let Some(ref stg) = staging_name_if_any {
                                cleanup_partial_staging_session(
                                    &bin_str,
                                    auth_mode,
                                    &config_path,
                                    stg,
                                    preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()),
                                )
                                .await;
                            }
                            remove_pending_provision();
                            let preserved_desc = if !old_vm_stopped {
                                preserved_old_vm
                                    .as_ref()
                                    .map(|(name, _, label)| format!("{label} ('{name}')"))
                            } else {
                                None
                            };
                            if !req.allow_low_tier_fallback
                                && req.accelerator.is_high_end()
                                && primary_capacity_or_timeout
                            {
                                return Err(format_strict_high_end_capacity_error(
                                    req.accelerator,
                                    high_mem,
                                    &tried_labels,
                                    &primary_err,
                                    preserved_desc.as_deref(),
                                ));
                            }
                            if let Some(preserved) = preserved_desc {
                                let tried_note = if tried_labels.is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        " (upgrade fallback tiers also unavailable: {})",
                                        tried_labels.join(", ")
                                    )
                                };
                                return Err(format!(
                                    "{primary_err}{tried_note}. Kept your existing {preserved} runtime running untouched instead of downgrading."
                                ));
                            }
                            if !tried_labels.is_empty() {
                                return Err(format!(
                                    "{primary_err} (Automatic fallback tiers also unavailable: {})",
                                    tried_labels.join(", ")
                                ));
                            }
                            return Err(primary_err);
                        }
                    }
                }
            }

            // Provisioning succeeded! If we kept the previous VM alive during upgrade,
            // stop it cleanly now that the new accelerator is allocated.
            if !old_vm_stopped {
                if let Some((ref old_name, _, ref old_label)) = preserved_old_vm {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!(
                            "Stopping previous Colab {old_label} session '{old_name}' after {} upgrade…",
                            actual_accel.short_label(actual_high_mem)
                        ),
                        Some(0.33),
                        None,
                    );
                    if let Ok(Err(stop_err)) = stop_colab_session_by_name_cancellable(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        old_name,
                        &cancel,
                    )
                    .await
                    {
                        if !is_session_already_gone_error(&stop_err) {
                            emit_progress(
                                &mut on_progress,
                                "session",
                                format!(
                                    "New runtime provisioned, but stopping previous session '{old_name}' reported an error; continuing…"
                                ),
                                Some(0.335),
                                Some(stop_err),
                            );
                        }
                    }
                }
            }

            active_session_name = provision_session_name;
            let created_out = provisioned_out.unwrap_or_default();

            // Refresh session metadata to capture the authoritative Colab endpoint ID.
            let bin_for_refresh = bin_str.clone();
            let cfg_for_refresh = config_path.clone();
            let sess_for_refresh = active_session_name.clone();
            let refreshed_ep =
                run_blocking_cancellable(&cancel, "refreshing Colab session", move || {
                    let found = cli_bridge::list_sessions(
                        Some(bin_for_refresh.as_str()),
                        auth_mode,
                        Some(&cfg_for_refresh),
                    )
                    .ok()
                    .and_then(|list| {
                        list.into_iter()
                            .find(|s| s.name == sess_for_refresh)
                            .map(|s| s.endpoint.trim().to_owned())
                            .filter(|ep| !ep.is_empty())
                    });
                    Ok(found)
                })
                .await?;

            emit_progress(
                &mut on_progress,
                "session",
                format!(
                    "Colab {} runtime '{}' provisioned.",
                    actual_accel.short_label(actual_high_mem),
                    active_session_name
                ),
                Some(0.34),
                accel_fallback_note.clone(),
            );

            refreshed_ep.or_else(|| {
                let trimmed = created_out.trim();
                if !trimmed.is_empty()
                    && !trimmed.contains('\n')
                    && !trimmed.contains(' ')
                    && trimmed.len() <= 128
                {
                    Some(trimmed.to_owned())
                } else {
                    None
                }
            })
        }
    };

    clear_tpu_capacity_cooldown(actual_accel);

    struct ProvisionedVmRollbackGuard {
        armed: bool,
        colab_bin: String,
        auth_mode: ColabAuthMode,
        config_path: PathBuf,
        session_name: String,
    }
    impl ProvisionedVmRollbackGuard {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }
    impl Drop for ProvisionedVmRollbackGuard {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            let _critical = crate::process_control::enter_critical_cleanup();
            let stop_ok = match cli_bridge::stop_session(
                Some(self.colab_bin.as_str()),
                self.auth_mode,
                &self.config_path,
                &self.session_name,
            ) {
                Ok(_) => true,
                Err(err) => is_session_already_gone_error(&err),
            };
            if stop_ok {
                remove_colab_state();
                remove_server_key();
            } else if let Some(mut st) = load_colab_state() {
                if st.colab_session_name == self.session_name {
                    st.bridge_pid = 0;
                    st.status = "rollback_failed".into();
                    let _ = save_colab_state(&st);
                }
            }
        }
    }

    let mut vm_rollback = ProvisionedVmRollbackGuard {
        armed: !reused_existing_session,
        colab_bin: bin_str.clone(),
        auth_mode,
        config_path: config_path.clone(),
        session_name: active_session_name.clone(),
    };
    if !reused_existing_session {
        let assign_unix = now_unix();
        let bootstrapping_state = ManagedColabState {
            bridge_pid: 0,
            bridge_kind: ColabBridgeKind::KernelProxy,
            colab_session_name: active_session_name.clone(),
            colab_endpoint_id: colab_endpoint_id.clone(),
            colab_config_path: config_path.to_string_lossy().into_owned(),
            colab_binary: bin_str.clone(),
            auth_mode,
            accelerator: actual_accel,
            high_mem: actual_high_mem,
            engine: launch.engine,
            host: "127.0.0.1".into(),
            port,
            remote_port: DEFAULT_COLAB_REMOTE_PORT,
            endpoint_base: endpoint_base.clone(),
            chat_completions_url: chat_completions_url_from_base(&endpoint_base),
            model_id: launch.model_id.clone(),
            hf_repo: launch.hf_repo.clone(),
            hf_file: launch.hf_file.clone(),
            ctx_size: launch.ctx_size,
            parallel_slots: launch.parallel_slots,
            started_unix: assign_unix,
            vm_started_unix: Some(assign_unix),
            auth_enabled: true,
            status: "bootstrapping".into(),
            owner_pid: Some(std::process::id()),
            auto_stop_on_exit: req.auto_stop_on_exit,
            account_email: account_email.clone(),
            cu_rate_hourly,
            cu_rate_is_live,
            cu_balance_snapshot,
            remote_gpu_name: None,
            remote_vram_gb: None,
            requested_accelerator: (actual_accel != req.accelerator || actual_high_mem != high_mem)
                .then_some(req.accelerator),
            requested_high_mem: (actual_accel != req.accelerator || actual_high_mem != high_mem)
                .then_some(high_mem),
            fallback_note: accel_fallback_note.clone(),
            prefix_caching: None,
            kv_cache_dtype: None,
        };
        let _ = save_colab_state(&bootstrapping_state);
        remove_pending_provision();
    }

    // If we fell back to a different accelerator (e.g., TPU v6e-1 -> L4 or T4),
    // re-resolve serving engine, context window, and parallel slots for the ACTUAL
    // assigned hardware so we never launch TPU settings on a T4 or OOM the fallback GPU.
    if actual_accel != req.accelerator || actual_high_mem != high_mem {
        let adapted_req = request_for_fallback(req, actual_accel, actual_high_mem);
        launch = resolve_colab_launch(&adapted_req, actual_high_mem, &mut on_progress, &cancel)
            .await?;
        if !cu_rate_is_live {
            cu_rate_hourly = Some(actual_accel.ref_cu_per_hour(actual_high_mem));
        }
    }

    // 7-9. Fast-path bridge re-attach: if we reused an existing session whose remote
    //      inference server is still alive and serving our exact model with our existing
    //      server.key, skip killing/reloading the remote server and preserve its warm KV cache.
    struct RemoteLaunchOutcome {
        api_key: String,
        key_path: PathBuf,
        actual_engine: ColabServingEngine,
        actual_remote_port: u16,
        actual_ctx_size: u32,
        actual_parallel_slots: u32,
        final_model_id: String,
        remote_gpu_name: Option<String>,
        remote_vram_gb: Option<f64>,
        report_fallback_note: Option<String>,
        prefix_caching: Option<bool>,
        kv_cache_dtype: Option<String>,
    }

    let mut reattached_report: Option<RemoteLaunchOutcome> = None;

    if reused_existing_session {
        if let Some(ref prior) = prior_state {
            let same_endpoint = prior.colab_endpoint_id.is_some()
                && prior.colab_endpoint_id == colab_endpoint_id;
            let same_engine = prior.engine == launch.engine
                || engine_fallback_compatible(
                    launch.engine,
                    prior.engine,
                    prior.fallback_note.as_deref(),
                );
            let same_hf_repo = prior
                .hf_repo
                .trim()
                .eq_ignore_ascii_case(launch.hf_repo.trim());
            let same_hf_file = match (
                prior.hf_file.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                launch.hf_file.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (None, None) => true,
                _ => false,
            };
            let same_runtime = prior.accelerator == actual_accel
                && prior.high_mem == actual_high_mem
                && same_engine
                && prior.model_id.eq_ignore_ascii_case(&launch.model_id)
                && same_hf_repo
                && same_hf_file;
            if same_endpoint && same_runtime {
                if let (Some(existing_key), Some(existing_key_path)) =
                    (load_server_key(), server_key_path())
                {
                    if let Ok(probe_script) = remote_server::build_remote_probe_script(
                        prior.remote_port,
                        &prior.model_id,
                        &existing_key,
                    ) {
                        emit_progress(
                            &mut on_progress,
                            "remote_probe",
                            format!(
                                "Checking if remote {} server on Colab {} is still warm…",
                                prior.engine.label(),
                                actual_accel.short_label(actual_high_mem)
                            ),
                            Some(0.42),
                            None,
                        );
                        let bin_probe = bin_str.clone();
                        let cfg_probe = config_path.clone();
                        let sess_probe = active_session_name.clone();
                        if let Ok(Ok(probe_stdout)) = run_cancellable_blocking_task(
                            &cancel,
                            "probing existing remote Colab server",
                            move |cancel_flag| {
                                Ok(cli_bridge::exec_python_cancellable(
                                    Some(bin_probe.as_str()),
                                    auth_mode,
                                    &cfg_probe,
                                    &sess_probe,
                                    &probe_script,
                                    20,
                                    Some(cancel_flag.as_ref()),
                                ))
                            },
                        )
                        .await
                        {
                            if parse_remote_probe_alive(&probe_stdout).is_some() {
                                if let Ok(abs_key) = absolutize_path(&existing_key_path) {
                                    let _ = run_blocking_cancellable(
                                        &cancel,
                                        "stopping previous local Colab bridge",
                                        || Ok(stop_local_bridge_process_only()),
                                    )
                                    .await?;
                                    emit_progress(
                                        &mut on_progress,
                                        "remote_ready",
                                        format!(
                                            "Remote {} server is still warm; re-attaching local bridge…",
                                            prior.engine.label()
                                        ),
                                        Some(0.75),
                                        None,
                                    );
                                    reattached_report = Some(RemoteLaunchOutcome {
                                        api_key: existing_key,
                                        key_path: abs_key,
                                        actual_engine: prior.engine,
                                        actual_remote_port: prior.remote_port,
                                        actual_ctx_size: prior.ctx_size,
                                        actual_parallel_slots: prior.parallel_slots,
                                        final_model_id: prior.model_id.clone(),
                                        remote_gpu_name: prior.remote_gpu_name.clone(),
                                        remote_vram_gb: prior.remote_vram_gb,
                                        report_fallback_note: prior.fallback_note.clone(),
                                        prefix_caching: prior.prefix_caching,
                                        kv_cache_dtype: prior.kv_cache_dtype.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut state_cleanup = StateCleanupGuard::new();
    let mut did_preserve_old_bridge = false;
    let RemoteLaunchOutcome {
        api_key,
        key_path,
        actual_engine,
        actual_remote_port,
        actual_ctx_size,
        actual_parallel_slots,
        final_model_id,
        remote_gpu_name,
        remote_vram_gb,
        report_fallback_note,
        prefix_caching,
        kv_cache_dtype,
    } = if let Some(reattached) = reattached_report {
        state_cleanup.arm_degraded();
        reattached
    } else {
        // 7. On same-VM non-TPU model swaps with a live local bridge, preserve the existing
        //    bridge process and endpoint-scoped `server.key` so the old model keeps serving while
        //    the new weights download and we avoid tearing down warm kernel WebSocket slots.
        let can_preserve_bridge = reused_existing_session
            && !launch.engine.is_tpu_native()
            && prior_state.as_ref().is_some_and(|p| {
                p.colab_endpoint_id.is_some()
                    && p.colab_endpoint_id == colab_endpoint_id
                    && p.port == port
                    && (launch.engine != ColabServingEngine::Ollama
                        || p.bridge_kind == ColabBridgeKind::KernelProxy)
            })
            && current.healthy
            && current.managed;

        let (api_key, key_path) = if can_preserve_bridge {
            if let (Some(existing_key), Some(existing_key_path)) =
                (load_server_key(), server_key_path())
            {
                if let Ok(abs_key) = absolutize_path(&existing_key_path) {
                    did_preserve_old_bridge = true;
                    state_cleanup.arm_degraded();
                    (existing_key, abs_key)
                } else {
                    let _ = run_blocking_cancellable(
                        &cancel,
                        "stopping previous local Colab bridge",
                        || Ok(stop_local_bridge_process_only()),
                    )
                    .await?;
                    let k = generate_colab_api_key()?;
                    let kp = absolutize_path(&save_server_key(&k)?)?;
                    if reused_existing_session {
                        state_cleanup.arm_degraded();
                    }
                    (k, kp)
                }
            } else {
                let _ = run_blocking_cancellable(
                    &cancel,
                    "stopping previous local Colab bridge",
                    || Ok(stop_local_bridge_process_only()),
                )
                .await?;
                let k = generate_colab_api_key()?;
                let kp = absolutize_path(&save_server_key(&k)?)?;
                if reused_existing_session {
                    state_cleanup.arm_degraded();
                }
                (k, kp)
            }
        } else {
            let _ = run_blocking_cancellable(&cancel, "stopping previous local Colab bridge", || {
                Ok(stop_local_bridge_process_only())
            })
            .await?;
            let k = generate_colab_api_key()?;
            let kp = absolutize_path(&save_server_key(&k)?)?;
            if reused_existing_session {
                state_cleanup.arm_degraded();
            }
            (k, kp)
        };

        // 8. For native TPU engines (vLLM-TPU / SGLang-JAX), restart the Colab kernel first
        //    to release any libtpu device lock.
        if launch.engine.is_tpu_native() {
            emit_progress(
                &mut on_progress,
                "tpu_prepare",
                "Restarting Colab TPU kernel to release any libtpu device lock…",
                Some(0.38),
                None,
            );
            let bin_for_restart = bin_str.clone();
            let cfg_for_restart = config_path.clone();
            let sess_for_restart = active_session_name.clone();
            let restart_res = run_cancellable_blocking_task(
                &cancel,
                "restarting Colab TPU kernel",
                move |cancel_flag| {
                    check_cancelled(&cancel_flag, "restarting Colab TPU kernel")?;
                    Ok(cli_bridge::restart_kernel(
                        Some(bin_for_restart.as_str()),
                        auth_mode,
                        &cfg_for_restart,
                        &sess_for_restart,
                    ))
                },
            )
            .await?;
            if let Err(err) = restart_res {
                emit_progress(
                    &mut on_progress,
                    "tpu_prepare",
                    "TPU kernel restart reported a notice; continuing bootstrap…",
                    Some(0.40),
                    Some(err),
                );
            }
        }

        // 9. Build bootstrap Python script and launch the remote LLM server on Colab 127.0.0.1:<remote_port>.
        let hf_token = effective_hf_token();
        let launch_spec = RemoteServerLaunchSpec {
            engine: launch.engine,
            accelerator: actual_accel,
            high_mem: actual_high_mem,
            model_id: launch.model_id.clone(),
            hf_repo: launch.hf_repo.clone(),
            hf_file: launch.hf_file.clone(),
            hf_extra_files: launch.hf_extra_files.clone(),
            sha256: launch.sha256.clone(),
            remote_port: DEFAULT_COLAB_REMOTE_PORT,
            api_key: api_key.clone(),
            ctx_size: launch.ctx_size,
            parallel_slots: launch.parallel_slots,
            hf_token,
        };
        let bootstrap_script = remote_server::build_bootstrap_python_script(&launch_spec)?;
        let bootstrap_timeout_secs: u64 = match launch.engine {
            ColabServingEngine::LlamaServer => 900,
            ColabServingEngine::Vllm | ColabServingEngine::Sglang | ColabServingEngine::Ollama => {
                1200
            }
            ColabServingEngine::VllmTpu | ColabServingEngine::SglangJax => 1500,
            ColabServingEngine::Auto => 1200,
        };

        emit_progress(
            &mut on_progress,
            "remote_bootstrap",
            format!(
                "Installing runtime & loading {} with {} on Colab {}…",
                launch.model_id,
                launch.engine.label(),
                actual_accel.short_label(actual_high_mem)
            ),
            Some(0.45),
            Some(format!(
                "Remote port {}, {}K ctx, {} parallel slot(s)",
                DEFAULT_COLAB_REMOTE_PORT,
                launch.ctx_size / 1024,
                launch.parallel_slots
            )),
        );

        let bin_for_exec = bin_str.clone();
        let cfg_for_exec = config_path.clone();
        let sess_for_exec = active_session_name.clone();
        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let cancel_for_exec = Arc::clone(&cancel);
        let mut exec_handle = tokio::task::spawn_blocking(move || {
            let cb = move |line: &str| {
                if let Some(msg) = line.strip_prefix("[ai-personas-colab] ") {
                    let trimmed = msg.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with("FATAL:") {
                        let _ = line_tx.send(trimmed.to_owned());
                    }
                }
            };
            cli_bridge::exec_python_streaming(
                Some(bin_for_exec.as_str()),
                auth_mode,
                &cfg_for_exec,
                &sess_for_exec,
                &bootstrap_script,
                bootstrap_timeout_secs,
                Some(cancel_for_exec.as_ref()),
                Some(&cb),
            )
        });
        let boot_started = Instant::now();
        let mut boot_tick = tokio::time::interval(Duration::from_millis(200));
        boot_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut boot_cancel_seen_at: Option<Instant> = None;
        let mut latest_remote_line: Option<String> = None;
        let mut last_boot_tick_secs: u64 = 0;
        let exec_stdout = loop {
            while let Ok(line) = line_rx.try_recv() {
                latest_remote_line = Some(line.clone());
                let elapsed_s = boot_started.elapsed().as_secs();
                last_boot_tick_secs = elapsed_s;
                let est_pct = if line.contains("ready (pid=") {
                    0.74
                } else if line.contains("Waiting for ") {
                    0.66
                } else if line.contains("Starting ") {
                    0.60
                } else if line.contains("Downloading ") {
                    0.54
                } else if line.contains("Installing ") {
                    0.49
                } else {
                    0.52
                };
                emit_progress(
                    &mut on_progress,
                    "remote_bootstrap",
                    format!(
                        "Loading {} ({}) on {}… ({elapsed_s}s)",
                        launch.model_id,
                        launch.engine.label(),
                        actual_accel.short_label(actual_high_mem)
                    ),
                    Some(est_pct),
                    Some(line),
                );
            }
            tokio::select! {
                biased;
                res = &mut exec_handle => {
                    check_cancelled(&cancel, "bootstrapping remote Colab server")?;
                    break res.map_err(|e| format!("Background task failed during bootstrapping remote Colab server: {e}"))??;
                }
                _ = boot_tick.tick() => {
                    if cancel.load(Ordering::Acquire) {
                        let seen = *boot_cancel_seen_at.get_or_insert_with(Instant::now);
                        if seen.elapsed() >= Duration::from_secs(5) {
                            return Err("Cancelled bootstrapping remote Colab server.".into());
                        }
                    } else {
                        let elapsed_s = boot_started.elapsed().as_secs();
                        if elapsed_s >= last_boot_tick_secs + 15 {
                            last_boot_tick_secs = elapsed_s;
                            emit_progress(
                                &mut on_progress,
                                "remote_bootstrap",
                                format!(
                                    "Loading {} ({}) on {}… ({elapsed_s}s)",
                                    launch.model_id,
                                    launch.engine.label(),
                                    actual_accel.short_label(actual_high_mem)
                                ),
                                Some(0.55),
                                latest_remote_line.clone().or_else(|| {
                                    Some(format!(
                                        "Remote port {}, {}K ctx, {} parallel slot(s)",
                                        DEFAULT_COLAB_REMOTE_PORT,
                                        launch.ctx_size / 1024,
                                        launch.parallel_slots
                                    ))
                                }),
                            );
                        }
                    }
                }
            }
        };

        let report = remote_server::parse_bootstrap_report(&exec_stdout)?;
        let actual_engine = ColabServingEngine::parse(&report.engine)
            .filter(|e| *e != ColabServingEngine::Auto)
            .unwrap_or(launch.engine);
        let actual_remote_port = if report.remote_port > 0 {
            report.remote_port
        } else {
            DEFAULT_COLAB_REMOTE_PORT
        };
        let actual_ctx_size = if report.ctx_size > 0 {
            report.ctx_size
        } else {
            launch.ctx_size
        };
        let actual_parallel_slots = if report.parallel_slots > 0 {
            report.parallel_slots
        } else {
            launch.parallel_slots
        };
        let final_model_id = if !report.model_id.trim().is_empty() {
            report.model_id.trim().to_owned()
        } else {
            launch.model_id.clone()
        };

        emit_progress(
            &mut on_progress,
            "remote_ready",
            format!(
                "Remote {} server ready on Colab 127.0.0.1:{actual_remote_port}.",
                actual_engine.label()
            ),
            Some(0.75),
            report.fallback_note.clone(),
        );

        RemoteLaunchOutcome {
            api_key,
            key_path,
            actual_engine,
            actual_remote_port,
            actual_ctx_size,
            actual_parallel_slots,
            final_model_id,
            remote_gpu_name: report.gpu_name,
            remote_vram_gb: report.vram_gb,
            report_fallback_note: report.fallback_note,
            prefix_caching: report.prefix_caching,
            kv_cache_dtype: report.kv_cache_dtype,
        }
    };

    // 10. Verify any preserved local bridge or wait for local port availability before spawning.
    let log_path = bridge_log_path().ok_or("Could not resolve colab-cli bridge log path.")?;
    let health_url = format!("http://127.0.0.1:{port}/health");
    let models_url = format!("http://127.0.0.1:{port}/v1/models");
    // Cold Jupyter WebSocket handshakes to distant Colab regions routinely take 4-10s;
    // a clean 12s per-request timeout avoids disconnecting mid-handshake while keeping
    // readiness polling responsive.
    let probe_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("Failed initializing Colab bridge health client: {e}"))?;

    let mut active_bridge: Option<(BridgeChildGuard, ColabBridgeKind, bool)> = None;
    let mut preserved_bridge_info: Option<(u32, ColabBridgeKind)> = None;
    let mut kernel_proxy_paths: Option<(PathBuf, PathBuf)> = None;
    let mut tried_ssh = false;

    // Fast-path: if we preserved a live local bridge on the same VM across a model swap,
    // verify that `/v1/models` now lists the newly loaded model over the existing bridge.
    if reused_existing_session && !actual_engine.is_tpu_native() {
        if let Some(ref prior) = prior_state {
            if prior.colab_endpoint_id.is_some()
                && prior.colab_endpoint_id == colab_endpoint_id
                && prior.port == port
                && prior.remote_port == actual_remote_port
                && (actual_engine != ColabServingEngine::Ollama
                    || prior.bridge_kind == ColabBridgeKind::KernelProxy)
                && bridge_process_alive(prior.bridge_pid, prior.bridge_kind)
            {
                let verify_deadline = Instant::now() + Duration::from_secs(12);
                while Instant::now() < verify_deadline {
                    check_cancelled(&cancel, "verifying preserved Colab bridge")?;
                    if let ModelsCheckOutcome::Ready(served_models) =
                        check_authenticated_models(&probe_client, &models_url, &api_key).await
                    {
                        if served_models_match(&served_models, &final_model_id, actual_engine) {
                            emit_progress(
                                &mut on_progress,
                                "bridge_reused",
                                format!(
                                    "Reused live {} bridge on 127.0.0.1:{port} for {final_model_id}.",
                                    prior.bridge_kind.label()
                                ),
                                Some(0.92),
                                None,
                            );
                            preserved_bridge_info = Some((prior.bridge_pid, prior.bridge_kind));
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    }
    if did_preserve_old_bridge && preserved_bridge_info.is_none() {
        // Preserved bridge was not reused (model mismatch, engine/port change, or stale);
        // always tear it down before binding the port so we never hit AddrInUse.
        let _ = run_blocking_cancellable(
            &cancel,
            "stopping stale local Colab bridge",
            || Ok(stop_local_bridge_process_only()),
        )
        .await?;
        state_cleanup.arm_degraded();
    }
    if preserved_bridge_info.is_none() {
        wait_for_port_available(port, Some(&cancel)).await?;
    }

    // Remote `ollama serve` does not enforce Bearer tokens; route Ollama through the
    // authenticated local `kernel_proxy.py` bridge so Bearer auth is always enforced.
    let has_ssh = if preserved_bridge_info.is_some() {
        false
    } else if is_ssh_blacklisted_for_endpoint(colab_endpoint_id.as_deref()) {
        emit_progress(
            &mut on_progress,
            "bridge_proxy",
            "Skipping OpenSSH (cached unavailable on this VM); opening Jupyter kernel proxy…",
            Some(0.80),
            None,
        );
        false
    } else if actual_engine == ColabServingEngine::Ollama {
        emit_progress(
            &mut on_progress,
            "bridge_proxy",
            "Routing Ollama through authenticated Jupyter kernel proxy to enforce Bearer auth…",
            Some(0.80),
            None,
        );
        false
    } else {
        run_blocking_cancellable(&cancel, "checking OpenSSH client", || {
            Ok(cli_bridge::has_openssh_client())
        })
        .await?
    };

    if has_ssh {
        emit_progress(
            &mut on_progress,
            "bridge_ssh",
            format!("Opening OpenSSH loopback tunnel 127.0.0.1:{port} -> Colab 127.0.0.1:{actual_remote_port}…"),
            Some(0.80),
            None,
        );
        let ssh_key_res = run_blocking_cancellable(&cancel, "preparing SSH key", || {
            Ok(cli_bridge::ensure_ssh_key().and_then(|p| absolutize_path(&p)))
        })
        .await?;

        match ssh_key_res {
            Ok(ssh_key) => {
                match spawn_ssh_tunnel(
                    &colab_bin,
                    auth_mode,
                    &config_path,
                    &active_session_name,
                    &ssh_key,
                    port,
                    actual_remote_port,
                    &log_path,
                ) {
                    Ok(ssh_child) => {
                        tried_ssh = true;
                        let mut ssh_guard = BridgeChildGuard::new(ssh_child);
                        let ssh_deadline = Instant::now() + Duration::from_secs(20);
                        let mut ssh_ready = false;
                        let mut ssh_fail_reason: Option<String> = None;

                        while Instant::now() < ssh_deadline {
                            check_cancelled(&cancel, "establishing Colab OpenSSH tunnel")?;
                            if let Ok(Some(exit)) = ssh_guard.try_wait() {
                                ssh_fail_reason =
                                    Some(format!("OpenSSH tunnel exited prematurely ({exit})"));
                                break;
                            }
                            let health_passed = match probe_client.get(&health_url).send().await {
                                Ok(resp) if resp.status().is_success() => true,
                                _ => false,
                            };
                            if health_passed {
                                if let Ok(Some(exit)) = ssh_guard.try_wait() {
                                    ssh_fail_reason = Some(format!(
                                        "OpenSSH tunnel exited during verification ({exit})"
                                    ));
                                    break;
                                }
                                match check_authenticated_models(
                                    &probe_client,
                                    &models_url,
                                    &api_key,
                                )
                                .await
                                {
                                    ModelsCheckOutcome::Ready(served_models) => {
                                        if served_models_match(
                                            &served_models,
                                            &final_model_id,
                                            actual_engine,
                                        ) {
                                            ssh_ready = true;
                                            break;
                                        }
                                        ssh_fail_reason = Some(format!(
                                            "/v1/models does not list expected model '{}' (got: {})",
                                            final_model_id,
                                            served_models.join(", ")
                                        ));
                                    }
                                    ModelsCheckOutcome::Unauthorized(code) => {
                                        ssh_fail_reason = Some(format!(
                                            "OpenSSH tunnel rejected generated API key (HTTP {code})"
                                        ));
                                        break;
                                    }
                                    ModelsCheckOutcome::NotReady(err) => {
                                        ssh_fail_reason = Some(err);
                                    }
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }

                        if ssh_ready {
                            active_bridge = Some((ssh_guard, ColabBridgeKind::SshTunnel, true));
                        } else {
                            drop(ssh_guard);
                            record_ssh_failure_for_endpoint(colab_endpoint_id.as_deref());
                            let ssh_tail = read_log_tail_scrubbed(&log_path, 8, &api_key);
                            wait_for_port_available(port, Some(&cancel)).await?;
                            let fallback_msg = match ssh_fail_reason {
                                Some(reason) => format!(
                                    "OpenSSH tunnel failed ({reason}); falling back to Jupyter kernel proxy…"
                                ),
                                None => "OpenSSH tunnel did not establish within 8s; falling back to Jupyter kernel proxy…"
                                    .to_owned(),
                            };
                            emit_progress(
                                &mut on_progress,
                                "bridge_fallback",
                                fallback_msg,
                                Some(0.84),
                                (!ssh_tail.trim().is_empty()).then_some(ssh_tail),
                            );
                        }
                    }
                    Err(err) => {
                        emit_progress(
                            &mut on_progress,
                            "bridge_fallback",
                            "Could not launch OpenSSH tunnel; falling back to Jupyter kernel proxy…",
                            Some(0.84),
                            Some(err),
                        );
                    }
                }
            }
            Err(err) => {
                emit_progress(
                    &mut on_progress,
                    "bridge_fallback",
                    "SSH key preparation failed; falling back to Jupyter kernel proxy…",
                    Some(0.84),
                    Some(err),
                );
            }
        }
    }

    if active_bridge.is_none() && preserved_bridge_info.is_none() {
        emit_progress(
            &mut on_progress,
            "bridge_proxy",
            format!("Starting Jupyter kernel HTTP proxy on 127.0.0.1:{port}…"),
            Some(0.86),
            None,
        );
        let proxy_script = absolutize_path(&remote_server::write_kernel_proxy_script(&state_dir)?)?;
        let bin_for_py = colab_bin.clone();
        let colab_python =
            run_blocking_cancellable(&cancel, "locating Colab CLI Python interpreter", move || {
                let raw_py = cli_bridge::find_colab_python(&bin_for_py).ok_or_else(|| {
                    format!(
                        "Could not locate Python interpreter alongside Colab CLI ({}). Reinstall via `ai-personas colab install-cli`.",
                        bin_for_py.display()
                    )
                })?;
                absolutize_path(&raw_py)
            })
            .await?;

        // Always pass `fresh_kernel = true` on initial kernel proxy spawn after
        // `remote_bootstrap` / `remote_probe`, because closing the bootstrap WebSocket
        // moments earlier can leave the primary kernel momentarily wedged.
        let proxy_child = spawn_kernel_proxy(
            &colab_python,
            &colab_bin,
            &proxy_script,
            auth_mode,
            &config_path,
            &active_session_name,
            &key_path,
            port,
            actual_remote_port,
            actual_parallel_slots.clamp(2, 12),
            &final_model_id,
            &log_path,
            tried_ssh,
            true,
            req.auto_stop_on_exit.then(std::process::id),
        )?;
        kernel_proxy_paths = Some((colab_python, proxy_script));
        active_bridge = Some((BridgeChildGuard::new(proxy_child), ColabBridgeKind::KernelProxy, false));
    }

    let (mut child_guard_opt, bridge_pid, bridge_kind, already_verified) =
        if let Some((pid, kind)) = preserved_bridge_info {
            (None, pid, kind, true)
        } else if let Some((guard, kind, verified)) = active_bridge {
            let pid = guard.pid();
            (Some(guard), pid, kind, verified)
        } else {
            return Err("Failed launching Colab loopback bridge.".into());
        };

    let started_unix = now_unix();
    let same_vm_prior = prior_state
        .as_ref()
        .filter(|p| p.colab_endpoint_id.is_some() && p.colab_endpoint_id == colab_endpoint_id);
    let vm_started_unix = same_vm_prior
        .map(|p| p.vm_started_unix.unwrap_or(p.started_unix))
        .filter(|t| *t > 0 && *t <= started_unix)
        .unwrap_or(started_unix);

    // Background CU/hr probe is spawned after `state.status = "running"` is persisted.

    let combined_fallback_note = match (accel_fallback_note, report_fallback_note) {
        (Some(a), Some(b)) if a != b => Some(format!("{a}; {b}")),
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let fell_back_hw = actual_accel != req.accelerator || actual_high_mem != high_mem;
    let preserved_prior_fallback = if fell_back_hw {
        None
    } else {
        same_vm_prior.filter(|p| {
            p.requested_accelerator.is_some() && p.requested_accelerator != Some(actual_accel)
        })
    };
    let (requested_accelerator, requested_high_mem, fallback_note) = if fell_back_hw {
        (Some(req.accelerator), Some(high_mem), combined_fallback_note)
    } else if let Some(prior) = preserved_prior_fallback {
        (
            prior.requested_accelerator,
            prior.requested_high_mem,
            combined_fallback_note.or_else(|| prior.fallback_note.clone()),
        )
    } else {
        (None, None, combined_fallback_note)
    };

    let mut state = ManagedColabState {
        bridge_pid,
        bridge_kind,
        colab_session_name: active_session_name,
        colab_endpoint_id,
        colab_config_path: config_path.to_string_lossy().into_owned(),
        colab_binary: bin_str,
        auth_mode,
        accelerator: actual_accel,
        high_mem: actual_high_mem,
        engine: actual_engine,
        host: "127.0.0.1".into(),
        port,
        remote_port: actual_remote_port,
        endpoint_base: endpoint_base.clone(),
        chat_completions_url: chat_completions_url_from_base(&endpoint_base),
        model_id: final_model_id,
        hf_repo: launch.hf_repo,
        hf_file: launch.hf_file,
        ctx_size: actual_ctx_size,
        parallel_slots: actual_parallel_slots,
        started_unix,
        vm_started_unix: Some(vm_started_unix),
        auth_enabled: true,
        status: "starting".into(),
        owner_pid: Some(std::process::id()),
        auto_stop_on_exit: req.auto_stop_on_exit,
        account_email,
        cu_rate_hourly,
        cu_rate_is_live,
        cu_balance_snapshot,
        remote_gpu_name,
        remote_vram_gb,
        requested_accelerator,
        requested_high_mem,
        fallback_note,
        prefix_caching,
        kv_cache_dtype,
    };

    // Persist starting state immediately so crashes/restarts can always reclaim the bridge PID.
    save_colab_state(&state)?;

    // 11. Poll local /health and authenticated /v1/models until ready.
    //     For Jupyter kernel proxy, run up to 2 self-healing attempts (35s then 40s on a
    //     fresh kernel) with a 750ms poll sleep so a transiently wedged kernel recovers
    //     automatically without wasting a multi-minute remote bootstrap.
    if !already_verified {
        let max_attempts: usize = if bridge_kind == ColabBridgeKind::KernelProxy
            && kernel_proxy_paths.is_some()
        {
            2
        } else {
            1
        };
        let mut last_verify_err = String::new();
        let mut verified = false;

        for attempt in 0..max_attempts {
            if attempt > 0 {
                check_cancelled(&cancel, "verifying Colab loopback bridge")?;
                if let Some(ref mut cg) = child_guard_opt { cg.kill_and_wait(); }
                wait_for_port_available(port, Some(&cancel)).await?;
                emit_progress(
                    &mut on_progress,
                    "bridge_proxy",
                    "Retrying Colab loopback bridge on a fresh kernel…",
                    Some(0.88),
                    (!last_verify_err.is_empty()).then(|| last_verify_err.clone()),
                );
                let Some((ref colab_python, ref proxy_script)) = kernel_proxy_paths else {
                    break;
                };
                let retry_child = spawn_kernel_proxy(
                    colab_python,
                    &colab_bin,
                    proxy_script,
                    auth_mode,
                    &config_path,
                    &state.colab_session_name,
                    &key_path,
                    port,
                    actual_remote_port,
                    actual_parallel_slots.clamp(2, 12),
                    &state.model_id,
                    &log_path,
                    true,
                    true,
                    req.auto_stop_on_exit.then(std::process::id),
                )
                .map_err(|e| {
                    format!(
                        "{e}. Remote Colab VM '{}' may still be running and warm — click Reconnect Bridge or Stop VM so Compute Units are not wasted.",
                        state.colab_session_name
                    )
                })?;
                child_guard_opt = Some(BridgeChildGuard::new(retry_child));
                state.bridge_pid = child_guard_opt.as_ref().map(|cg| cg.pid()).unwrap_or(state.bridge_pid);
                save_colab_state(&state)?;
            }

            let attempt_budget_secs: u64 = if bridge_kind == ColabBridgeKind::KernelProxy {
                if attempt == 0 {
                    35
                } else {
                    40
                }
            } else {
                60
            };
            emit_progress(
                &mut on_progress,
                "bridge_verify",
                if attempt == 0 {
                    format!("Verifying authenticated Colab bridge at {endpoint_base}…")
                } else {
                    format!(
                        "Verifying authenticated Colab bridge at {endpoint_base} (attempt {}/{})…",
                        attempt + 1,
                        max_attempts
                    )
                },
                Some(0.92),
                None,
            );

            let ready_deadline = Instant::now() + Duration::from_secs(attempt_budget_secs);
            while Instant::now() < ready_deadline {
                check_cancelled(&cancel, "verifying Colab loopback bridge")?;
                if let Ok(Some(exit)) = child_guard_opt.as_mut().map(|cg| cg.try_wait()).unwrap_or(Ok(None)) {
                    last_verify_err = format!(
                        "Colab loopback bridge ({}) exited prematurely ({exit})",
                        bridge_kind.label()
                    );
                    break;
                }

                let health_ok = match probe_client.get(&health_url).send().await {
                    Ok(resp) if resp.status().is_success() => true,
                    Ok(resp)
                        if resp.status().as_u16() == 404
                            && actual_engine == ColabServingEngine::Ollama =>
                    {
                        true
                    }
                    Ok(resp) => {
                        let code = resp.status().as_u16();
                        let body_snippet = resp
                            .text()
                            .await
                            .ok()
                            .map(|t| {
                                let s = t.trim();
                                if api_key.is_empty() {
                                    s.to_owned()
                                } else {
                                    s.replace(&api_key, "[REDACTED]")
                                }
                            })
                            .map(|t| t.chars().take(280).collect::<String>())
                            .filter(|t| !t.is_empty());
                        last_verify_err = match body_snippet {
                            Some(body) => format!("/health returned HTTP {code}: {body}"),
                            None => format!("/health returned HTTP {code}"),
                        };
                        false
                    }
                    Err(e) => {
                        last_verify_err = format!("/health probe failed: {e}");
                        false
                    }
                };

                if health_ok {
                    if let Ok(Some(exit)) = child_guard_opt.as_mut().map(|cg| cg.try_wait()).unwrap_or(Ok(None)) {
                        last_verify_err = format!(
                            "Colab loopback bridge exited during readiness check ({exit}); another process may have answered /health"
                        );
                        break;
                    }
                    match check_authenticated_models(&probe_client, &models_url, &api_key).await {
                        ModelsCheckOutcome::Ready(served_models) => {
                            if served_models_match(&served_models, &state.model_id, actual_engine) {
                                verified = true;
                                break;
                            }
                            last_verify_err = format!(
                                "/v1/models does not list expected model '{}' (got: {})",
                                state.model_id,
                                served_models.join(", ")
                            );
                        }
                        ModelsCheckOutcome::Unauthorized(code) => {
                            let tail = read_log_tail_scrubbed(&log_path, 25, &api_key);
                            return Err(format!(
                                "Colab loopback bridge rejected generated API key (HTTP {code}); another server may be listening on port {port}. Remote Colab VM '{}' may still be running and warm — click Reconnect Bridge or Stop VM so Compute Units are not wasted. Log tail:\n{tail}",
                                state.colab_session_name
                            ));
                        }
                        ModelsCheckOutcome::NotReady(err) => {
                            last_verify_err = err;
                        }
                    }
                }

                sleep_cancellable(
                    Duration::from_millis(750),
                    &cancel,
                    "verifying Colab loopback bridge",
                )
                .await?;
            }

            if verified {
                break;
            }
        }

        if !verified {
            let tail = read_log_tail_scrubbed(&log_path, 25, &api_key);
            let reason = if last_verify_err.is_empty() {
                "timed out before bridge became healthy".to_owned()
            } else {
                last_verify_err
            };
            return Err(format!(
                "Colab loopback bridge ({}) failed at {endpoint_base} after {max_attempts} attempt(s) ({reason}). Remote Colab VM '{}' may still be running and warm — click Reconnect Bridge or Stop VM so Compute Units are not wasted. Log tail:\n{tail}",
                bridge_kind.label(),
                state.colab_session_name
            ));
        }
    }

    state.status = "running".into();
    save_colab_state(&state)?;

    let maybe_child = child_guard_opt.and_then(|cg| cg.disarm());
    state_cleanup.disarm();
    vm_rollback.disarm();

    // Refresh live CU/hr burn and balance asynchronously off the critical path AFTER
    // `running` state is persisted, holding `CrossProcessLock` during read-modify-write.
    if !cu_rate_is_live {
        let bin_for_usage = colab_bin.to_string_lossy().into_owned();
        let expected_ep = state.colab_endpoint_id.clone();
        std::thread::spawn(move || {
            if let Ok(fresh) = cli_bridge::probe_usage(Some(bin_for_usage.as_str()), auth_mode) {
                let fresh_rate = Some(fresh.consumption_rate_hourly)
                    .filter(|r| r.is_finite() && *r > 0.0);
                let Ok(_lock) = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(5)))
                else {
                    return;
                };
                if let Some(mut live) = load_live_colab_state() {
                    if live.colab_endpoint_id == expected_ep {
                        if let Some(rate) = fresh_rate {
                            live.cu_rate_hourly = Some(rate);
                            live.cu_rate_is_live = true;
                        }
                        live.cu_balance_snapshot = Some(fresh.balance_compute_units);
                        let _ = save_colab_state(&live);
                    }
                }
            }
        });
    }

    // Reap the detached bridge child when it eventually exits so it never becomes a zombie.
    if let Some(mut child) = maybe_child {
        let _ = std::thread::Builder::new()
            .name("colab-bridge-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }

    emit_progress(
        &mut on_progress,
        "ready",
        format!(
            "Colab ready · {} on {} ({}, {}) at {}",
            state.model_id,
            state.accelerator.short_label(state.high_mem),
            state.engine.label(),
            state.bridge_kind.label(),
            state.endpoint_base
        ),
        Some(1.0),
        state
            .remote_gpu_name
            .as_ref()
            .map(|g| format!("Remote device: {g}")),
    );

    Ok(state)
}

/// Re-probe a managed Google Colab loopback endpoint after a transient transport
/// failure (502/503/504/connection reset/timeout). If the local bridge dropped
/// while the remote Colab runtime is still alive (or needs re-provisioning),
/// attempts a bounded, cancellable recovery via `ensure_colab_running` so the
/// caller's next retry hits a healthy bridge.
pub(crate) async fn recover_colab_bridge_if_degraded(
    endpoint_base: &str,
    cancel: Arc<AtomicBool>,
) -> bool {
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let normalized = match normalize_colab_endpoint_base(endpoint_base) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let status = probe_colab_server_inner(&normalized, true).await;
    if status.healthy {
        return true;
    }
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let Some(saved) = load_colab_state().filter(|s| endpoint_matches_managed(s, &normalized))
    else {
        return false;
    };
    let target_accel = saved.accelerator;
    let target_high_mem = saved.high_mem;
    let target_engine = if saved.engine.supports_accelerator(target_accel) {
        saved.engine
    } else {
        ColabServingEngine::Auto
    };
    let req = ColabStartRequest {
        model_id: saved.model_id.clone(),
        hf_repo: (!saved.hf_repo.trim().is_empty()).then_some(saved.hf_repo.clone()),
        hf_file: saved.hf_file.clone(),
        accelerator: target_accel,
        high_mem: target_high_mem,
        engine: target_engine,
        auth_mode: saved.auth_mode,
        session_name: saved.colab_session_name.clone(),
        colab_binary: (!saved.colab_binary.trim().is_empty())
            .then_some(saved.colab_binary.clone()),
        port: saved.port,
        auto_stop_on_exit: saved.auto_stop_on_exit,
        allow_low_tier_fallback: true,
    };
    ensure_colab_running(&req, |_| {}, cancel).await.is_ok()
}

